use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::actor::TabId;
use crate::broadcast::RendererEventHub;
use crate::intercept::NetworkBroker;
use crate::network::{NetworkContext, TabNetworkHandle, TransportFactory};
use crate::profile::store::ProfileStorage;
use crate::storage::{CookieStore, SessionStorage, StorageAreas};

// https://w3c.github.io/webdriver-bidi/#type-browser-UserContext
pub const DEFAULT_USER_CONTEXT: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct UserContextId(String);

impl<'de> Deserialize<'de> for UserContextId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw)
            .ok_or_else(|| serde::de::Error::custom("user context id must not be empty"))
    }
}

impl UserContextId {
    #[must_use]
    pub fn default_context() -> Self {
        Self(DEFAULT_USER_CONTEXT.to_owned())
    }

    #[must_use]
    pub fn parse(id: impl Into<String>) -> Option<Self> {
        let raw = id.into();
        if raw.is_empty() {
            None
        } else {
            Some(Self(raw))
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        self.0 == DEFAULT_USER_CONTEXT
    }
}

impl Default for UserContextId {
    fn default() -> Self {
        Self::default_context()
    }
}

impl fmt::Display for UserContextId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct UserContextOptions {
    pub identity: Option<net::ValidIdentity>,
    pub time_zone: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedUserContextOptions {
    pub(crate) identity: Option<net::ValidIdentity>,
    pub(crate) time_zone: Option<renderer::TimeZone>,
}

// https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-addScriptToEvaluateOnNewDocument
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InitScriptId(u64);

impl InitScriptId {
    const CONTEXT_BASE: u64 = 1 << 63;

    fn context(raw: u64) -> Self {
        Self(Self::CONTEXT_BASE | raw)
    }

    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Default)]
pub(crate) struct ContextInitScripts {
    scripts: Mutex<Vec<(InitScriptId, String)>>,
    next: AtomicU64,
}

impl ContextInitScripts {
    pub(crate) fn add(&self, source: String) -> InitScriptId {
        let id = InitScriptId::context(self.next.fetch_add(1, Ordering::Relaxed));
        self.lock().push((id, source));
        id
    }

    pub(crate) fn remove(&self, id: InitScriptId) -> bool {
        let mut scripts = self.lock();
        let before = scripts.len();
        scripts.retain(|(script, _)| *script != id);
        scripts.len() != before
    }

