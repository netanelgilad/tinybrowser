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
    use std::sync::Arc;

    use tokio::sync::watch;

    use super::{Browser, BrowserError, BrowserOptions, UserContextId, UserContextOptions};
    use crate::carrier::{RendererCarrier, RendererLink};
    use crate::profile::ProfilePersistence;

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
        let custom = net::ValidIdentity::parse_spec("context-agent/1.0").expect("identity");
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
