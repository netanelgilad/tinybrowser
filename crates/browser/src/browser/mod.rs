mod task;

pub(crate) use self::task::{TabNames, TabRegistry};

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use url::Url;

use self::task::BrowserTask;
use crate::actor::{NavigationInitiator, TabHandle, TabId};
use crate::automation::{AutomationSession, AutomationSessionId};
use crate::carrier::RendererCarrier;
use crate::context::{
    BrowserContext, InitScriptId, ResolvedUserContextOptions, UserContextId, UserContextOptions,
};
use crate::intercept::NetworkBroker;
use crate::manager::{RendererProcessManager, RendererState, SpawnError};
use crate::network::TransportFactory;
#[cfg(not(target_family = "wasm"))]
use crate::profile::default_data_home;
#[cfg(not(target_family = "wasm"))]
use crate::profile::disk::ProfileStore;
use crate::profile::store::{MemoryProfileStorage, ProfileStorage};
use crate::profile::{Profile, ProfilePersistence};
use crate::prompt::PromptBroker;
#[cfg(not(target_family = "wasm"))]
use crate::sandbox::RendererSandbox;
use crate::storage::{
    OriginStorage, StorageState, changed_origins, group_origin_rows, origin_storage_rows,
};
use webstorage::{StorageChange, StorageKey, StorageKind};

const BROWSER_COMMAND_CAPACITY: usize = 256;
const LIFECYCLE_EVENT_CAPACITY: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserLifecycleEvent {
    TabCreated {
        tab: TabId,
        user_context: UserContextId,
        opener: Option<TabId>,
    },
    TabClosed {
        tab: TabId,
        user_context: UserContextId,
    },
}

#[derive(Clone)]
pub struct BrowserOptions {
    pub profile: Profile,
    pub persistence: ProfilePersistence,
    pub network: net::AgentOptions,
    pub transport: TransportFactory,
    pub carrier: Arc<dyn RendererCarrier>,
}

#[cfg(not(target_family = "wasm"))]
impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            profile: Profile::default(),
            persistence: ProfilePersistence::default(),
            network: net::AgentOptions::default(),
            transport: Arc::new(net::native_transport),
            carrier: Arc::new(crate::link::process::ProcessCarrier::new(
                RendererSandbox::Enabled,
            )),
        }
    }
}

impl fmt::Debug for BrowserOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrowserOptions")
            .field("profile", &self.profile)
            .field("persistence", &self.persistence)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

fn open_profile_storage(
    options: &BrowserOptions,
) -> Result<Arc<dyn ProfileStorage>, BrowserOpenError> {
    match &options.persistence {
        #[cfg(not(target_family = "wasm"))]
        ProfilePersistence::File { data_home } => {
            let data_home = match data_home {
                Some(data_home) => data_home.clone(),
                None => default_data_home().map_err(BrowserOpenError::Profile)?,
            };
            let store = ProfileStore::open_in(&data_home, &options.profile)
                .map_err(BrowserOpenError::Profile)?;
            Ok(Arc::new(store))
        }
        ProfilePersistence::Memory => Ok(Arc::new(MemoryProfileStorage)),
    }
}

pub struct Browser {
    handle: BrowserHandle,
}

#[derive(Clone)]
pub struct BrowserHandle {
    commands: mpsc::Sender<Command>,
    closed: watch::Receiver<bool>,
    context: Arc<BrowserContext>,
    tabs: TabRegistry,
    renderers: Arc<OnceLock<Arc<RendererProcessManager>>>,
    // https://wicg.github.io/ua-client-hints/#http-ua-hints
    identity: Arc<net::ValidIdentity>,
    lifecycle: broadcast::Sender<BrowserLifecycleEvent>,
    network_broker: Arc<NetworkBroker>,
    prompt_broker: Arc<PromptBroker>,
    next_automation_session: Arc<AtomicU64>,
}

pub(crate) struct OpenWindowOptions {
    pub(crate) url: Option<Url>,
    pub(crate) target: renderer::TargetName,
    pub(crate) source: Option<TabId>,
    // https://html.spec.whatwg.org/multipage/browsers.html#sandboxed-navigation-browsing-context-flag
    pub(crate) source_frame: renderer::FrameId,
    pub(crate) opener: renderer::OpenerPolicy,
    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#window-open-steps
    pub(crate) initiator: NavigationInitiator,
    // https://html.spec.whatwg.org/multipage/browsers.html#popup-sandboxing-flag-set
    pub(crate) popup_sandbox: renderer::SandboxFlags,
    // https://html.spec.whatwg.org/multipage/browsers.html#process-isolation
    pub(crate) opener_assignment: Option<Arc<crate::assignment::Assignment>>,
}