    pub(crate) fn compose(&self, tab_scripts: &[(u64, String)]) -> Vec<(u64, String)> {
        let context_scripts = self.lock();
        let mut mounted = Vec::with_capacity(context_scripts.len() + tab_scripts.len());
        mounted.extend(
            context_scripts
                .iter()
                .map(|(id, source)| (id.get(), source.clone())),
        );
        mounted.extend(tab_scripts.iter().cloned());
        mounted
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(InitScriptId, String)>> {
        self.scripts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// https://w3c.github.io/webdriver-bidi/#module-emulation
#[derive(Default)]
pub(crate) struct ContextEmulation {
    // https://tc39.es/ecma262/#sec-systemtimezoneidentifier
    default_time_zone: Option<renderer::TimeZone>,
    // https://w3c.github.io/webdriver-bidi/#timezone-overrides-map
    time_zone: RwLock<Option<renderer::TimeZone>>,
    // https://w3c.github.io/webdriver-bidi/#emulated-user-agent-user-context-user-agent
    identity: RwLock<Option<net::ValidIdentity>>,
}

impl ContextEmulation {
    fn new(default_time_zone: Option<renderer::TimeZone>) -> Self {
        Self {
            default_time_zone,
            time_zone: RwLock::new(None),
            identity: RwLock::new(None),
        }
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setTimezoneOverride
    #[must_use]
    pub(crate) fn time_zone(&self) -> Option<renderer::TimeZone> {
        self.time_zone
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .or_else(|| self.default_time_zone.clone())
    }

    fn set_time_zone(&self, time_zone: Option<renderer::TimeZone>) {
        *self
            .time_zone
            .write()
            .unwrap_or_else(PoisonError::into_inner) = time_zone;
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setUserAgentOverride
    #[must_use]
    pub(crate) fn identity(&self) -> Option<net::ValidIdentity> {
        self.identity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_identity(&self, identity: Option<net::ValidIdentity>) {
        *self
            .identity
            .write()
            .unwrap_or_else(PoisonError::into_inner) = identity;
    }
}

#[derive(Clone)]
pub(crate) struct PartitionServices {
    pub(crate) cookies: Arc<CookieStore>,
    pub(crate) local_storage: Arc<StorageAreas>,
    pub(crate) indexed_db: Arc<StorageAreas>,
    pub(crate) object_urls: Arc<webstorage::ObjectUrlStore<crate::wire::RendererAssignmentId>>,
    pub(crate) events: Arc<RendererEventHub>,
    pub(crate) init_scripts: Arc<ContextInitScripts>,
    pub(crate) emulation: Arc<ContextEmulation>,
}

struct StoragePartition {
    network: NetworkContext,
    services: PartitionServices,
    identity: net::ValidIdentity,
}

pub(crate) struct BrowserContext {
    store: Arc<dyn ProfileStorage>,
    base_network: net::AgentOptions,
    transport: TransportFactory,
    broker: Arc<NetworkBroker>,
    default_partition: Arc<StoragePartition>,
    ephemeral: RwLock<HashMap<UserContextId, Arc<StoragePartition>>>,
    next_user_context: AtomicU64,
    sessions: Arc<SessionStorage>,
}

impl BrowserContext {
    pub(crate) fn open(
        store: Arc<dyn ProfileStorage>,
        network_options: net::AgentOptions,
        transport: TransportFactory,
        broker: Arc<NetworkBroker>,
    ) -> io::Result<Self> {
        let cookies = Arc::new(CookieStore::new(network_options.clock.clone()));
        store.load_cookies(&cookies)?;
        let mut default_options = network_options.clone();
        default_options.cookie_jar = Some(cookies.jar());
        let default_transport = transport(&default_options);
        let emulation = Arc::new(ContextEmulation::default());
        let network = NetworkContext::new(
            default_options,
            default_transport,
            Arc::clone(&broker),
            UserContextId::default_context(),
            Arc::clone(&emulation),
        );
        let identity = network.identity();
        let local_storage = Arc::new(StorageAreas::default());
        store.load_local_storage(&local_storage)?;
        let indexed_db = Arc::new(StorageAreas::default());
        store.load_indexed_db(&indexed_db)?;
        Ok(Self {
            store,
            base_network: network_options,
            transport,
            broker,
            default_partition: Arc::new(StoragePartition {
                network,
                identity,
                services: PartitionServices {
                    cookies,
                    local_storage,
                    indexed_db,
                    object_urls: Arc::new(webstorage::ObjectUrlStore::default()),
                    events: Arc::new(RendererEventHub::default()),
                    init_scripts: Arc::new(ContextInitScripts::default()),
                    emulation,
                },
            }),
            ephemeral: RwLock::new(HashMap::new()),
            next_user_context: AtomicU64::new(1),
            sessions: Arc::new(SessionStorage::default()),
        })
    }

    fn partition(&self, context: &UserContextId) -> Option<Arc<StoragePartition>> {
        if context.is_default() {
            Some(Arc::clone(&self.default_partition))
        } else {
            self.ephemeral
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .get(context)
                .cloned()
        }
    }

    pub(crate) fn create_user_context(&self, options: ResolvedUserContextOptions) -> UserContextId {
        let raw = self.next_user_context.fetch_add(1, Ordering::Relaxed);
        let id = UserContextId(format!("user-context-{raw}"));
        let cookies = Arc::new(CookieStore::new(self.base_network.clock.clone()));
        let identity = options
            .identity
            .unwrap_or_else(|| self.base_network.identity.clone());
        let mut agent_options = self.base_network.clone();
        agent_options.identity = identity.clone();
        agent_options.cookie_jar = Some(cookies.jar());
        let transport = (self.transport)(&agent_options);
        let emulation = Arc::new(ContextEmulation::new(options.time_zone));
        let network = NetworkContext::new(
            agent_options,
            transport,
            Arc::clone(&self.broker),
            id.clone(),
            Arc::clone(&emulation),
        );
        self.ephemeral
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id.clone(),
                Arc::new(StoragePartition {
                    network,
                    identity,
                    services: PartitionServices {
                        cookies,
                        local_storage: Arc::new(StorageAreas::default()),
                        indexed_db: Arc::new(StorageAreas::default()),
                        object_urls: Arc::new(webstorage::ObjectUrlStore::default()),
                        events: Arc::new(RendererEventHub::default()),
                        init_scripts: Arc::new(ContextInitScripts::default()),
                        emulation,
                    },
                }),
            );
        id
    }

    pub(crate) fn remove_user_context(&self, id: &UserContextId) -> bool {
        if id.is_default() {
            return false;
        }
        self.ephemeral
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
            .is_some()
    }

    #[must_use]
    pub(crate) fn has_user_context(&self, id: &UserContextId) -> bool {
        id.is_default()
            || self
                .ephemeral
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(id)
    }

    #[must_use]
    pub(crate) fn user_contexts(&self) -> Vec<UserContextId> {
        let ephemeral = self
            .ephemeral
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut list = Vec::with_capacity(1 + ephemeral.len());
        list.push(UserContextId::default_context());
        let mut extra: Vec<UserContextId> = ephemeral.keys().cloned().collect();
        extra.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        list.extend(extra);
        list
    }

    #[must_use]
    pub(crate) fn identity(&self) -> net::ValidIdentity {
        self.default_partition.network.identity()
    }

    #[must_use]
    pub(crate) fn user_context_identity(
        &self,
        context: &UserContextId,
    ) -> Option<net::ValidIdentity> {
        self.partition(context)
            .map(|partition| partition.identity.clone())
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setTimezoneOverride
    #[must_use]
    pub(crate) fn set_user_context_time_zone(
        &self,
        context: &UserContextId,
        time_zone: Option<renderer::TimeZone>,
    ) -> bool {
        self.partition(context)
            .map(|partition| partition.services.emulation.set_time_zone(time_zone))
            .is_some()
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setUserAgentOverride
    #[must_use]
    pub(crate) fn set_user_context_identity_override(
        &self,
        context: &UserContextId,
        identity: Option<net::ValidIdentity>,
    ) -> bool {
        self.partition(context)
            .map(|partition| partition.services.emulation.set_identity(identity))
            .is_some()
    }

    pub(crate) fn add_context_init_script(
        &self,
        context: &UserContextId,
        source: String,
    ) -> Option<InitScriptId> {
        self.partition(context)
            .map(|partition| partition.services.init_scripts.add(source))
    }

    pub(crate) fn remove_context_init_script(
        &self,
        context: &UserContextId,
        id: InitScriptId,
    ) -> Option<bool> {
        self.partition(context)
            .map(|partition| partition.services.init_scripts.remove(id))
    }

    #[must_use]
    pub(crate) fn tab_network(&self, context: &UserContextId) -> Option<TabNetworkHandle> {
        self.partition(context)
            .map(|partition| partition.network.tab_handle())
    }

    #[must_use]
    pub(crate) fn partition_services(&self, context: &UserContextId) -> Option<PartitionServices> {
        self.partition(context)
            .map(|partition| partition.services.clone())
    }

    #[must_use]
    pub(crate) fn session_storage(&self) -> Arc<SessionStorage> {
        Arc::clone(&self.sessions)
    }

    #[must_use]
    pub(crate) fn clock(&self) -> net::Clock {
        self.base_network.clock.clone()
    }

    pub(crate) fn create_tab(&self, tab: TabId) {
        self.sessions.create(tab);
    }

    pub(crate) fn copy_session(&self, source: TabId, target: TabId) {
        self.sessions.copy(source, target);
    }

    pub(crate) fn close_tab(&self, tab: TabId) {
        self.sessions.remove_namespace(tab);
    }

    pub(crate) async fn persist(&self) -> io::Result<()> {
        let store = Arc::clone(&self.store);
        let cookies = Arc::clone(&self.default_partition.services.cookies);
        let local_storage = Arc::clone(&self.default_partition.services.local_storage);
        let indexed_db = Arc::clone(&self.default_partition.services.indexed_db);
        crate::profile::save::persist(store, cookies, local_storage, indexed_db).await
    }

    #[must_use]
    pub(crate) fn cookie_records(
        &self,
        context: &UserContextId,
        url: &Url,
    ) -> Vec<net::CookieRecord> {
        self.partition(context)
            .map_or_default(|partition| partition.services.cookies.cookie_records(url))
    }

    #[must_use]
    pub(crate) fn all_cookie_records(&self, context: &UserContextId) -> Vec<net::CookieRecord> {
        self.partition(context)
            .map_or_default(|partition| partition.services.cookies.all_records())
    }

    #[must_use]
    pub(crate) fn matching_cookie_records(
        &self,
        context: &UserContextId,
        filter: &net::CookieFilter,
    ) -> Vec<net::CookieRecord> {
        self.partition(context)
            .map_or_default(|partition| partition.services.cookies.matching_records(filter))
    }

    pub(crate) fn clear_cookies(&self, context: &UserContextId) {
        if let Some(partition) = self.partition(context) {
            partition.services.cookies.clear();
        }
    }

    pub(crate) fn clear_cache(&self, context: &UserContextId) {
        if let Some(partition) = self.partition(context) {
            partition.network.clear_cache();
        }
    }

    pub(crate) fn set_cache_disabled(&self, context: &UserContextId, disabled: bool) {
        if let Some(partition) = self.partition(context) {
            partition.network.set_cache_disabled(disabled);
        }
    }

    pub(crate) fn add_cookie(&self, context: &UserContextId, cookie: &str, url: &Url) -> bool {
        self.partition(context)
            .is_some_and(|partition| partition.services.cookies.add_cookie(cookie, url))
    }

    pub(crate) fn set_direct_cookie(
        &self,
        context: &UserContextId,
        cookie: &net::DirectCookie,
    ) -> bool {
        self.partition(context)
            .is_some_and(|partition| partition.services.cookies.set_direct(cookie.clone()))
    }

    pub(crate) fn delete_cookies(
        &self,
        context: &UserContextId,
        filter: &net::CookieFilter,
    ) -> usize {
        self.partition(context).map_or(0, |partition| {
            partition.services.cookies.delete_matching(filter)
        })
    }

    pub(crate) fn delete_cookies_for_url(
        &self,
        context: &UserContextId,
        url: &Url,
        name: Option<&str>,
    ) -> usize {
        self.partition(context).map_or(0, |partition| {
            partition.services.cookies.delete_for_url(url, name)
        })
    }

    pub(crate) fn broadcast_storage_change(
        &self,
        context: &UserContextId,
        origin: &webstorage::StorageKey,
        kind: webstorage::StorageKind,
        change: &webstorage::StorageChange,
    ) {
        if let Some(partition) = self.partition(context) {
            crate::storage::broadcast_storage_change(&partition.services, origin, kind, change);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{BrowserContext, ContextInitScripts, ResolvedUserContextOptions, UserContextId};
    use crate::intercept::NetworkBroker;
    use crate::profile::store::MemoryProfileStorage;

    fn context() -> BrowserContext {
        BrowserContext::open(
            Arc::new(MemoryProfileStorage),
            net::AgentOptions::default(),
            Arc::new(net::native_transport),
            Arc::new(NetworkBroker::new()),
        )
        .expect("context")
    }

    fn identity(value: &str) -> net::ValidIdentity {
        net::ValidIdentity::try_from(net::IdentitySpec::Custom(
            net::UserAgent::parse(value).expect("user agent"),
        ))
        .expect("valid identity")
    }

    fn emulation(
        context: &BrowserContext,
        user_context: &UserContextId,
    ) -> Arc<super::ContextEmulation> {
        context
            .partition_services(user_context)
            .expect("partition")
            .emulation
    }

    #[test]
    fn a_user_context_keeps_its_own_identity() {
        let context = context();
        let base = context.identity();
        let custom = identity("context-agent/1.0");
        let user_context = context.create_user_context(ResolvedUserContextOptions {
            identity: Some(custom.clone()),
            time_zone: None,
        });

        assert_eq!(
            context.user_context_identity(&user_context),
            Some(custom.clone()),
            "the context uses the identity it was created with"
        );
        assert_eq!(
            context
                .tab_network(&user_context)
                .expect("context network")
                .identity(),
            custom,
            "the partition agent carries the context identity"
        );
        assert_eq!(
            context.user_context_identity(&UserContextId::default_context()),
            Some(base),
            "the default context keeps the browser identity"
        );
    }

    #[test]
    fn a_user_context_keeps_its_default_time_zone() {
        let context = context();
        let zone = renderer::TimeZone::parse("Asia/Jakarta").expect("time zone");
        let user_context = context.create_user_context(ResolvedUserContextOptions {
            identity: None,
            time_zone: Some(zone.clone()),
        });

        assert_eq!(emulation(&context, &user_context).time_zone(), Some(zone));
        assert_eq!(
            emulation(&context, &UserContextId::default_context()).time_zone(),
            None,
            "the default context keeps the host zone"
        );
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setTimezoneOverride
    #[test]
    fn a_time_zone_override_shadows_the_context_default_until_cleared() {
        let context = context();
        let default = renderer::TimeZone::parse("Asia/Jakarta").expect("time zone");
        let emulated = renderer::TimeZone::parse("Europe/Berlin").expect("time zone");
        let user_context = context.create_user_context(ResolvedUserContextOptions {
            identity: None,
            time_zone: Some(default.clone()),
        });
        let other = context.create_user_context(ResolvedUserContextOptions::default());

        assert!(context.set_user_context_time_zone(&user_context, Some(emulated.clone())));
        assert_eq!(
            emulation(&context, &user_context).time_zone(),
            Some(emulated)
        );
        assert_eq!(
            emulation(&context, &other).time_zone(),
            None,
            "an override stays inside its user context"
        );
        assert!(context.set_user_context_time_zone(&user_context, None));
        assert_eq!(
            emulation(&context, &user_context).time_zone(),
            Some(default),
            "clearing the override restores the context default"
        );
    }

    // https://w3c.github.io/webdriver-bidi/#command-emulation-setUserAgentOverride
    #[test]
    fn an_identity_override_reaches_tabs_created_after_it() {
        let context = context();
        let custom = identity("emulated-agent/2.0");
        let user_context = context.create_user_context(ResolvedUserContextOptions::default());
        let before = context.tab_network(&user_context).expect("network");
        let base = before.identity();

        assert!(context.set_user_context_identity_override(&user_context, Some(custom.clone())));
        let after = context.tab_network(&user_context).expect("network");
        assert_eq!(after.identity(), custom, "a later tab reads the override");
        assert_eq!(before.identity(), custom, "an existing tab reads it too");
        assert_eq!(
            context
                .tab_network(&UserContextId::default_context())
                .expect("network")
                .identity(),
            context.identity(),
            "an override stays inside its user context"
        );

        let own = identity("tab-agent/3.0");
        after.set_identity(Some(own.clone()));
        assert_eq!(after.identity(), own, "a tab override takes precedence");
        after.set_identity(None);
        assert_eq!(after.identity(), custom);

        assert!(context.set_user_context_identity_override(&user_context, None));
        assert_eq!(after.identity(), base);
    }

    #[test]
    fn a_missing_user_context_takes_no_emulation_override() {
        let context = context();
        let missing = UserContextId::parse("user-context-999").expect("user context id");
        assert!(!context.set_user_context_time_zone(&missing, None));
        assert!(!context.set_user_context_identity_override(&missing, None));
    }

    #[test]
    fn context_init_scripts_precede_tab_scripts_and_remove_by_id() {
        let scripts = ContextInitScripts::default();
        let first = scripts.add("context-one".to_owned());
        let second = scripts.add("context-two".to_owned());
        let mounted = scripts.compose(&[(7, "tab".to_owned())]);

        assert_eq!(
            mounted,
            vec![
                (first.get(), "context-one".to_owned()),
                (second.get(), "context-two".to_owned()),
                (7, "tab".to_owned()),
            ],
            "context scripts run before the tab's own scripts"
        );
        assert!(scripts.remove(first));
        assert!(
            !scripts.remove(first),
            "removing a missing script reports false"
        );
        assert_eq!(
            scripts.compose(&[]),
            vec![(second.get(), "context-two".to_owned())]
        );
    }

    #[test]
    fn a_missing_user_context_owns_no_identity_or_scripts() {
        let context = context();
        let missing = UserContextId::parse("missing").expect("name");
        assert_eq!(context.user_context_identity(&missing), None);
        assert_eq!(
            context.add_context_init_script(&missing, "script".to_owned()),
            None
        );
    }
}
