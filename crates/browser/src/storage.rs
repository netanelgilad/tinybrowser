// https://html.spec.whatwg.org/multipage/webstorage.html#the-localstorage-attribute
// https://w3c.github.io/IndexedDB/#database

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use net::{
    Clock, CookieFilter, CookieJar, CookieOp, CookieRecord, DirectCookie, InitiatorKind,
    RetrievalKind, SameSiteCookiePolicy, ScriptCookieWrite,
};
use renderer::ScriptCookie;
use url::Url;
use webstorage::{StorageKey, StorageKind};

use crate::actor::TabId;
use crate::broadcast::{ContextEvent, StorageBroadcast};
use crate::context::PartitionServices;

pub(crate) use webstorage::StorageAreas;
pub(crate) type SessionStorage = webstorage::SessionStorage<TabId>;

// https://html.spec.whatwg.org/multipage/webstorage.html#the-localstorage-attribute
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OriginStorage {
    pub origin: String,
    pub entries: Vec<(String, String)>,
}

// https://html.spec.whatwg.org/multipage/webstorage.html#the-localstorage-attribute
// https://w3c.github.io/IndexedDB/#database
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageState {
    pub cookies: Vec<CookieRecord>,
    pub local_storage: Vec<OriginStorage>,
    pub indexed_db: Vec<OriginStorage>,
}

pub(crate) fn group_origin_rows(rows: Vec<(String, String, String)>) -> Vec<OriginStorage> {
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (origin, key, value) in rows {
        groups.entry(origin).or_default().push((key, value));
    }
    groups
        .into_iter()
        .map(|(origin, entries)| OriginStorage { origin, entries })
        .collect()
}

pub(crate) fn origin_storage_rows(
    groups: Vec<OriginStorage>,
) -> Option<Vec<(String, String, String)>> {
    let mut rows = Vec::new();
    for group in groups {
        let key = StorageKey::parse(&group.origin)?;
        let origin = key.to_string();
        for (key, value) in group.entries {
            rows.push((origin.clone(), key, value));
        }
    }
    Some(rows)
}

pub(crate) fn changed_origins(
    before: &[(String, String, String)],
    after: &[(String, String, String)],
) -> Vec<String> {
    let group = |rows: &[(String, String, String)]| {
        let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (origin, key, value) in rows {
            groups
                .entry(origin.clone())
                .or_default()
                .push((key.clone(), value.clone()));
        }
        groups
    };
    let before = group(before);
    let after = group(after);
    let origins: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    origins
        .into_iter()
        .filter(|origin| before.get(*origin) != after.get(*origin))
        .cloned()
        .collect()
}

pub(crate) fn storage_event_url(origin: &StorageKey) -> String {
    net::origin_url(origin.origin()).map_or_default(|url| url.to_string())
}

pub(crate) fn broadcast_storage_change(
    partition: &PartitionServices,
    origin: &StorageKey,
    kind: StorageKind,
    change: &webstorage::StorageChange,
) {
    partition
        .events
        .broadcast(&ContextEvent::Storage(StorageBroadcast {
            origin: origin.clone(),
            kind,
            key: change.key.clone(),
            old_value: change.old_value.clone(),
            new_value: change.new_value.clone(),
            url: storage_event_url(origin),
            source: None,
        }));
}

// https://httpwg.org/http-extensions/draft-ietf-httpbis-rfc6265bis.html
pub(crate) struct CookieStore {
    jar: Arc<Mutex<CookieJar>>,
    clock: Clock,
}

impl CookieStore {
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            jar: Arc::new(Mutex::new(CookieJar::default())),
            clock,
        }
    }

    pub(crate) fn jar(&self) -> Arc<Mutex<CookieJar>> {
        Arc::clone(&self.jar)
    }

    fn lock(&self) -> MutexGuard<'_, CookieJar> {
        self.jar.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fetch_op<'a>(
        &self,
        url: &'a Url,
        origin: &'a url::Origin,
        kind: RetrievalKind,
        partition_key: Option<&'a str>,
    ) -> CookieOp<'a> {
        CookieOp {
            url,
            now: self.clock.now(),
            kind,
            initiator_kind: InitiatorKind::Fetch,
            method_is_safe: true,
            initiator: Some(origin),
            cross_site_redirect: false,
            same_site_policy: SameSiteCookiePolicy::All,
            partition_key,
        }
    }

    pub(crate) fn cookies_for(&self, url: &Url, partition_key: Option<&str>) -> String {
        let origin = url.origin();
        self.lock().cookie_string(self.fetch_op(
            url,
            &origin,
            RetrievalKind::NonHttp,
            partition_key,
        ))
    }

    pub(crate) fn set_cookie(&self, value: &str, url: &Url, partition_key: Option<&str>) {
        let origin = url.origin();
        let _stored = self.lock().store(
            value,
            self.fetch_op(url, &origin, RetrievalKind::NonHttp, partition_key),
        );
    }

    pub(crate) fn cookie_store_records(
        &self,
        url: &Url,
        partition_key: Option<&str>,
    ) -> Vec<ScriptCookie> {
        let origin = url.origin();
        self.lock()
            .records_for(self.fetch_op(url, &origin, RetrievalKind::NonHttp, partition_key))
            .into_iter()
            .map(|record| ScriptCookie::from_record(&record))
            .collect()
    }

    pub(crate) fn cookie_store_store(
        &self,
        write: &ScriptCookieWrite,
        url: &Url,
        partition_key: Option<&str>,
    ) {
        let origin = url.origin();
        self.lock().store_script(
            write,
            self.fetch_op(url, &origin, RetrievalKind::NonHttp, partition_key),
        );
    }

    pub(crate) fn cookie_records(&self, url: &Url) -> Vec<CookieRecord> {
        let origin = url.origin();
        self.lock()
            .records_for(self.fetch_op(url, &origin, RetrievalKind::Http, None))
    }

    pub(crate) fn add_cookie(&self, cookie: &str, url: &Url) -> bool {
        let origin = url.origin();
        self.lock().store(
            cookie,
            self.fetch_op(url, &origin, RetrievalKind::Http, None),
        )
    }

    pub(crate) fn all_records(&self) -> Vec<CookieRecord> {
        let now = self.clock.now();
        self.lock().all_records(now)
    }

    pub(crate) fn matching_records(&self, filter: &CookieFilter) -> Vec<CookieRecord> {
        let now = self.clock.now();
        self.lock().matching_records(filter, now)
    }

    pub(crate) fn set_direct(&self, cookie: DirectCookie) -> bool {
        let now = self.clock.now();
        self.lock().set_direct(cookie, now)
    }

    pub(crate) fn delete_matching(&self, filter: &CookieFilter) -> usize {
        let now = self.clock.now();
        self.lock().delete_matching(filter, now)
    }

    pub(crate) fn delete_for_url(&self, url: &Url, name: Option<&str>) -> usize {
        let origin = url.origin();
        self.lock()
            .delete_for_url(self.fetch_op(url, &origin, RetrievalKind::Http, None), name)
    }

    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    pub(crate) fn import(&self, records: Vec<CookieRecord>) {
        self.lock().restore(records, self.clock.now());
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn export(&self) -> Vec<CookieRecord> {
        self.lock().snapshot()
    }

    pub(crate) fn can_restore(&self, records: &[CookieRecord]) -> bool {
        self.lock().validate_restore(records, self.clock.now())
    }
}