pub(crate) struct OpenedTab {
    pub(crate) handle: TabHandle,
    pub(crate) local: Option<renderer::LocalWindowInit>,
}

pub(super) enum Command {
    CreateTab {
        user_context: UserContextId,
        reply: oneshot::Sender<Result<TabHandle, BrowserError>>,
    },
    CloseTab {
        id: TabId,
        reply: oneshot::Sender<Result<(), BrowserError>>,
    },
    CreateUserContext {
        options: Box<ResolvedUserContextOptions>,
        reply: oneshot::Sender<UserContextId>,
    },
    RemoveUserContext {
        id: UserContextId,
        reply: oneshot::Sender<Result<(), BrowserError>>,
    },
    OpenWindow {
        options: Box<OpenWindowOptions>,
        reply: oneshot::Sender<Result<OpenedTab, BrowserError>>,
    },
    Close {
        reply: oneshot::Sender<io::Result<()>>,
    },
    RequestClose,
}

impl Browser {
    pub fn new(options: BrowserOptions) -> Result<Self, BrowserOpenError> {
        if !rt::available() {
            return Err(BrowserOpenError::RuntimeUnavailable);
        }
        let store = open_profile_storage(&options)?;
        let transport = Arc::clone(&options.transport);
        let carrier = Arc::clone(&options.carrier);
        let network_broker = Arc::new(NetworkBroker::new());
        let prompt_broker = Arc::new(PromptBroker::new());
        let context = Arc::new(
            BrowserContext::open(
                store,
                options.network,
                transport,
                Arc::clone(&network_broker),
            )
            .map_err(BrowserOpenError::Profile)?,
        );
        let identity = Arc::new(context.identity());
        let (commands, commands_rx) = mpsc::channel(BROWSER_COMMAND_CAPACITY);
        let (closed_tx, closed) = watch::channel(false);
        let (lifecycle, _) = broadcast::channel(LIFECYCLE_EVENT_CAPACITY);
        let tabs = TabRegistry::new();
        let renderers_slot = Arc::new(OnceLock::new());
        let handle = BrowserHandle {
            commands,
            closed,
            context: Arc::clone(&context),
            tabs: tabs.clone(),
            renderers: Arc::clone(&renderers_slot),
            identity: Arc::clone(&identity),
            lifecycle: lifecycle.clone(),
            network_broker: Arc::clone(&network_broker),
            prompt_broker: Arc::clone(&prompt_broker),
            next_automation_session: Arc::new(AtomicU64::new(1)),
        };
        let renderers = Arc::new(RendererProcessManager::new(
            context.session_storage(),
            handle.clone(),
            tabs.clone(),
            (*identity).clone(),
            context.clock(),
            carrier,
        ));
        let _ = renderers_slot.set(Arc::clone(&renderers));
        renderers.warm_spare();
        let task = BrowserTask::new(
            commands_rx,
            closed_tx,
            context,
            tabs,
            renderers,
            lifecycle,
            network_broker,
            prompt_broker,
        );
        rt::spawn(task.run());
        Ok(Self { handle })
    }

    #[must_use]
    pub fn handle(&self) -> &BrowserHandle {
        &self.handle
    }

    pub async fn close(self) -> io::Result<()> {
        self.handle.close().await
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.handle.request_close();
    }
}

