// https://w3c.github.io/webdriver-bidi/#realm-id
// https://w3c.github.io/webdriver-bidi/#event-script-realmCreated
// https://w3c.github.io/webdriver-bidi/#event-script-realmDestroyed

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use browser::{FrameId, TabHandle, TabId, UserContextId};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::bidi::BidiState;
use crate::bidi::protocol::event_message;
use crate::session::format_context_id;

const REALM_CREATED: &str = "script.realmCreated";
const REALM_DESTROYED: &str = "script.realmDestroyed";

struct DocumentRealms {
    window: String,
    sandboxes: Vec<(String, String)>,
}

impl DocumentRealms {
    fn ids(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.window).chain(self.sandboxes.iter().map(|(_, id)| id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RealmTarget {
    pub(crate) tab: TabId,
    pub(crate) frame: FrameId,
    pub(crate) sandbox: Option<String>,
}

struct CreatedRealm {
    realm: String,
    sandbox: Option<String>,
}

fn fresh_id(next: &mut u64) -> String {
    *next += 1;
    format!("realm-{}", *next)
}

#[derive(Default)]
pub(crate) struct RealmRegistry {
    next: u64,
    documents: HashMap<(TabId, FrameId), DocumentRealms>,
}

impl RealmRegistry {
    fn window_realm_or_create(&mut self, tab: TabId, frame: FrameId) -> (String, bool) {
        let next = &mut self.next;
        match self.documents.entry((tab, frame)) {
            Entry::Occupied(entry) => (entry.get().window.clone(), false),
            Entry::Vacant(entry) => {
                let realm = fresh_id(next);
                entry.insert(DocumentRealms {
                    window: realm.clone(),
                    sandboxes: Vec::new(),
                });
                (realm, true)
            }
        }
    }

    // https://w3c.github.io/webdriver-bidi/#get-or-create-a-sandbox-realm
    fn sandbox_realm_or_create(
        &mut self,
        tab: TabId,
        frame: FrameId,
        name: &str,
    ) -> (String, Vec<CreatedRealm>) {
        let next = &mut self.next;
        let (document, window_created) = match self.documents.entry((tab, frame)) {
            Entry::Occupied(entry) => (entry.into_mut(), false),
            Entry::Vacant(entry) => {
                let window = fresh_id(next);
                let document = entry.insert(DocumentRealms {
                    window,
                    sandboxes: Vec::new(),
                });
                (document, true)
            }
        };
        let mut created = Vec::new();
        if window_created {
            created.push(CreatedRealm {
                realm: document.window.clone(),
                sandbox: None,
            });
        }
        if let Some((_, realm)) = document
            .sandboxes
            .iter()
            .find(|(existing, _)| existing == name)
        {
            return (realm.clone(), created);
        }
        let realm = fresh_id(next);
        document.sandboxes.push((name.to_owned(), realm.clone()));
        created.push(CreatedRealm {
            realm: realm.clone(),
            sandbox: Some(name.to_owned()),
        });
        (realm, created)
    }

    fn window_realm(&self, tab: TabId, frame: FrameId) -> Option<&str> {
        self.documents
            .get(&(tab, frame))
            .map(|document| document.window.as_str())
    }

    pub(crate) fn sandboxes(&self, tab: TabId, frame: FrameId) -> Vec<(String, String)> {
        self.documents
            .get(&(tab, frame))
            .map_or_else(Vec::new, |doc| doc.sandboxes.clone())
    }

    pub(crate) fn resolve(&self, realm: &str) -> Option<RealmTarget> {
        self.documents.iter().find_map(|(&(tab, frame), doc)| {
            if doc.window == realm {
                return Some(RealmTarget {
                    tab,
                    frame,
                    sandbox: None,
                });
            }
            doc.sandboxes
                .iter()
                .find(|(_, id)| id == realm)
                .map(|(name, _)| RealmTarget {
                    tab,
                    frame,
                    sandbox: Some(name.clone()),
                })
        })
    }

    pub(crate) fn remove_frame(&mut self, tab: TabId, frame: FrameId) -> Vec<String> {
        self.documents
            .remove(&(tab, frame))
            .map_or_else(Vec::new, |doc| doc.ids().cloned().collect())
    }

    pub(crate) fn remove_tab(&mut self, tab: TabId) -> Vec<String> {
        let mut keys: Vec<(TabId, FrameId)> = self
            .documents
            .keys()
            .filter(|(t, _)| *t == tab)
            .copied()
            .collect();
        keys.sort_by_key(|(_, frame)| *frame == FrameId::MAIN);
        let mut out = Vec::new();
        for key in keys {
            if let Some(doc) = self.documents.remove(&key) {
                out.extend(doc.ids().cloned());
            }
        }
        out
    }
}

fn serialize_origin(url: &str) -> String {
    url::Url::parse(url).map_or_else(|_| "null".to_owned(), |u| u.origin().ascii_serialization())
}

// https://w3c.github.io/webdriver-bidi/#get-the-realm-info
pub(crate) fn window_realm_info(
    tab: TabId,
    frame: FrameId,
    user_context: &UserContextId,
    url: &str,
    realm: &str,
    sandbox: Option<&str>,
) -> Value {
    let mut info = json!({
        "realm": realm,
        "origin": serialize_origin(url),
        "type": "window",
        "context": format_context_id(tab, frame),
        "userContext": user_context.as_str(),
    });
    if let Some(sb) = sandbox {
        info["sandbox"] = json!(sb);
    }
    info
}

async fn frame_url(tab: &TabHandle, frame: FrameId) -> String {
    tab.document_url_in(frame)
        .await
        .unwrap_or_else(|_| "about:blank".to_owned())
}

async fn emit_created(
    state: &Arc<BidiState>,
    tab: &TabHandle,
    frame: FrameId,
    realm: &str,
    sandbox: Option<&str>,
) {
    let url = frame_url(tab, frame).await;
    let info = window_realm_info(tab.id(), frame, tab.user_context(), &url, realm, sandbox);
    state
        .emit_with_context(
            REALM_CREATED,
            Some(tab.id()),
            Some(tab.user_context()),
            info,
        )
        .await;
}

async fn emit_destroyed(
    state: &Arc<BidiState>,
    tab: TabId,
    user_context: &UserContextId,
    realms: Vec<String>,
) {
    for realm in realms {
        state
            .emit_with_context(
                REALM_DESTROYED,
                Some(tab),
                Some(user_context),
                json!({ "realm": realm }),
            )
            .await;
    }
}

trait RealmAnnouncer {
    async fn created(&self, frame: FrameId, realm: &str, sandbox: Option<&str>);
}

struct TabAnnouncer<'a> {
    state: &'a Arc<BidiState>,
    tab: &'a TabHandle,
}

impl RealmAnnouncer for TabAnnouncer<'_> {
    async fn created(&self, frame: FrameId, realm: &str, sandbox: Option<&str>) {
        emit_created(self.state, self.tab, frame, realm, sandbox).await;
    }
}

async fn ensure_window(
    realms: &Mutex<RealmRegistry>,
    tab: TabId,
    frame: FrameId,
    announcer: &impl RealmAnnouncer,
) -> String {
    let (realm, created) = realms.lock().await.window_realm_or_create(tab, frame);
    if created {
        announcer.created(frame, &realm, None).await;
    }
    realm
}

async fn ensure_sandbox(
    realms: &Mutex<RealmRegistry>,
    tab: TabId,
    frame: FrameId,
    name: &str,
    announcer: &impl RealmAnnouncer,
) -> String {
    let (realm, created) = realms
        .lock()
        .await
        .sandbox_realm_or_create(tab, frame, name);
    for created in created {
        announcer
            .created(frame, &created.realm, created.sandbox.as_deref())
            .await;
    }
    realm
}

pub(crate) async fn ensure_window_realm(
    state: &Arc<BidiState>,
    tab: &TabHandle,
    frame: FrameId,
) -> String {
    ensure_window(&state.realms, tab.id(), frame, &TabAnnouncer { state, tab }).await
}

pub(crate) async fn ensure_sandbox_realm(
    state: &Arc<BidiState>,
    tab: &TabHandle,
    frame: FrameId,
    name: &str,
) -> String {
    ensure_sandbox(
        &state.realms,
        tab.id(),
        frame,
        name,
        &TabAnnouncer { state, tab },
    )
    .await
}

pub(crate) async fn ensure_tab_realms(
    state: &Arc<BidiState>,
    tab: &TabHandle,
    only_frame: Option<FrameId>,
) {
    let frames = match only_frame {
        Some(frame) => vec![frame],
        None => match tab.frames().await {
            Ok(frames) => frames.into_iter().map(|frame| frame.id).collect(),
            Err(_) => return,
        },
    };
    for frame in frames {
        ensure_window_realm(state, tab, frame).await;
    }
}

pub(crate) async fn ensure_all_realms(state: &Arc<BidiState>) {
    let Ok(tab_ids) = state.browser.tabs() else {
        return;
    };
    for tab_id in tab_ids {
        let Ok(tab) = state.browser.tab(tab_id) else {
            continue;
        };
        ensure_tab_realms(state, &tab, None).await;
    }
}

pub(crate) async fn on_tab_created(state: &Arc<BidiState>, tab_id: TabId) {
    let Ok(tab) = state.browser.tab(tab_id) else {
        return;
    };
    ensure_window_realm(state, &tab, FrameId::MAIN).await;
}

pub(crate) async fn on_tab_closed(
    state: &Arc<BidiState>,
    tab_id: TabId,
    user_context: &UserContextId,
) {
    let destroyed = state.realms.lock().await.remove_tab(tab_id);
    emit_destroyed(state, tab_id, user_context, destroyed).await;
}

// https://html.spec.whatwg.org/multipage/document-lifecycle.html#unload-a-document
pub(crate) async fn on_document_committed(state: &Arc<BidiState>, tab: &TabHandle, frame: FrameId) {
    let tab_id = tab.id();
    let destroyed = {
        let mut realms = state.realms.lock().await;
        if frame == FrameId::MAIN {
            realms.remove_tab(tab_id)
        } else {
            realms.remove_frame(tab_id, frame)
        }
    };
    emit_destroyed(state, tab_id, tab.user_context(), destroyed).await;
    ensure_window_realm(state, tab, frame).await;
}

pub(crate) async fn on_frame_attached(state: &Arc<BidiState>, tab: &TabHandle, frame: FrameId) {
    ensure_window_realm(state, tab, frame).await;
}

pub(crate) async fn on_frame_detached(state: &Arc<BidiState>, tab: &TabHandle, frame: FrameId) {
    let destroyed = state.realms.lock().await.remove_frame(tab.id(), frame);
    emit_destroyed(state, tab.id(), tab.user_context(), destroyed).await;
}

pub(crate) async fn tab_realms(
    state: &Arc<BidiState>,
    tab: &TabHandle,
    only_frame: Option<FrameId>,
) -> Vec<Value> {
    let frames = match only_frame {
        Some(frame) => vec![(frame, frame_url(tab, frame).await)],
        None => tab.frames().await.map_or_else(
            |_| Vec::new(),
            |frames| frames.into_iter().map(|f| (f.id, f.url)).collect(),
        ),
    };
    let realms = state.realms.lock().await;
    let mut out = Vec::new();
    for (frame, url) in frames {
        let Some(window) = realms.window_realm(tab.id(), frame) else {
            continue;
        };
        out.push(window_realm_info(
            tab.id(),
            frame,
            tab.user_context(),
            &url,
            window,
            None,
        ));
        for (name, id) in realms.sandboxes(tab.id(), frame) {
            out.push(window_realm_info(
                tab.id(),
                frame,
                tab.user_context(),
                &url,
                &id,
                Some(&name),
            ));
        }
    }
    out
}

// https://w3c.github.io/webdriver-bidi/#event-script-realmCreated
pub(crate) async fn emit_existing(state: &Arc<BidiState>, tabs: &[TabId]) {
    for &tab_id in tabs {
        let Ok(tab) = state.browser.tab(tab_id) else {
            continue;
        };
        for info in tab_realms(state, &tab, None).await {
            let _ = state.out_tx.send(event_message(REALM_CREATED, &info));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        created: std::cell::RefCell<Vec<(FrameId, String, Option<String>)>>,
    }

    impl Recorder {
        fn take(&self) -> Vec<(FrameId, String, Option<String>)> {
            std::mem::take(&mut *self.created.borrow_mut())
        }
    }

    impl RealmAnnouncer for Recorder {
        async fn created(&self, frame: FrameId, realm: &str, sandbox: Option<&str>) {
            self.created
                .borrow_mut()
                .push((frame, realm.to_owned(), sandbox.map(str::to_owned)));
        }
    }

    #[test]
    fn new_document_gets_fresh_realm_ids() {
        let tab = TabId::new(1);
        let mut reg = RealmRegistry::default();
        let (first, created) = reg.window_realm_or_create(tab, FrameId::MAIN);
        assert!(created);
        let (sandbox, created) = reg.sandbox_realm_or_create(tab, FrameId::MAIN, "s");
        assert_eq!(created.len(), 1);
        let (again, created) = reg.sandbox_realm_or_create(tab, FrameId::MAIN, "s");
        assert_eq!(again, sandbox);
        assert!(created.is_empty());
        let destroyed = reg.remove_tab(tab);
        assert_eq!(destroyed, vec![first.clone(), sandbox]);
        assert!(reg.resolve(&first).is_none());
        let (second, created) = reg.window_realm_or_create(tab, FrameId::MAIN);
        assert!(created);
        assert_ne!(first, second);
    }

    #[test]
    fn resolve_finds_window_and_sandbox() {
        let tab = TabId::new(2);
        let frame = FrameId::new(5);
        let mut reg = RealmRegistry::default();
        let (window, _) = reg.window_realm_or_create(tab, frame);
        let (sandbox, _) = reg.sandbox_realm_or_create(tab, frame, "box");
        assert_eq!(
            reg.resolve(&window),
            Some(RealmTarget {
                tab,
                frame,
                sandbox: None
            })
        );
        assert_eq!(
            reg.resolve(&sandbox),
            Some(RealmTarget {
                tab,
                frame,
                sandbox: Some("box".to_owned())
            })
        );
        assert!(reg.resolve("realm-unknown").is_none());
    }

    #[test]
    fn remove_tab_reports_child_frames_before_top_level() {
        let tab = TabId::new(3);
        let mut reg = RealmRegistry::default();
        let (top, _) = reg.window_realm_or_create(tab, FrameId::MAIN);
        let (child, _) = reg.window_realm_or_create(tab, FrameId::new(9));
        let other = reg.window_realm_or_create(TabId::new(4), FrameId::MAIN).0;
        assert_eq!(reg.remove_tab(tab), vec![child, top]);
        assert!(reg.resolve(&other).is_some());
    }

    #[tokio::test]
    async fn window_realm_is_announced_once_per_creation() {
        let tab = TabId::new(11);
        let frame = FrameId::MAIN;
        let realms = Mutex::new(RealmRegistry::default());
        let recorder = Recorder::default();

        let first = ensure_window(&realms, tab, frame, &recorder).await;
        assert_eq!(recorder.take(), vec![(frame, first.clone(), None)]);

        let second = ensure_window(&realms, tab, frame, &recorder).await;
        assert_eq!(second, first);
        assert_eq!(recorder.take(), Vec::new());
    }

    #[tokio::test]
    async fn sandbox_realm_announces_new_window_before_itself() {
        let tab = TabId::new(12);
        let frame = FrameId::new(7);
        let realms = Mutex::new(RealmRegistry::default());
        let recorder = Recorder::default();

        let sandbox = ensure_sandbox(&realms, tab, frame, "box", &recorder).await;
        let events = recorder.take();
        assert_eq!(events.len(), 2);
        let order: Vec<Option<String>> = events
            .iter()
            .map(|(_, _, sandbox)| sandbox.clone())
            .collect();
        assert_eq!(order, vec![None, Some("box".to_owned())]);
        let window = realms
            .lock()
            .await
            .window_realm(tab, frame)
            .map(str::to_owned);
        assert_eq!(
            events
                .iter()
                .find(|(_, _, sandbox)| sandbox.is_none())
                .map(|(_, realm, _)| realm.clone()),
            window
        );
        assert_eq!(
            events
                .iter()
                .find(|(_, _, sandbox)| sandbox.is_some())
                .map(|(_, realm, _)| realm.clone()),
            Some(sandbox.clone())
        );

        let again = ensure_sandbox(&realms, tab, frame, "box", &recorder).await;
        assert_eq!(again, sandbox);
        assert_eq!(recorder.take(), Vec::new());
    }
}
