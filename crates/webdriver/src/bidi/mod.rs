// https://w3c.github.io/webdriver-bidi/

pub(crate) mod browser_mod;
pub(crate) mod browsing_context;
pub(crate) mod emulation;
pub(crate) mod input;
pub(crate) mod network;
pub(crate) mod protocol;
pub(crate) mod script;
pub(crate) mod session;
pub(crate) mod storage;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};
use std::task::{Context, Poll};

use browser::{
    AutomationSession, BrowserHandle, BrowserLifecycleEvent, FrameId, NetworkEvent,
    NetworkRequestId, PromptEvent, TabEvent, TabHandle, TabId, UserContextId, now_millis,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::bidi::protocol::{BidiError, BidiResult, error_response, event_message, ok_response};
use crate::core::Flow;
use crate::session::{Sessions, format_context_id};

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

fn lock<T>(mutex: &SyncMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) const BIDI_CHANNEL_BINDING: &str = "__tbBidiChannelEmit";

enum SubscriptionScope {
    Global,
    Contexts(HashSet<TabId>),
    UserContexts(HashSet<UserContextId>),
}

struct SubscriptionEntry {
    id: String,
    events: HashSet<String>,
    scope: SubscriptionScope,
}

#[derive(Default)]
pub(crate) struct SubscriptionSet {
    entries: Vec<SubscriptionEntry>,
}

impl SubscriptionSet {
    pub(crate) fn subscribe(
        &mut self,
        id: String,
        events: &[String],
        contexts: Option<&[TabId]>,
        user_contexts: Option<&[UserContextId]>,
    ) {
        let expanded: HashSet<String> = expand_events(events).into_iter().collect();
        let scope = if let Some(contexts) = contexts {
            SubscriptionScope::Contexts(contexts.iter().copied().collect())
        } else if let Some(user_contexts) = user_contexts {
            SubscriptionScope::UserContexts(user_contexts.iter().cloned().collect())
        } else {
            SubscriptionScope::Global
        };
        self.entries.push(SubscriptionEntry {
            id,
            events: expanded,
            scope,
        });
    }

    pub(crate) fn unsubscribe_by_ids(&mut self, ids: &[String]) -> Result<(), BidiError> {
        for id in ids {
            if !self.entries.iter().any(|entry| entry.id == *id) {
                return Err(BidiError::invalid_argument(format!(
                    "unknown subscription id: {id}"
                )));
            }
        }
        let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        self.entries
            .retain(|entry| !id_set.contains(entry.id.as_str()));
        Ok(())
    }

    pub(crate) fn unsubscribe_by_events(
        &mut self,
        events: &[String],
        contexts: Option<&[TabId]>,
    ) -> Result<(), BidiError> {
        let expanded = expand_events(events);
        if let Some(contexts) = contexts {
            for &tab in contexts {
                for event in &expanded {
                    let exists = self.entries.iter().any(|entry| {
                        entry.events.contains(event)
                            && matches!(&entry.scope, SubscriptionScope::Contexts(set) if set.contains(&tab))
                    });
                    if !exists {
                        return Err(BidiError::invalid_argument(format!(
                            "not subscribed to {event}"
                        )));
                    }
                }
            }
            for &tab in contexts {
                let mut split_entries = Vec::new();
                for entry in &mut self.entries {
                    if let SubscriptionScope::Contexts(ref mut set) = entry.scope
                        && set.contains(&tab)
                    {
                        let removed: Vec<String> = expanded
                            .iter()
                            .filter(|ev| entry.events.contains(*ev))
                            .cloned()
                            .collect();
                        if !removed.is_empty() {
                            if set.len() == 1 {
                                for ev in &removed {
                                    entry.events.remove(ev);
                                }
                            } else {
                                set.remove(&tab);
                                let remaining_events: HashSet<String> = entry
                                    .events
                                    .iter()
                                    .filter(|ev| !removed.contains(*ev))
                                    .cloned()
                                    .collect();
                                if !remaining_events.is_empty() {
                                    let mut single = HashSet::new();
                                    single.insert(tab);
                                    split_entries.push(SubscriptionEntry {
                                        id: entry.id.clone(),
                                        events: remaining_events,
                                        scope: SubscriptionScope::Contexts(single),
                                    });
                                }
                            }
                        }
                    }
                }
                self.entries.extend(split_entries);
            }
        } else {
            for event in &expanded {
                let exists = self.entries.iter().any(|entry| {
                    entry.events.contains(event) && matches!(entry.scope, SubscriptionScope::Global)
                });
                if !exists {
                    return Err(BidiError::invalid_argument(format!(
                        "not subscribed to {event}"
                    )));
                }
            }
            for entry in &mut self.entries {
                if matches!(entry.scope, SubscriptionScope::Global) {
                    for event in &expanded {
                        entry.events.remove(event);
                    }
                }
            }
        }
        self.entries.retain(|entry| !entry.events.is_empty());
        Ok(())
    }

    #[must_use]
    pub(crate) fn matches(
        &self,
        event: &str,
        tab: Option<TabId>,
        user_context: Option<&UserContextId>,
    ) -> bool {
        self.entries.iter().any(|entry| {
            if !entry.events.contains(event) {
                return false;
            }
            match &entry.scope {
                SubscriptionScope::Global => true,
                SubscriptionScope::Contexts(set) => tab.is_some_and(|t| set.contains(&t)),
                SubscriptionScope::UserContexts(set) => {
                    user_context.is_some_and(|uc| set.contains(uc))
                }
            }
        })
    }
}

pub(crate) fn expand_events(events: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in events {
        match name.as_str() {
            "browsingContext" => {
                for ev in [
                    "browsingContext.contextCreated",
                    "browsingContext.contextDestroyed",
                    "browsingContext.navigationStarted",
                    "browsingContext.fragmentNavigated",
                    "browsingContext.domContentLoaded",
                    "browsingContext.load",
                    "browsingContext.navigationAborted",
                    "browsingContext.navigationFailed",
                    "browsingContext.navigationCommitted",
                    "browsingContext.userPromptOpened",
                    "browsingContext.userPromptClosed",
                ] {
                    out.push(ev.to_owned());
                }
            }
            "network" => {
                for ev in [
                    "network.beforeRequestSent",
                    "network.responseStarted",
                    "network.responseCompleted",
                    "network.fetchError",
                    "network.authRequired",
                ] {
                    out.push(ev.to_owned());
                }
            }
            "log" => out.push("log.entryAdded".to_owned()),
            "script" => {
                for ev in [
                    "script.message",
                    "script.realmCreated",
                    "script.realmDestroyed",
                ] {
                    out.push(ev.to_owned());
                }
            }
            "input" => out.push("input.fileDialogOpened".to_owned()),
            other => out.push(other.to_owned()),
        }
    }
    out
}

pub(crate) fn is_known_event_or_module(name: &str) -> bool {
    matches!(
        name,
        "browsingContext"
            | "browsingContext.contextCreated"
            | "browsingContext.contextDestroyed"
            | "browsingContext.navigationStarted"
            | "browsingContext.fragmentNavigated"
            | "browsingContext.domContentLoaded"
            | "browsingContext.load"
            | "browsingContext.navigationAborted"
            | "browsingContext.navigationFailed"
            | "browsingContext.navigationCommitted"
            | "browsingContext.userPromptOpened"
            | "browsingContext.userPromptClosed"
            | "browsingContext.historyUpdated"
            | "browsingContext.downloadWillBegin"
            | "browsingContext.downloadEnd"
            | "network"
            | "network.beforeRequestSent"
            | "network.responseStarted"
            | "network.responseCompleted"
            | "network.fetchError"
            | "network.authRequired"
            | "log"
            | "log.entryAdded"
            | "script"
            | "script.message"
            | "script.realmCreated"
            | "script.realmDestroyed"
            | "input"
            | "input.fileDialogOpened"
    )
}

pub(crate) enum CollectorScope {
    Global,
    Contexts(HashSet<TabId>),
    UserContexts(HashSet<UserContextId>),
}

pub(crate) struct DataCollector {
    pub(crate) data_types: Vec<String>,
    pub(crate) max_encoded_data_size: u64,
    pub(crate) scope: CollectorScope,
    pub(crate) disowned: HashSet<(String, NetworkRequestId)>,
}

pub(crate) struct BufferedLogEntry {
    pub(crate) tab: TabId,
    pub(crate) user_context: UserContextId,
    pub(crate) params: Value,
}

pub(crate) type SandboxMap = HashMap<(TabId, FrameId), HashSet<String>>;

// https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigation-id
#[derive(Default)]
pub(crate) struct Navigations {
    requested: HashMap<(TabId, FrameId), String>,
    started: HashMap<(TabId, FrameId), StartedNavigation>,
    loading: HashMap<(TabId, FrameId), String>,
}

struct StartedNavigation {
    id: String,
    url: String,
}

impl Navigations {
    pub(crate) fn request(&mut self, tab: TabId, frame: FrameId) -> String {
        let id = new_navigation_id();
        self.requested.insert((tab, frame), id.clone());
        id
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-navigationStarted
    fn start(&mut self, key: (TabId, FrameId), url: &str) -> String {
        let id = self
            .requested
            .remove(&key)
            .unwrap_or_else(new_navigation_id);
        self.started.insert(
            key,
            StartedNavigation {
                id: id.clone(),
                url: url.to_owned(),
            },
        );
        id
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-navigationCommitted
    fn commit(&mut self, key: (TabId, FrameId)) -> Option<String> {
        let id = self.started.remove(&key).map(|nav| nav.id);
        match &id {
            Some(id) => self.loading.insert(key, id.clone()),
            None => self.loading.remove(&key),
        };
        id
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-domContentLoaded
    fn loading(&self, key: (TabId, FrameId)) -> Option<String> {
        self.loading.get(&key).cloned()
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-load
    fn loaded(&mut self, key: (TabId, FrameId)) -> Option<String> {
        self.loading.remove(&key)
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-fragmentNavigated
    fn same_document(&mut self, key: (TabId, FrameId)) -> String {
        self.requested
            .remove(&key)
            .unwrap_or_else(new_navigation_id)
    }

    // https://w3c.github.io/webdriver-bidi/#type-network-BaseParameters
    fn for_request(&self, key: (TabId, FrameId)) -> Option<String> {
        self.started
            .get(&key)
            .map(|nav| nav.id.clone())
            .or_else(|| self.requested.get(&key).cloned())
            .or_else(|| self.loading.get(&key).cloned())
    }

    // https://w3c.github.io/webdriver-bidi/#event-browsingContext-navigationFailed
    fn fail(&mut self, key: (TabId, FrameId)) -> (Option<String>, Option<String>) {
        match self.started.remove(&key) {
            Some(nav) => (Some(nav.id), Some(nav.url)),
            None => (self.requested.remove(&key), None),
        }
    }
}

fn new_navigation_id() -> String {
    crate::session::random_id().unwrap_or_else(|_| "nav-1".to_owned())
}

pub(crate) struct BidiState {
    pub(crate) sessions: Arc<Mutex<Sessions>>,
    pub(crate) browser: BrowserHandle,
    pub(crate) automation: AutomationSession,
    pub(crate) flow: Flow,
    pub(crate) session_id: Mutex<Option<String>>,
    pub(crate) subscriptions: Arc<Mutex<SubscriptionSet>>,
    pub(crate) out_tx: mpsc::UnboundedSender<Value>,
    pub(crate) attached_tabs: SyncMutex<HashMap<TabId, mpsc::UnboundedSender<()>>>,
    pub(crate) attaching_tabs: SyncMutex<HashSet<TabId>>,
    pub(crate) pending_tasks: SyncMutex<Vec<Task>>,
    pub(crate) navigations: Arc<Mutex<Navigations>>,
    pub(crate) sandboxes: Arc<Mutex<SandboxMap>>,
    pub(crate) log_buffer: Arc<Mutex<VecDeque<BufferedLogEntry>>>,
    pub(crate) data_collectors: Arc<Mutex<HashMap<String, DataCollector>>>,
}

impl BidiState {
    pub(crate) async fn emit(&self, method: &str, tab: Option<TabId>, params: Value) -> bool {
        let uc = tab.and_then(|t| self.user_context_of(t));
        self.emit_with_context(method, tab, uc.as_ref(), params)
            .await
    }

    pub(crate) fn user_context_of(&self, tab: TabId) -> Option<UserContextId> {
        self.browser.tab(tab).ok().map(|h| h.user_context().clone())
    }

    // https://w3c.github.io/webdriver-bidi/#type-browsingContext-NavigationInfo
    // https://w3c.github.io/webdriver-bidi/#type-network-BaseParameters
    pub(crate) async fn emit_with_user_context(
        &self,
        method: &str,
        tab: Option<TabId>,
        mut params: Value,
    ) -> bool {
        let uc = tab.and_then(|t| self.user_context_of(t));
        if let Some(obj) = params.as_object_mut() {
            obj.insert(
                "userContext".into(),
                uc.as_ref().map_or(Value::Null, |uc| json!(uc.as_str())),
            );
        }
        self.emit_with_context(method, tab, uc.as_ref(), params)
            .await
    }

    pub(crate) async fn emit_with_context(
        &self,
        method: &str,
        tab: Option<TabId>,
        user_context: Option<&UserContextId>,
        params: Value,
    ) -> bool {
        let subscribed = self
            .subscriptions
            .lock()
            .await
            .matches(method, tab, user_context);
        if subscribed {
            let _ = self.out_tx.send(event_message(method, &params));
        }
        subscribed
    }

    pub(crate) async fn emit_or_buffer_log(
        &self,
        tab: TabId,
        user_context: UserContextId,
        params: Value,
    ) {
        if !self
            .emit_with_context(
                "log.entryAdded",
                Some(tab),
                Some(&user_context),
                params.clone(),
            )
            .await
        {
            let mut buf = self.log_buffer.lock().await;
            if buf.len() >= 128 {
                buf.pop_front();
            }
            buf.push_back(BufferedLogEntry {
                tab,
                user_context,
                params,
            });
        }
    }

    pub(crate) fn attach_tab(self: &Arc<Self>, tab_id: TabId) {
        {
            let attached = lock(&self.attached_tabs);
            if attached.contains_key(&tab_id) {
                return;
            }
        }
        {
            let mut attaching = lock(&self.attaching_tabs);
            if !attaching.insert(tab_id) {
                return;
            }
        }
        let Ok(tab) = self.browser.tab(tab_id) else {
            lock(&self.attaching_tabs).remove(&tab_id);
            return;
        };
        let Ok(rx) = tab.subscribe() else {
            lock(&self.attaching_tabs).remove(&tab_id);
            return;
        };
        let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
        lock(&self.attached_tabs).insert(tab_id, cancel_tx);
        lock(&self.attaching_tabs).remove(&tab_id);
        let state = Arc::clone(self);
        lock(&self.pending_tasks).push(Box::pin(async move {
            forward_tab_events(&state, tab_id, tab, rx, cancel_rx).await;
            lock(&state.attached_tabs).remove(&tab_id);
        }));
    }

    pub(crate) fn attach_all_existing_tabs(self: &Arc<Self>) {
        if let Ok(ids) = self.browser.tabs() {
            for id in ids {
                self.attach_tab(id);
            }
        }
    }
}

async fn forward_tab_events(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: TabHandle,
    mut rx: mpsc::Receiver<TabEvent>,
    mut cancel: mpsc::UnboundedReceiver<()>,
) {
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.recv() => break,
            event = rx.recv() => match event {
                Some(event) => event,
                None => break,
            },
        };
        forward_tab_event(state, tab_id, &tab, event).await;
    }
}

fn lifecycle_task(
    state: Arc<BidiState>,
    mut rx: broadcast::Receiver<BrowserLifecycleEvent>,
) -> Task {
    Box::pin(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    logging::warn!(
                        target: "webdriver::bidi",
                        "lifecycle broadcast lagged by {skipped} events; resyncing tabs"
                    );
                    state.attach_all_existing_tabs();
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            match event {
                BrowserLifecycleEvent::TabCreated {
                    tab,
                    user_context,
                    opener,
                } => {
                    state.attach_tab(tab);
                    let info = json!({
                        "context": format_context_id(tab, FrameId::MAIN),
                        "url": "about:blank",
                        "children": null,
                        "parent": null,
                        "userContext": user_context.as_str(),
                        "originalOpener": opener.map(|id| format_context_id(id, FrameId::MAIN)),
                        "clientWindow": format_context_id(tab, FrameId::MAIN),
                    });
                    state
                        .emit_with_context(
                            "browsingContext.contextCreated",
                            Some(tab),
                            Some(&user_context),
                            info,
                        )
                        .await;
                }
                BrowserLifecycleEvent::TabClosed { tab, user_context } => {
                    let info = json!({
                        "context": format_context_id(tab, FrameId::MAIN),
                        "url": "about:blank",
                        "children": [],
                        "parent": null,
                        "userContext": user_context.as_str(),
                        "originalOpener": null,
                        "clientWindow": format_context_id(tab, FrameId::MAIN),
                    });
                    state
                        .emit_with_context(
                            "browsingContext.contextDestroyed",
                            Some(tab),
                            Some(&user_context),
                            info,
                        )
                        .await;
                    if let Some(cancel) = lock(&state.attached_tabs).remove(&tab) {
                        let _ = cancel.send(());
                    }
                }
            }
        }
    })
}

fn network_task(state: Arc<BidiState>, mut rx: broadcast::Receiver<NetworkEvent>) -> Task {
    Box::pin(async move {
        loop {
            match rx.recv().await {
                Ok(event) => forward_network_event(&state, event).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    logging::warn!(
                        target: "webdriver::bidi",
                        "network broadcast lagged by {skipped} events"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn prompt_task(state: Arc<BidiState>, mut rx: broadcast::Receiver<PromptEvent>) -> Task {
    Box::pin(async move {
        loop {
            match rx.recv().await {
                Ok(event) => forward_prompt_event(&state, event).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    logging::warn!(
                        target: "webdriver::bidi",
                        "prompt broadcast lagged by {skipped} events"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

pub struct Connection {
    state: Arc<BidiState>,
    tasks: Vec<Task>,
    out_rx: mpsc::UnboundedReceiver<Value>,
    outbound: Vec<String>,
    standalone: bool,
}

impl Connection {
    pub(crate) async fn new(
        sessions: Arc<Mutex<Sessions>>,
        flow: Flow,
        initial_session: Option<String>,
    ) -> Self {
        let browser = {
            let guard = sessions.lock().await;
            guard.browser.clone()
        };
        let (out_tx, out_rx) = mpsc::unbounded_channel::<Value>();
        let automation = browser.open_automation_session();
        let lifecycle_rx = automation.subscribe_lifecycle();
        let network_rx = automation.subscribe_network();
        let prompt_rx = automation.subscribe_prompts();
        let standalone = initial_session.is_none();
        let state = Arc::new(BidiState {
            sessions,
            browser,
            automation,
            flow,
            session_id: Mutex::new(initial_session),
            subscriptions: Arc::new(Mutex::new(SubscriptionSet::default())),
            out_tx,
            attached_tabs: SyncMutex::new(HashMap::new()),
            attaching_tabs: SyncMutex::new(HashSet::new()),
            pending_tasks: SyncMutex::new(Vec::new()),
            navigations: Arc::new(Mutex::new(Navigations::default())),
            sandboxes: Arc::new(Mutex::new(HashMap::new())),
            log_buffer: Arc::new(Mutex::new(VecDeque::new())),
            data_collectors: Arc::new(Mutex::new(HashMap::new())),
        });
        state.attach_all_existing_tabs();
        let mut tasks = vec![
            lifecycle_task(Arc::clone(&state), lifecycle_rx),
            network_task(Arc::clone(&state), network_rx),
            prompt_task(Arc::clone(&state), prompt_rx),
        ];
        tasks.append(&mut *lock(&state.pending_tasks));
        Self {
            state,
            tasks,
            out_rx,
            outbound: Vec::new(),
            standalone,
        }
    }

    pub fn handle(&mut self, text: &str) {
        let state = Arc::clone(&self.state);
        let text = text.to_owned();
        self.tasks.push(Box::pin(async move {
            let reply = handle_message(&state, &text).await;
            let _ = state.out_tx.send(reply);
        }));
    }

    #[must_use]
    pub fn take_outbound(&mut self) -> Vec<String> {
        std::mem::take(&mut self.outbound)
    }

    pub fn poll(&mut self, context: &mut Context<'_>) -> Poll<()> {
        self.tasks.append(&mut *lock(&self.state.pending_tasks));
        let mut index = 0;
        while index < self.tasks.len() {
            if self.tasks[index].as_mut().poll(context).is_ready() {
                let _completed = self.tasks.swap_remove(index);
            } else {
                index += 1;
            }
        }
        self.tasks.append(&mut *lock(&self.state.pending_tasks));
        while let Poll::Ready(Some(value)) = self.out_rx.poll_recv(context) {
            self.outbound.push(value.to_string());
        }
        if self.state.flow.shutdown_requested() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    pub async fn wait(&mut self) {
        std::future::poll_fn(|context| {
            let _ = self.poll(context);
            if self.outbound.is_empty() && !self.state.flow.shutdown_requested() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    pub async fn close(mut self) {
        self.tasks.clear();
        lock(&self.state.pending_tasks).clear();
        if self.standalone {
            let _ = session::end(&self.state).await;
        }
    }
}

async fn handle_message(state: &Arc<BidiState>, raw: &str) -> Value {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(err) => {
            return error_response(None, &BidiError::invalid_argument(err.to_string()));
        }
    };
    let Some(obj) = parsed.as_object() else {
        return error_response(
            None,
            &BidiError::invalid_argument("command must be a JSON object"),
        );
    };
    let Some(id) = obj.get("id").and_then(Value::as_u64) else {
        return error_response(
            None,
            &BidiError::invalid_argument("command id must be a non-negative integer"),
        );
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return error_response(
            Some(id),
            &BidiError::invalid_argument("command method must be a string"),
        );
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return error_response(
            Some(id),
            &BidiError::invalid_argument("command params must be an object"),
        );
    }
    match dispatch_command(state, method, &params).await {
        Ok(result) => ok_response(id, &result),
        Err(err) => error_response(Some(id), &err),
    }
}

async fn dispatch_command(state: &Arc<BidiState>, method: &str, params: &Value) -> BidiResult {
    match method {
        // https://w3c.github.io/webdriver-bidi/#module-session
        "session.status" => session::status(state).await,
        "session.new" => session::new(state, params).await,
        "session.end" => session::end(state).await,
        "session.subscribe" => session::subscribe(state, params).await,
        "session.unsubscribe" => session::unsubscribe(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-browser
        "browser.close" => Ok(browser_mod::close(state)),
        "browser.createUserContext" => browser_mod::create_user_context(state, params).await,
        "browser.getUserContexts" => browser_mod::get_user_contexts(state),
        "browser.removeUserContext" => browser_mod::remove_user_context(state, params).await,
        "browser.getClientWindows" => browser_mod::get_client_windows(state).await,
        "browser.setClientWindowState" => browser_mod::set_client_window_state(state, params).await,
        "browser.setDownloadBehavior" => browser_mod::set_download_behavior(state, params),

        // https://w3c.github.io/webdriver-bidi/#module-browsingContext
        "browsingContext.create" => browsing_context::create(state, params).await,
        "browsingContext.close" => browsing_context::close(state, params).await,
        "browsingContext.getTree" => browsing_context::get_tree(state, params).await,
        "browsingContext.navigate" => browsing_context::navigate(state, params).await,
        "browsingContext.reload" => browsing_context::reload(state, params).await,
        "browsingContext.traverseHistory" => {
            browsing_context::traverse_history(state, params).await
        }
        "browsingContext.activate" => browsing_context::activate(state, params).await,
        "browsingContext.setViewport" => browsing_context::set_viewport(state, params).await,
        "browsingContext.captureScreenshot" => {
            browsing_context::capture_screenshot(state, params).await
        }
        "browsingContext.locateNodes" => browsing_context::locate_nodes(state, params).await,
        "browsingContext.handleUserPrompt" => {
            browsing_context::handle_user_prompt(state, params).await
        }
        "browsingContext.setBypassCSP" => browsing_context::set_bypass_csp(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-script
        "script.evaluate" => script::evaluate(state, params).await,
        "script.callFunction" => script::call_function(state, params).await,
        "script.addPreloadScript" => script::add_preload_script(state, params).await,
        "script.removePreloadScript" => script::remove_preload_script(state, params).await,
        "script.disown" => script::disown(state, params).await,
        "script.getRealms" => script::get_realms(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-network
        "network.addIntercept" => network::add_intercept(state, params).await,
        "network.removeIntercept" => network::remove_intercept(state, params),
        "network.continueRequest" => network::continue_request(state, params),
        "network.continueResponse" => network::continue_response(state, params),
        "network.provideResponse" => network::provide_response(state, params),
        "network.failRequest" => network::fail_request(state, params),
        "network.setCacheBehavior" => network::set_cache_behavior(state, params),
        "network.setExtraHeaders" => network::set_extra_headers(state, params).await,
        "network.addDataCollector" => network::add_data_collector(state, params).await,
        "network.removeDataCollector" => network::remove_data_collector(state, params).await,
        "network.disownData" => network::disown_data(state, params).await,
        "network.getData" => network::get_data(state, params).await,

        // https://w3c.github.io/permissions/#webdriver-bidi
        "permissions.setPermission" => emulation::set_permission(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-storage
        "storage.getCookies" => storage::get_cookies(state, params).await,
        "storage.setCookie" => storage::set_cookie(state, params).await,
        "storage.deleteCookies" => storage::delete_cookies(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-input
        "input.performActions" => input::perform_actions(state, params).await,
        "input.releaseActions" => input::release_actions(state, params).await,
        "input.setFiles" => input::set_files(state, params).await,

        // https://w3c.github.io/webdriver-bidi/#module-emulation
        "emulation.setUserAgentOverride" => emulation::set_user_agent_override(state, params).await,
        "emulation.setScriptingEnabled" => emulation::set_scripting_enabled(state, params).await,
        "emulation.setTimezoneOverride" => emulation::set_timezone_override(state, params).await,
        "emulation.setLocaleOverride" => emulation::set_locale_override(state, params).await,
        "emulation.setGeolocationOverride" => {
            emulation::set_geolocation_override(state, params).await
        }
        "emulation.setForcedColorsModeThemeOverride" => {
            emulation::set_forced_colors_mode_theme_override(state, params).await
        }
        "emulation.setScreenOrientationOverride" => {
            emulation::set_screen_orientation_override(state, params).await
        }

        other => Err(BidiError::unknown_command(format!(
            "unknown command: {other}"
        ))),
    }
}

#[derive(Clone, Copy)]
enum NavStage {
    Started,
    Committed,
    DomContentLoaded,
    Loaded,
    SameDocument,
    Failed,
}

struct NavEvent<'a> {
    method: &'a str,
    tab_id: TabId,
    frame: FrameId,
    url: &'a str,
    timestamp: u64,
    stage: NavStage,
}

async fn emit_nav_event(state: &Arc<BidiState>, ev: NavEvent<'_>) {
    let context = format_context_id(ev.tab_id, ev.frame);
    let key = (ev.tab_id, ev.frame);
    let (navigation, url) = {
        let mut navs = state.navigations.lock().await;
        match ev.stage {
            NavStage::Started => (Some(navs.start(key, ev.url)), ev.url.to_owned()),
            NavStage::Committed => (navs.commit(key), ev.url.to_owned()),
            NavStage::DomContentLoaded => (navs.loading(key), ev.url.to_owned()),
            NavStage::Loaded => (navs.loaded(key), ev.url.to_owned()),
            NavStage::SameDocument => (Some(navs.same_document(key)), ev.url.to_owned()),
            NavStage::Failed => {
                let (id, url) = navs.fail(key);
                (id, url.unwrap_or_else(|| ev.url.to_owned()))
            }
        }
    };
    state
        .emit_with_user_context(
            ev.method,
            Some(ev.tab_id),
            json!({
                "context": context,
                "navigation": navigation,
                "timestamp": ev.timestamp,
                "url": url,
            }),
        )
        .await;
}

async fn forward_console_event(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: &browser::TabHandle,
    main_ctx: &str,
    level: browser::ConsoleLevel,
    args: &str,
    ts: u64,
) {
    let (bidi_level, method) = console_level_mapping(level);
    let parsed_args: Vec<Value> = serde_json::from_str::<Vec<Value>>(args)
        .unwrap_or_default()
        .iter()
        .map(cdp_remote_to_bidi_remote)
        .collect();
    let text = parsed_args
        .iter()
        .map(bidi_remote_text)
        .collect::<Vec<_>>()
        .join(" ");
    let uc = tab.user_context().clone();
    state
        .emit_or_buffer_log(
            tab_id,
            uc.clone(),
            json!({
                "type": "console",
                "level": bidi_level,
                "source": {
                    "realm": format!("realm-{main_ctx}"),
                    "context": main_ctx,
                    "userContext": uc.as_str(),
                },
                "text": text,
                "timestamp": ts,
                "method": method,
                "args": parsed_args,
            }),
        )
        .await;
}

async fn forward_channel_binding(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: &browser::TabHandle,
    main_ctx: &str,
    payload: &str,
) {
    if let Ok(val) = serde_json::from_str::<Value>(payload) {
        let channel = val
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let data = val
            .get("data")
            .cloned()
            .unwrap_or(json!({"type": "undefined"}));
        let realm = val.get("realm").and_then(Value::as_str).unwrap_or_default();
        let ctx = val
            .get("context")
            .and_then(Value::as_str)
            .unwrap_or(main_ctx);
        state
            .emit(
                "script.message",
                Some(tab_id),
                json!({
                    "channel": channel,
                    "data": data,
                    "source": {
                        "realm": realm,
                        "context": ctx,
                        "userContext": tab.user_context().as_str(),
                    }
                }),
            )
            .await;
    }
}

struct FrameLifecycle<'a> {
    method: &'a str,
    tab_id: TabId,
    frame: FrameId,
    parent: FrameId,
    url: &'a str,
    user_context: &'a str,
    is_destroyed: bool,
}

async fn emit_frame_lifecycle(state: &Arc<BidiState>, info: FrameLifecycle<'_>) {
    let main_ctx = format_context_id(info.tab_id, FrameId::MAIN);
    let parent_ctx = format_context_id(info.tab_id, info.parent);
    let children = if info.is_destroyed {
        json!([])
    } else {
        Value::Null
    };
    let payload = json!({
        "context": format_context_id(info.tab_id, info.frame),
        "url": info.url,
        "children": children,
        "parent": parent_ctx,
        "userContext": info.user_context,
        "originalOpener": null,
        "clientWindow": main_ctx,
    });
    state.emit(info.method, Some(info.tab_id), payload).await;
}

async fn forward_exception_event(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: &browser::TabHandle,
    event: TabEvent,
    ts: u64,
) {
    let TabEvent::ExceptionThrown {
        frame,
        text,
        filename,
        line,
        column,
    } = event
    else {
        return;
    };
    let ctx = format_context_id(tab_id, frame);
    let clean_text = text.strip_prefix("Uncaught ").unwrap_or(&text);
    let uc = tab.user_context().clone();
    state
        .emit_or_buffer_log(
            tab_id,
            uc.clone(),
            json!({
                "type": "javascript",
                "level": "error",
                "source": {
                    "realm": format!("realm-{ctx}"),
                    "context": ctx,
                    "userContext": uc.as_str(),
                },
                "text": clean_text,
                "timestamp": ts,
                "stackTrace": {
                    "callFrames": [{
                        "functionName": "",
                        "url": filename,
                        "lineNumber": line,
                        "columnNumber": column,
                    }]
                }
            }),
        )
        .await;
}

async fn forward_nav_tab_event(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: &browser::TabHandle,
    event: TabEvent,
    ts: u64,
) {
    let (method, frame, url, nav_stage) = match event {
        TabEvent::NavigationBegan { frame, url } => (
            "browsingContext.navigationStarted",
            frame,
            url,
            NavStage::Started,
        ),
        TabEvent::Navigated => (
            "browsingContext.navigationCommitted",
            FrameId::MAIN,
            tab.document_url().await.unwrap_or_default(),
            NavStage::Committed,
        ),
        TabEvent::SameDocumentNavigation { frame, url } => (
            "browsingContext.fragmentNavigated",
            frame,
            url,
            NavStage::SameDocument,
        ),
        TabEvent::DomContentLoaded => (
            "browsingContext.domContentLoaded",
            FrameId::MAIN,
            tab.document_url().await.unwrap_or_default(),
            NavStage::DomContentLoaded,
        ),
        TabEvent::Load => (
            "browsingContext.load",
            FrameId::MAIN,
            tab.document_url().await.unwrap_or_default(),
            NavStage::Loaded,
        ),
        TabEvent::NavigationFailed(_) => (
            "browsingContext.navigationFailed",
            FrameId::MAIN,
            tab.document_url().await.unwrap_or_default(),
            NavStage::Failed,
        ),
        TabEvent::FrameNavigated { frame, url, .. } => (
            "browsingContext.navigationCommitted",
            frame,
            url,
            NavStage::Committed,
        ),
        TabEvent::FrameDomContentLoaded { frame, url } => (
            "browsingContext.domContentLoaded",
            frame,
            url,
            NavStage::DomContentLoaded,
        ),
        TabEvent::FrameLoad { frame, url } => {
            ("browsingContext.load", frame, url, NavStage::Loaded)
        }
        TabEvent::FrameAttached { .. }
        | TabEvent::FrameDetached { .. }
        | TabEvent::Console { .. }
        | TabEvent::ExceptionThrown { .. }
        | TabEvent::Binding { .. }
        | TabEvent::NavigationRequested { .. }
        | TabEvent::NavigationResponded { .. }
        | TabEvent::NavigationStarted { .. }
        | TabEvent::HistoryUpdated { .. }
        | TabEvent::HistoryTraversal { .. }
        | TabEvent::LoadStopped
        | TabEvent::Timer(_)
        | TabEvent::Fetch { .. }
        | TabEvent::FetchFailed
        | TabEvent::ScriptFailed
        | TabEvent::WindowOpened(_)
        | TabEvent::DocumentOpened
        | TabEvent::Crashed => return,
    };
    emit_nav_event(
        state,
        NavEvent {
            method,
            tab_id,
            frame,
            url: &url,
            timestamp: ts,
            stage: nav_stage,
        },
    )
    .await;
}

async fn forward_tab_event(
    state: &Arc<BidiState>,
    tab_id: TabId,
    tab: &browser::TabHandle,
    event: TabEvent,
) {
    let ts = now_millis();
    let main_ctx = format_context_id(tab_id, FrameId::MAIN);
    match event {
        event @ (TabEvent::NavigationBegan { .. }
        | TabEvent::Navigated
        | TabEvent::SameDocumentNavigation { .. }
        | TabEvent::DomContentLoaded
        | TabEvent::Load
        | TabEvent::NavigationFailed(_)
        | TabEvent::FrameNavigated { .. }
        | TabEvent::FrameDomContentLoaded { .. }
        | TabEvent::FrameLoad { .. }) => {
            forward_nav_tab_event(state, tab_id, tab, event, ts).await;
        }
        TabEvent::FrameAttached { frame, parent, url } => {
            emit_frame_lifecycle(
                state,
                FrameLifecycle {
                    method: "browsingContext.contextCreated",
                    tab_id,
                    frame,
                    parent,
                    url: &url,
                    user_context: tab.user_context().as_str(),
                    is_destroyed: false,
                },
            )
            .await;
        }
        TabEvent::FrameDetached { frame, parent, url } => {
            state.sandboxes.lock().await.remove(&(tab_id, frame));
            emit_frame_lifecycle(
                state,
                FrameLifecycle {
                    method: "browsingContext.contextDestroyed",
                    tab_id,
                    frame,
                    parent,
                    url: &url,
                    user_context: tab.user_context().as_str(),
                    is_destroyed: true,
                },
            )
            .await;
        }
        TabEvent::Console { level, args } => {
            forward_console_event(state, tab_id, tab, &main_ctx, level, &args, ts).await;
        }
        event @ TabEvent::ExceptionThrown { .. } => {
            forward_exception_event(state, tab_id, tab, event, ts).await;
        }
        TabEvent::Binding { name, payload } if name == BIDI_CHANNEL_BINDING => {
            forward_channel_binding(state, tab_id, tab, &main_ctx, &payload).await;
        }
        TabEvent::NavigationRequested { .. }
        | TabEvent::NavigationResponded { .. }
        | TabEvent::NavigationStarted { .. }
        | TabEvent::HistoryUpdated { .. }
        | TabEvent::HistoryTraversal { .. }
        | TabEvent::LoadStopped
        | TabEvent::Timer(_)
        | TabEvent::Fetch { .. }
        | TabEvent::FetchFailed
        | TabEvent::ScriptFailed
        | TabEvent::WindowOpened(_)
        | TabEvent::DocumentOpened
        | TabEvent::Crashed
        | TabEvent::Binding { .. } => {}
    }
}

fn bidi_request_data(
    request_id: NetworkRequestId,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    is_navigation: bool,
    timestamp_ms: u64,
) -> Value {
    json!({
        "request": request_id.to_string(),
        "url": url,
        "method": method,
        "headers": headers_to_bidi(headers),
        "cookies": [],
        "headersSize": headers_byte_size(headers),
        "bodySize": 0,
        "destination": if is_navigation { "document" } else { "" },
        "initiatorType": null,
        "timings": empty_timings(timestamp_ms),
    })
}

fn attach_intercepts(params: &mut Value, intercepts: &[browser::InterceptId]) {
    if !intercepts.is_empty()
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert(
            "intercepts".into(),
            json!(
                intercepts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ),
        );
    }
}

// https://w3c.github.io/webdriver-bidi/#type-network-BaseParameters
async fn nav_value(
    state: &BidiState,
    is_navigation: bool,
    tab: Option<TabId>,
    frame: FrameId,
) -> Value {
    let Some(tab) = tab.filter(|_| is_navigation) else {
        return Value::Null;
    };
    state
        .navigations
        .lock()
        .await
        .for_request((tab, frame))
        .map_or(Value::Null, Value::String)
}

fn bidi_response_data(
    url: &str,
    status: u16,
    status_text: &str,
    from_cache: bool,
    headers: &[(String, String)],
    mime_type: &str,
    body_len: usize,
) -> Value {
    json!({
        "url": url,
        "protocol": "http/1.1",
        "status": status,
        "statusText": status_text,
        "fromCache": from_cache,
        "headers": headers_to_bidi(headers),
        "mimeType": mime_type,
        "bytesReceived": body_len,
        "headersSize": headers_byte_size(headers),
        "bodySize": body_len,
        "content": { "size": body_len },
    })
}

async fn forward_before_request_sent(state: &Arc<BidiState>, event: NetworkEvent) {
    let NetworkEvent::BeforeRequestSent {
        request_id,
        tab,
        frame,
        is_navigation,
        url,
        method,
        headers,
        timestamp_ms,
        is_blocked,
        intercepts,
        ..
    } = event
    else {
        return;
    };
    let mut params = json!({
        "context": tab.map(|t| format_context_id(t, frame)),
        "isBlocked": is_blocked,
        "navigation": nav_value(state, is_navigation, tab, frame).await,
        "redirectCount": 0,
        "request": bidi_request_data(request_id, &url, &method, &headers, is_navigation, timestamp_ms),
        "timestamp": timestamp_ms,
        "initiator": { "type": "other" },
    });
    attach_intercepts(&mut params, &intercepts);
    state
        .emit_with_user_context("network.beforeRequestSent", tab, params)
        .await;
}

async fn forward_network_event(state: &Arc<BidiState>, event: NetworkEvent) {
    match event {
        event @ NetworkEvent::BeforeRequestSent { .. } => {
            forward_before_request_sent(state, event).await;
        }
        NetworkEvent::ResponseStarted {
            request_id,
            tab,
            frame,
            is_navigation,
            url,
            method,
            request_headers,
            status,
            status_text,
            headers,
            mime_type,
            from_cache,
            timestamp_ms,
            is_blocked,
            intercepts,
            ..
        } => {
            let mut params = json!({
                "context": tab.map(|t| format_context_id(t, frame)),
                "isBlocked": is_blocked,
                "navigation": nav_value(state, is_navigation, tab, frame).await,
                "redirectCount": 0,
                "request": bidi_request_data(request_id, &url, &method, &request_headers, is_navigation, timestamp_ms),
                "response": bidi_response_data(&url, status, &status_text, from_cache, &headers, &mime_type, 0),
                "timestamp": timestamp_ms,
            });
            attach_intercepts(&mut params, &intercepts);
            state
                .emit_with_user_context("network.responseStarted", tab, params)
                .await;
        }
        NetworkEvent::ResponseCompleted {
            request_id,
            tab,
            frame,
            is_navigation,
            url,
            method,
            request_headers,
            status,
            status_text,
            headers,
            mime_type,
            from_cache,
            encoded_data_length,
            timestamp_ms,
            ..
        } => {
            let params = json!({
                "context": tab.map(|t| format_context_id(t, frame)),
                "isBlocked": false,
                "navigation": nav_value(state, is_navigation, tab, frame).await,
                "redirectCount": 0,
                "request": bidi_request_data(request_id, &url, &method, &request_headers, is_navigation, timestamp_ms),
                "response": bidi_response_data(&url, status, &status_text, from_cache, &headers, &mime_type, encoded_data_length),
                "timestamp": timestamp_ms,
            });
            state
                .emit_with_user_context("network.responseCompleted", tab, params)
                .await;
        }
        NetworkEvent::FetchError {
            request_id,
            tab,
            frame,
            is_navigation,
            url,
            method,
            request_headers,
            error_text,
            timestamp_ms,
            ..
        } => {
            let params = json!({
                "context": tab.map(|t| format_context_id(t, frame)),
                "isBlocked": false,
                "navigation": nav_value(state, is_navigation, tab, frame).await,
                "redirectCount": 0,
                "request": bidi_request_data(request_id, &url, &method, &request_headers, is_navigation, timestamp_ms),
                "timestamp": timestamp_ms,
                "errorText": error_text,
            });
            state
                .emit_with_user_context("network.fetchError", tab, params)
                .await;
        }
    }
}

async fn forward_prompt_event(state: &Arc<BidiState>, event: PromptEvent) {
    match event {
        PromptEvent::Opened { info, handler } => {
            let mut params = json!({
                "context": format_context_id(info.tab, info.frame),
                "handler": handler.as_bidi_str(),
                "message": info.message,
                "type": info.kind.as_str(),
            });
            if let Some(default_val) = info.default_value
                && let Some(obj) = params.as_object_mut()
            {
                obj.insert("defaultValue".into(), json!(default_val));
            }
            state
                .emit_with_user_context("browsingContext.userPromptOpened", Some(info.tab), params)
                .await;
        }
        PromptEvent::Closed {
            tab,
            frame,
            kind,
            accepted,
            user_text,
        } => {
            let mut params = json!({
                "context": format_context_id(tab, frame),
                "accepted": accepted,
                "type": kind.as_str(),
            });
            if let Some(text) = user_text
                && let Some(obj) = params.as_object_mut()
            {
                obj.insert("userText".into(), json!(text));
            }
            state
                .emit_with_user_context("browsingContext.userPromptClosed", Some(tab), params)
                .await;
        }
    }
}

fn headers_to_bidi(headers: &[(String, String)]) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| {
            json!({
                "name": name,
                "value": {
                    "type": "string",
                    "value": value,
                }
            })
        })
        .collect()
}

fn headers_byte_size(headers: &[(String, String)]) -> usize {
    headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum()
}

fn empty_timings(timestamp_ms: u64) -> Value {
    json!({
        "timeOrigin": timestamp_ms,
        "requestTime": 0,
        "redirectStart": 0,
        "redirectEnd": 0,
        "fetchStart": 0,
        "dnsStart": 0,
        "dnsEnd": 0,
        "connectStart": 0,
        "connectEnd": 0,
        "tlsStart": 0,
        "requestStart": 0,
        "responseStart": 0,
        "responseEnd": 0,
    })
}

fn console_level_mapping(level: browser::ConsoleLevel) -> (&'static str, &'static str) {
    match level {
        browser::ConsoleLevel::Log => ("info", "log"),
        browser::ConsoleLevel::Debug => ("debug", "debug"),
        browser::ConsoleLevel::Info => ("info", "info"),
        browser::ConsoleLevel::Warning => ("warn", "warn"),
        browser::ConsoleLevel::Error => ("error", "error"),
        browser::ConsoleLevel::Assert => ("error", "assert"),
        browser::ConsoleLevel::Trace => ("debug", "trace"),
        browser::ConsoleLevel::Dir => ("info", "dir"),
        browser::ConsoleLevel::Table => ("info", "table"),
        browser::ConsoleLevel::StartGroup => ("info", "group"),
        browser::ConsoleLevel::StartGroupCollapsed => ("info", "groupCollapsed"),
        browser::ConsoleLevel::EndGroup => ("info", "groupEnd"),
    }
}

fn cdp_remote_to_bidi_remote(val: &Value) -> Value {
    let typ = val
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("undefined");
    match typ {
        "boolean" => {
            json!({"type": "boolean", "value": val.get("value").cloned().unwrap_or(json!(false))})
        }
        "number" => {
            if let Some(unser) = val.get("unserializableValue").and_then(Value::as_str) {
                json!({"type": "number", "value": unser})
            } else {
                json!({"type": "number", "value": val.get("value").cloned().unwrap_or(json!(0))})
            }
        }
        "string" => {
            json!({"type": "string", "value": val.get("value").cloned().unwrap_or(json!("")) })
        }
        "bigint" => {
            let s = val
                .get("unserializableValue")
                .and_then(Value::as_str)
                .unwrap_or("0")
                .trim_end_matches('n');
            json!({"type": "bigint", "value": s})
        }
        "symbol" => json!({"type": "symbol"}),
        "function" => json!({"type": "function"}),
        "object" => {
            if val.get("subtype").and_then(Value::as_str) == Some("null") {
                json!({"type": "null"})
            } else if val.get("subtype").and_then(Value::as_str) == Some("array") {
                json!({"type": "array"})
            } else {
                json!({"type": "object"})
            }
        }
        _ => json!({"type": "undefined"}),
    }
}

fn bidi_remote_text(val: &Value) -> String {
    match val.get("type").and_then(Value::as_str) {
        Some("string") => val
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("number" | "boolean" | "bigint") => val.get("value").map_or_default(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }),
        Some("null") => "null".to_owned(),
        Some("undefined") => "undefined".to_owned(),
        _ => val.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use browser::{FrameId, TabId};

    use super::Navigations;

    fn key(tab: u64) -> (TabId, FrameId) {
        (TabId::new(tab), FrameId::MAIN)
    }

    fn request(navs: &mut Navigations, tab: u64) -> String {
        navs.request(TabId::new(tab), FrameId::MAIN)
    }

    #[test]
    fn start_reuses_the_request_id_for_the_same_frame() {
        let mut navs = Navigations::default();
        let requested = request(&mut navs, 1);
        assert_eq!(navs.start(key(1), "https://example.test/a"), requested);
    }

    #[test]
    fn start_ignores_a_request_recorded_for_another_tab() {
        let mut navs = Navigations::default();
        let requested = request(&mut navs, 1);
        let started = navs.start(key(2), "https://example.test/b");
        assert_ne!(started, requested);
        assert_eq!(navs.same_document(key(1)), requested);
    }

    #[test]
    fn start_ignores_a_request_recorded_for_another_frame() {
        let mut navs = Navigations::default();
        let other = (TabId::new(1), FrameId::new(1));
        let requested = navs.request(other.0, other.1);
        let started = navs.start(key(1), "https://example.test/b");
        assert_ne!(started, requested);
        assert_eq!(navs.same_document(other), requested);
    }

    #[test]
    fn commit_moves_the_started_navigation_into_the_loading_document() {
        let mut navs = Navigations::default();
        let id = navs.start(key(1), "https://example.test/a");
        assert_eq!(navs.commit(key(1)), Some(id.clone()));
        assert_eq!(navs.loading(key(1)), Some(id.clone()));
        assert_eq!(navs.loaded(key(1)), Some(id));
        assert_eq!(navs.loading(key(1)), None);
    }

    #[test]
    fn commit_without_a_started_navigation_clears_a_stale_loading_id() {
        let mut navs = Navigations::default();
        let id = navs.start(key(1), "https://example.test/a");
        assert_eq!(navs.commit(key(1)), Some(id));
        assert_eq!(navs.commit(key(1)), None);
        assert_eq!(navs.loading(key(1)), None);
    }

    #[test]
    fn same_document_claims_the_requested_id_once() {
        let mut navs = Navigations::default();
        let requested = request(&mut navs, 1);
        assert_eq!(navs.same_document(key(1)), requested);
        assert_ne!(navs.same_document(key(1)), requested);
    }

    #[test]
    fn fail_reports_the_started_url_before_the_requested_id() {
        let mut navs = Navigations::default();
        let id = navs.start(key(1), "https://example.test/a");
        assert_eq!(
            navs.fail(key(1)),
            (Some(id), Some("https://example.test/a".to_owned()))
        );
        let requested = request(&mut navs, 1);
        assert_eq!(navs.fail(key(1)), (Some(requested), None));
        assert_eq!(navs.fail(key(1)), (None, None));
    }

    #[test]
    fn request_does_not_replace_the_loading_document_id() {
        let mut navs = Navigations::default();
        let loading = navs.start(key(1), "https://example.test/a");
        assert_eq!(navs.commit(key(1)), Some(loading.clone()));
        let requested = request(&mut navs, 1);
        assert_eq!(navs.loading(key(1)), Some(loading.clone()));
        assert_eq!(navs.for_request(key(1)), Some(requested));
        let next = navs.start(key(1), "https://example.test/b");
        assert_eq!(navs.commit(key(1)), Some(next.clone()));
        assert_eq!(navs.loading(key(1)), Some(next));
        assert_ne!(navs.loading(key(1)), Some(loading));
    }

    #[test]
    fn for_request_prefers_started_then_requested_then_loading() {
        let mut navs = Navigations::default();
        let loading = navs.start(key(1), "https://example.test/a");
        assert_eq!(navs.for_request(key(1)), Some(loading.clone()));
        assert_eq!(navs.commit(key(1)), Some(loading.clone()));
        assert_eq!(navs.for_request(key(1)), Some(loading));
        let requested = request(&mut navs, 1);
        assert_eq!(navs.for_request(key(1)), Some(requested));
        let started = navs.start(key(1), "https://example.test/b");
        assert_eq!(navs.for_request(key(1)), Some(started));
    }
}