impl BrowserHandle {
    // https://wicg.github.io/ua-client-hints/#http-ua-hints
    #[must_use]
    pub fn identity(&self) -> &net::ValidIdentity {
        &self.identity
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<BrowserLifecycleEvent> {
        self.lifecycle.subscribe()
    }

    #[must_use]
    pub fn network_broker(&self) -> &Arc<NetworkBroker> {
        &self.network_broker
    }

    #[must_use]
    pub fn prompt_broker(&self) -> &Arc<PromptBroker> {
        &self.prompt_broker
    }

    pub fn register_font(&self, bytes: Vec<u8>) -> Result<(), BrowserError> {
        self.ensure_open()?;
        self.renderers
            .get()
            .ok_or(BrowserError::Stopped)?
            .register_font(bytes);
        Ok(())
    }

    #[must_use]
    pub fn open_automation_session(&self) -> AutomationSession {
        let raw = self.next_automation_session.fetch_add(1, Ordering::Relaxed);
        AutomationSession::new(AutomationSessionId::new(raw), self.clone())
    }

    fn ensure_open(&self) -> Result<(), BrowserError> {
        if self.is_closed() {
            Err(BrowserError::Stopped)
        } else {
            Ok(())
        }
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, BrowserError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(build(tx))
            .await
            .map_err(|_| BrowserError::Stopped)?;
        rx.await.map_err(|_| BrowserError::Stopped)
    }

    pub async fn create_tab(&self) -> Result<TabHandle, BrowserError> {
        self.create_tab_in(UserContextId::default_context()).await
    }

    pub async fn create_tab_in(
        &self,
        user_context: UserContextId,
    ) -> Result<TabHandle, BrowserError> {
        self.call(|reply| Command::CreateTab {
            user_context,
            reply,
        })
        .await?
    }

    pub fn tabs(&self) -> Result<Vec<TabId>, BrowserError> {
        self.ensure_open()?;
        Ok(self.tabs.ids())
    }

    pub fn tabs_in(&self, user_context: &UserContextId) -> Result<Vec<TabId>, BrowserError> {
        self.ensure_open()?;
        Ok(self.tabs.ids_in(user_context))
    }

    pub fn tab(&self, id: TabId) -> Result<TabHandle, BrowserError> {
        self.ensure_open()?;
        self.tabs.tab(id).ok_or(BrowserError::UnknownTab)
    }

    pub async fn close_tab(&self, id: TabId) -> Result<(), BrowserError> {
        self.call(|reply| Command::CloseTab { id, reply }).await?
    }

    pub async fn create_user_context(&self) -> Result<UserContextId, BrowserError> {
        self.create_user_context_with(UserContextOptions::default())
            .await
    }

    pub async fn create_user_context_with(
        &self,
        options: UserContextOptions,
    ) -> Result<UserContextId, BrowserError> {
        let options = resolve_user_context_options(options)?;
        self.call(|reply| Command::CreateUserContext {
            options: Box::new(options),
            reply,
        })
        .await
    }

    pub fn user_context_identity(
        &self,
        user_context: &UserContextId,
    ) -> Result<net::ValidIdentity, BrowserError> {
        self.ensure_open()?;
        self.context
            .user_context_identity(user_context)
            .ok_or(BrowserError::UnknownUserContext)
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setTimezoneOverride
    pub fn set_user_context_time_zone(
        &self,
        user_context: &UserContextId,
        time_zone: Option<renderer::TimeZone>,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        if self
            .context
            .set_user_context_time_zone(user_context, time_zone)
        {
            Ok(())
        } else {
            Err(BrowserError::UnknownUserContext)
        }
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setUserAgentOverride
    pub fn set_user_context_identity_override(
        &self,
        user_context: &UserContextId,
        identity: Option<net::ValidIdentity>,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        if self
            .context
            .set_user_context_identity_override(user_context, identity)
        {
            Ok(())
        } else {
            Err(BrowserError::UnknownUserContext)
        }
    }

    pub fn add_context_init_script(
        &self,
        user_context: &UserContextId,
        source: String,
    ) -> Result<InitScriptId, BrowserError> {
        self.ensure_open()?;
        self.context
            .add_context_init_script(user_context, source)
            .ok_or(BrowserError::UnknownUserContext)
    }

    pub fn remove_context_init_script(
        &self,
        user_context: &UserContextId,
        id: InitScriptId,
    ) -> Result<bool, BrowserError> {
        self.ensure_open()?;
        self.context
            .remove_context_init_script(user_context, id)
            .ok_or(BrowserError::UnknownUserContext)
    }

    pub async fn remove_user_context(&self, id: &UserContextId) -> Result<(), BrowserError> {
        self.call(|reply| Command::RemoveUserContext {
            id: id.clone(),
            reply,
        })
        .await?
    }

    pub fn user_contexts(&self) -> Result<Vec<UserContextId>, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.user_contexts())
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.commands.is_closed()
    }

    pub async fn ensure_renderer_ready(&self) -> io::Result<()> {
        if self.is_closed() {
            return Err(stopped());
        }
        let Some(renderers) = self.renderers.get() else {
            return Err(stopped());
        };
        renderers.ensure_ready().await.map_err(io::Error::from)
    }

    pub async fn renderer_health(&self) -> RendererState {
        if self.is_closed() {
            return RendererState::Failed(SpawnError::Stopped);
        }
        let Some(renderers) = self.renderers.get() else {
            return RendererState::Failed(SpawnError::Stopped);
        };
        renderers.health().await
    }

    pub fn cookie_records(&self, url: &Url) -> Result<Vec<net::CookieRecord>, BrowserError> {
        self.cookie_records_in(&UserContextId::default_context(), url)
    }

    pub fn cookie_records_in(
        &self,
        user_context: &UserContextId,
        url: &Url,
    ) -> Result<Vec<net::CookieRecord>, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.cookie_records(user_context, url))
    }

    pub fn all_cookie_records_in(
        &self,
        user_context: &UserContextId,
    ) -> Result<Vec<net::CookieRecord>, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.all_cookie_records(user_context))
    }

    pub fn matching_cookie_records_in(
        &self,
        user_context: &UserContextId,
        filter: &net::CookieFilter,
    ) -> Result<Vec<net::CookieRecord>, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.matching_cookie_records(user_context, filter))
    }

    pub fn clear_cookies(&self) -> Result<(), BrowserError> {
        self.clear_cookies_in(&UserContextId::default_context())
    }

    pub fn clear_cookies_in(&self, user_context: &UserContextId) -> Result<(), BrowserError> {
        self.ensure_open()?;
        self.context.clear_cookies(user_context);
        Ok(())
    }

    pub fn local_storage_in(
        &self,
        user_context: &UserContextId,
        origin: &str,
    ) -> Result<Vec<(String, String)>, BrowserError> {
        self.ensure_open()?;
        let key = StorageKey::parse(origin).ok_or(BrowserError::InvalidOrigin)?;
        let partition = self
            .context
            .partition_services(user_context)
            .ok_or(BrowserError::UnknownUserContext)?;
        Ok(partition.local_storage.sorted_entries(&key))
    }

    pub fn clear_local_storage_in(
        &self,
        user_context: &UserContextId,
        origin: &str,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        let key = StorageKey::parse(origin).ok_or(BrowserError::InvalidOrigin)?;
        let partition = self
            .context
            .partition_services(user_context)
            .ok_or(BrowserError::UnknownUserContext)?;
        if let Some(change) = partition.local_storage.clear(&key) {
            self.context
                .broadcast_storage_change(user_context, &key, StorageKind::Local, &change);
        }
        Ok(())
    }

    pub fn session_storage(
        &self,
        tab: TabId,
        origin: &str,
    ) -> Result<Vec<(String, String)>, BrowserError> {
        self.ensure_open()?;
        let key = StorageKey::parse(origin).ok_or(BrowserError::InvalidOrigin)?;
        Ok(self.context.session_storage().sorted_entries(tab, &key))
    }

    // https://html.spec.whatwg.org/multipage/webstorage.html#the-sessionstorage-attribute
    pub fn clear_session_storage(&self, tab: TabId, origin: &str) -> Result<(), BrowserError> {
        self.ensure_open()?;
        let key = StorageKey::parse(origin).ok_or(BrowserError::InvalidOrigin)?;
        self.context.session_storage().clear(tab, &key);
        Ok(())
    }

    pub fn export_session_storage(&self, tab: TabId) -> Result<Vec<OriginStorage>, BrowserError> {
        self.ensure_open()?;
        Ok(group_origin_rows(
            self.context.session_storage().export(tab),
        ))
    }

    pub fn import_session_storage(
        &self,
        tab: TabId,
        state: Vec<OriginStorage>,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        let rows = origin_storage_rows(state).ok_or(BrowserError::InvalidOrigin)?;
        self.context.session_storage().import(tab, rows);
        Ok(())
    }

    pub fn export_storage_state_in(
        &self,
        user_context: &UserContextId,
    ) -> Result<StorageState, BrowserError> {
        self.ensure_open()?;
        let partition = self
            .context
            .partition_services(user_context)
            .ok_or(BrowserError::UnknownUserContext)?;
        Ok(StorageState {
            cookies: partition.cookies.all_records(),
            local_storage: group_origin_rows(partition.local_storage.export()),
            indexed_db: group_origin_rows(partition.indexed_db.export()),
        })
    }

    pub async fn import_storage_state_in(
        &self,
        user_context: &UserContextId,
        state: StorageState,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        let partition = self
            .context
            .partition_services(user_context)
            .ok_or(BrowserError::UnknownUserContext)?;
        let local_storage =
            origin_storage_rows(state.local_storage).ok_or(BrowserError::InvalidOrigin)?;
        let indexed_db =
            origin_storage_rows(state.indexed_db).ok_or(BrowserError::InvalidOrigin)?;
        if !partition.cookies.can_restore(&state.cookies) {
            return Err(BrowserError::InvalidStorageState);
        }
        let previous = partition.local_storage.export();
        partition.local_storage.import(local_storage);
        partition.indexed_db.import(indexed_db);
        partition.cookies.clear();
        partition.cookies.import(state.cookies);
        let current = partition.local_storage.export();
        for origin in changed_origins(&previous, &current) {
            let Some(key) = StorageKey::parse(&origin) else {
                continue;
            };
            let change = StorageChange {
                key: None,
                old_value: None,
                new_value: None,
            };
            self.context
                .broadcast_storage_change(user_context, &key, StorageKind::Local, &change);
        }
        if user_context.is_default() {
            self.context
                .persist()
                .await
                .map_err(|_| BrowserError::PersistFailed)?;
        }
        Ok(())
    }

    pub fn clear_cache(&self) -> Result<(), BrowserError> {
        self.clear_cache_in(&UserContextId::default_context())
    }

    pub fn clear_cache_in(&self, user_context: &UserContextId) -> Result<(), BrowserError> {
        self.ensure_open()?;
        self.context.clear_cache(user_context);
        Ok(())
    }

    pub fn set_cache_disabled(&self, disabled: bool) -> Result<(), BrowserError> {
        self.set_cache_disabled_in(&UserContextId::default_context(), disabled)
    }

    pub fn set_cache_disabled_in(
        &self,
        user_context: &UserContextId,
        disabled: bool,
    ) -> Result<(), BrowserError> {
        self.ensure_open()?;
        self.context.set_cache_disabled(user_context, disabled);
        Ok(())
    }

    pub fn add_cookie(&self, cookie: &str, url: &Url) -> Result<bool, BrowserError> {
        self.add_cookie_in(&UserContextId::default_context(), cookie, url)
    }

    pub fn add_cookie_in(
        &self,
        user_context: &UserContextId,
        cookie: &str,
        url: &Url,
    ) -> Result<bool, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.add_cookie(user_context, cookie, url))
    }

    pub fn set_direct_cookie_in(
        &self,
        user_context: &UserContextId,
        cookie: &net::DirectCookie,
    ) -> Result<bool, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.set_direct_cookie(user_context, cookie))
    }

    pub fn delete_cookies_in(
        &self,
        user_context: &UserContextId,
        filter: &net::CookieFilter,
    ) -> Result<usize, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.delete_cookies(user_context, filter))
    }

    pub fn delete_cookies_for_url_in(
        &self,
        user_context: &UserContextId,
        url: &Url,
        name: Option<&str>,
    ) -> Result<usize, BrowserError> {
        self.ensure_open()?;
        Ok(self.context.delete_cookies_for_url(user_context, url, name))
    }

    pub(crate) async fn open_window(
        &self,
        options: OpenWindowOptions,
    ) -> Result<OpenedTab, BrowserError> {
        self.call(|reply| Command::OpenWindow {
            options: Box::new(options),
            reply,
        })
        .await?
    }

    pub async fn close(&self) -> io::Result<()> {
        let result = self
            .call(|reply| Command::Close { reply })
            .await
            .map_err(|_| stopped())?;
        let mut closed = self.closed.clone();
        while !*closed.borrow_and_update() {
            if closed.changed().await.is_err() {
                break;
            }
        }
        result
    }

    fn request_close(&self) {
        let _result = self.commands.try_send(Command::RequestClose);
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "browser stopped")
}

// https://tc39.es/ecma262/#sec-parsetimezoneidentifier
fn resolve_user_context_options(
    options: UserContextOptions,
) -> Result<ResolvedUserContextOptions, BrowserError> {
    let time_zone = options
        .time_zone
        .map(|identifier| renderer::TimeZone::parse(&identifier))
        .transpose()
        .map_err(|_| BrowserError::InvalidTimeZone)?;
    Ok(ResolvedUserContextOptions {
        identity: options.identity,
        time_zone,
    })
}

#[derive(Debug)]
pub enum BrowserOpenError {
    Profile(io::Error),
    RuntimeUnavailable,
}

impl fmt::Display for BrowserOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(error) => write!(formatter, "profile failed: {error}"),
            Self::RuntimeUnavailable => formatter.write_str("browser runtime unavailable"),
        }
    }
}

impl std::error::Error for BrowserOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Profile(error) => Some(error),
            Self::RuntimeUnavailable => None,
        }
    }
}

impl From<BrowserOpenError> for io::Error {
    fn from(error: BrowserOpenError) -> Self {
        match error {
            BrowserOpenError::Profile(error) => {
                Self::new(error.kind(), format!("profile failed: {error}"))
            }
            BrowserOpenError::RuntimeUnavailable => Self::other("browser runtime unavailable"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserError {
    UnknownTab,
    UnknownUserContext,
    InvalidOrigin,
    InvalidStorageState,
    PersistFailed,
    TabIdExhausted,
    TooManyTabs,
    InvalidTimeZone,
    Stopped,
}

impl fmt::Display for BrowserError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTab => formatter.write_str("unknown tab"),
            Self::UnknownUserContext => formatter.write_str("unknown user context"),
            Self::InvalidOrigin => formatter.write_str("invalid storage origin"),
            Self::InvalidStorageState => formatter.write_str("invalid storage state"),
            Self::PersistFailed => formatter.write_str("storage state persistence failed"),
            Self::TabIdExhausted => formatter.write_str("tab identity space exhausted"),
            Self::TooManyTabs => formatter.write_str("script-created tab limit reached"),
            Self::InvalidTimeZone => formatter.write_str("invalid time zone identifier"),
            Self::Stopped => formatter.write_str("browser stopped"),
        }
    }
}

impl std::error::Error for BrowserError {}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, SystemTime};

    use net::{CookieRecord, CookieSameSite};
    use tokio::sync::{broadcast, mpsc, watch};
    use webstorage::{StorageKey, StorageKind};

    use super::{
        Browser, BrowserContext, BrowserError, BrowserHandle, BrowserOptions, Command, TabRegistry,
        UserContextId, UserContextOptions,
    };
    use crate::actor::TabId;
    use crate::broadcast::ContextEvent;
    use crate::carrier::{RendererCarrier, RendererLink};
    use crate::intercept::NetworkBroker;
    use crate::profile::ProfilePersistence;
    use crate::profile::store::MemoryProfileStorage;
    use crate::prompt::PromptBroker;
    use crate::storage::{OriginStorage, StorageState};

    fn test_handle() -> (BrowserHandle, mpsc::Receiver<Command>) {
        let context = Arc::new(
            BrowserContext::open(
                Arc::new(MemoryProfileStorage),
                net::AgentOptions::default(),
                Arc::new(net::native_transport),
                Arc::new(NetworkBroker::new()),
            )
            .expect("open storage context"),
        );
        let identity = Arc::new(context.identity());
        let (commands, commands_rx) = mpsc::channel(4);
        let (_closed_tx, closed) = watch::channel(false);
        let (lifecycle, _) = broadcast::channel(4);
        let handle = BrowserHandle {
            commands,
            closed,
            context,
            tabs: TabRegistry::new(),
            renderers: Arc::new(OnceLock::new()),
            identity,
            lifecycle,
            network_broker: Arc::new(NetworkBroker::new()),
            prompt_broker: Arc::new(PromptBroker::new()),
            next_automation_session: Arc::new(AtomicU64::new(1)),
        };
        (handle, commands_rx)
    }

    fn cookie(name: &str, value: &str) -> CookieRecord {
        let now = SystemTime::now();
        CookieRecord {
            name: name.to_owned(),
            value: value.to_owned(),
            expiry: Some(now + Duration::from_hours(1)),
            domain: "app.test".to_owned(),
            path: "/".to_owned(),
            created: now,
            last_access: now,
            host_only: true,
            secure: false,
            http_only: false,
            same_site: CookieSameSite::Lax,
            partition_key: None,
        }
    }

    fn sample_state() -> StorageState {
        StorageState {
            cookies: vec![cookie("sid", "abc")],
            local_storage: vec![OriginStorage {
                origin: "https://app.test".to_owned(),
                entries: vec![
                    ("a".to_owned(), "1".to_owned()),
                    ("b".to_owned(), "2".to_owned()),
                ],
            }],
            indexed_db: vec![OriginStorage {
                origin: "https://data.test".to_owned(),
                entries: vec![("db".to_owned(), "{}".to_owned())],
            }],
        }
    }

    #[tokio::test]
    async fn local_storage_returns_sorted_entries_and_clear_empties_the_origin() {
        let (handle, _commands) = test_handle();
        let context = UserContextId::default_context();
        let partition = handle
            .context
            .partition_services(&context)
            .expect("default partition");
        let key = StorageKey::parse("https://app.test").expect("origin");
        let _ = partition.local_storage.set(&key, "z", "26");
        let _ = partition.local_storage.set(&key, "a", "1");

        assert_eq!(
            handle
                .local_storage_in(&context, "https://app.test")
                .expect("entries"),
            vec![
                ("a".to_owned(), "1".to_owned()),
                ("z".to_owned(), "26".to_owned()),
            ]
        );
        handle
            .clear_local_storage_in(&context, "https://app.test")
            .expect("clear");
        assert_eq!(
            handle
                .local_storage_in(&context, "https://app.test")
                .expect("entries"),
            Vec::new()
        );
    }

    #[tokio::test]
    async fn session_storage_is_per_tab_and_clear_empties_only_its_namespace() {
        let (handle, _commands) = test_handle();
        let first = TabId::new(1);
        let second = TabId::new(2);
        handle.context.create_tab(first);
        handle.context.create_tab(second);
        let key = StorageKey::parse("https://app.test").expect("origin");
        let sessions = handle.context.session_storage();
        let _ = sessions.set(first, &key, "b", "2");
        let _ = sessions.set(first, &key, "a", "1");
        let _ = sessions.set(second, &key, "a", "9");

        assert_eq!(
            handle
                .session_storage(first, "https://app.test")
                .expect("entries"),
            vec![
                ("a".to_owned(), "1".to_owned()),
                ("b".to_owned(), "2".to_owned()),
            ]
        );
        handle
            .clear_session_storage(first, "https://app.test")
            .expect("clear");
        assert_eq!(
            handle
                .session_storage(first, "https://app.test")
                .expect("entries"),
            Vec::new()
        );
        assert_eq!(
            handle
                .session_storage(second, "https://app.test")
                .expect("entries"),
            vec![("a".to_owned(), "9".to_owned())]
        );
    }

    #[tokio::test]
    async fn storage_state_round_trips_cookies_local_storage_and_indexed_db() {
        let (handle, _commands) = test_handle();
        let context = UserContextId::default_context();
        let state = sample_state();
        handle
            .import_storage_state_in(&context, state.clone())
            .await
            .expect("import");
        assert_eq!(
            handle.export_storage_state_in(&context).expect("export"),
            state
        );
    }

    #[tokio::test]
    async fn import_validates_before_mutating_and_keeps_existing_state() {
        let (handle, _commands) = test_handle();
        let context = UserContextId::default_context();
        let state = sample_state();
        handle
            .import_storage_state_in(&context, state.clone())
            .await
            .expect("import");
        let before = handle.export_storage_state_in(&context).expect("export");

        let mut broken_origin = state.clone();
        broken_origin.local_storage.push(OriginStorage {
            origin: "not an origin".to_owned(),
            entries: vec![("x".to_owned(), "1".to_owned())],
        });
        assert_eq!(
            handle
                .import_storage_state_in(&context, broken_origin)
                .await,
            Err(BrowserError::InvalidOrigin)
        );
        assert_eq!(
            handle.export_storage_state_in(&context).expect("export"),
            before
        );

        let mut broken_cookie = state;
        broken_cookie.cookies = vec![cookie("bad;name", "1")];
        assert_eq!(
            handle
                .import_storage_state_in(&context, broken_cookie)
                .await,
            Err(BrowserError::InvalidStorageState)
        );
        assert_eq!(
            handle.export_storage_state_in(&context).expect("export"),
            before
        );
    }

    #[tokio::test]
    async fn import_skips_an_expired_cookie_but_rejects_a_malformed_one() {
        let (handle, _commands) = test_handle();
        let context = UserContextId::default_context();
        let mut state = sample_state();
        let expired = CookieRecord {
            expiry: Some(SystemTime::now() - Duration::from_hours(1)),
            ..cookie("old", "1")
        };
        state.cookies.push(expired);
        handle
            .import_storage_state_in(&context, state)
            .await
            .expect("an expired cookie is dropped, not rejected");
        let exported = handle.export_storage_state_in(&context).expect("export");
        assert_eq!(exported.cookies.len(), 1, "the expired cookie was dropped");
        assert_eq!(exported.cookies[0].name, "sid");

        let mut malformed = sample_state();
        malformed.cookies = vec![cookie("bad;name", "1")];
        assert_eq!(
            handle.import_storage_state_in(&context, malformed).await,
            Err(BrowserError::InvalidStorageState)
        );
        assert_eq!(
            handle.export_storage_state_in(&context).expect("export"),
            exported,
            "the rejected import did not mutate the store"
        );
    }

    #[tokio::test]
    async fn clearing_local_storage_broadcasts_events_but_session_storage_stays_tab_scoped() {
        let (handle, _commands) = test_handle();
        let context = UserContextId::default_context();
        let partition = handle
            .context
            .partition_services(&context)
            .expect("default partition");
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        partition.events.subscribe(Box::new(move |event| {
            if let ContextEvent::Storage(event) = event {
                sink.lock().expect("events").push(event.kind);
            }
            true
        }));
        let key = StorageKey::parse("https://app.test").expect("origin");
        let _ = partition.local_storage.set(&key, "a", "1");
        handle
            .clear_local_storage_in(&context, "https://app.test")
            .expect("clear local");

        let tab = TabId::new(7);
        handle.context.create_tab(tab);
        let _ = handle.context.session_storage().set(tab, &key, "a", "1");
        handle
            .clear_session_storage(tab, "https://app.test")
            .expect("clear session");

        assert_eq!(*events.lock().expect("events"), vec![StorageKind::Local]);
    }

    struct NoRenderer;

    impl RendererCarrier for NoRenderer {
        fn renderer_limit(&self) -> usize {
            1
        }

        fn spawn(
            &self,
            _kill: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = io::Result<RendererLink>> + Send + '_>> {
            Box::pin(async { Err(io::Error::other("no renderer in this test")) })
        }
    }

    fn browser() -> Browser {
        Browser::new(BrowserOptions {
            persistence: ProfilePersistence::Memory,
            transport: Arc::new(net::native_transport),
            carrier: Arc::new(NoRenderer),
            ..BrowserOptions::default()
        })
        .expect("test browser")
    }

    #[tokio::test]
    async fn a_user_context_keeps_its_own_identity() {
        let browser = browser();
        let handle = browser.handle();
        let base = handle.identity().clone();
        let custom = net::ValidIdentity::try_from(net::IdentitySpec::Custom(
            net::UserAgent::parse("context-agent/1.0").expect("user agent"),
        ))
        .expect("identity");
        let user_context = handle
            .create_user_context_with(UserContextOptions {
                identity: Some(custom.clone()),
                time_zone: None,
            })
            .await
            .expect("user context");

        assert_eq!(
            handle
                .user_context_identity(&user_context)
                .expect("context identity"),
            custom
        );
        assert_eq!(
            handle
                .user_context_identity(&UserContextId::default_context())
                .expect("default identity"),
            base,
            "creating a context does not change the default context"
        );
        browser.close().await.expect("close");
    }

    #[tokio::test]
    async fn an_invalid_time_zone_is_rejected_before_a_context_exists() {
        let browser = browser();
        let handle = browser.handle();
        let before = handle.user_contexts().expect("contexts").len();
        let result = handle
            .create_user_context_with(UserContextOptions {
                identity: None,
                time_zone: Some("Mars/Olympus".to_owned()),
            })
            .await;

        assert!(matches!(result, Err(BrowserError::InvalidTimeZone)));
        assert_eq!(
            handle.user_contexts().expect("contexts").len(),
            before,
            "the rejected context was never created"
        );
        browser.close().await.expect("close");
    }
}
