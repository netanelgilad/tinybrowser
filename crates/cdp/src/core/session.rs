use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{Future, poll_fn};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use browser::{
    ActivePromptInfo, AutomationSession, BrowserHandle, BrowserLifecycleEvent, ConsoleLevel,
    ExecuteScriptOptions, FrameId, GotoOutcome, InterceptDecision, InterceptId, InterceptPhase,
    InterceptScope, NetworkEvent, NetworkRequestId, PromptBehavior, PromptBehaviorMap, PromptEvent,
    RemoteValue, RunUntilJsTrueOptions, TabEvent, TabHandle, TabId, UrlPattern, UserContextId,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::core::dispatch;
use crate::core::dispatch::{
    BrowserHandler, DispatchError, Handler, PageHandler, RUNTIME_CLEAR_HANDLES, RUNTIME_HANDLE,
    RUNTIME_READ, RUNTIME_SCHEDULE, Target, accept, add_binding, arguments_expression,
    attach_session, capture_screenshot, cdp_cookie_json, cdp_frame_id, css_stylesheets,
    delete_cdp_cookies, exception_reply, exception_text_reply, json_string,
    missing_handles_expression, open_url, open_url_with_referrer, requested_frame, route,
    run_script, runtime_release_object, runtime_release_object_group, set_cdp_cookies, target_id,
    target_info, url_security_origin, wait_for_navigation,
};
use crate::core::files::{BoxFuture, FileReader};
use crate::core::params;

const DEFAULT_BROWSER_CONTEXT_ID: &str = "tinybrowser-default";
// https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-evaluate
const AWAIT_PROMISE_TIMEOUT: Duration = Duration::from_secs(30);

fn cdp_context_id(uc: &UserContextId) -> String {
    if uc.is_default() {
        DEFAULT_BROWSER_CONTEXT_ID.to_owned()
    } else {
        uc.as_str().to_owned()
    }
}

fn user_context_from_cdp(id: &str) -> Option<UserContextId> {
    if id == DEFAULT_BROWSER_CONTEXT_ID {
        Some(UserContextId::default_context())
    } else {
        UserContextId::parse(id)
    }
}

pub struct Session {
    browser: BrowserHandle,
    automation: AutomationSession,
    sessions: HashMap<String, Target>,
    next_session_id: u64,
    tab: Option<TabHandle>,
    files: Arc<dyn FileReader>,
    subscriptions: Vec<TabSubscription>,
    lifecycle: broadcast::Receiver<BrowserLifecycleEvent>,
    jobs: VecDeque<EventJob>,
    pending: Option<Box<PendingEvent>>,
    deferred: Vec<BoxFuture<'static, Value>>,
    outbound: Vec<String>,
    phase: Phase,
    clock_origin: Instant,
    auto_attach: bool,
    auto_attach_reply_to: Option<String>,
    auto_attached_tabs: HashSet<TabId>,
    discover_targets: bool,
    discover_targets_reply_to: Option<String>,
    network_enabled: HashSet<TabId>,
    prompt_tabs: HashSet<TabId>,
    fetch_intercepts: HashMap<TabId, Vec<InterceptId>>,
    network_rx: Option<tokio::sync::broadcast::Receiver<NetworkEvent>>,
    prompt_rx: Option<tokio::sync::broadcast::Receiver<PromptEvent>>,
    compiled_scripts: HashMap<String, (TabId, String)>,
    compiled_script_order: VecDeque<String>,
    next_script: u64,
    next_exception_id: u64,
    events: Vec<Value>,
    loader_ids: HashMap<TabId, String>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-lifecycleEvent
    current_loaders: HashMap<TabId, String>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-consoleAPICalled
    default_contexts: HashMap<TabId, u64>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-executionContextCreated
    frame_contexts: HashMap<(TabId, FrameId), u64>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-setLifecycleEventsEnabled
    lifecycle_events: bool,
    isolated_worlds: HashMap<(TabId, FrameId), Vec<String>>,
    isolated_contexts: HashMap<u64, (TabId, FrameId, String)>,
    omit_background: HashMap<TabId, bool>,
    response_bodies: HashMap<String, (TabId, Vec<u8>)>,
    response_body_order: VecDeque<String>,
    next_loader: u64,
    next_context: u64,
    next_evaluation: u64,
}

struct TabSubscription {
    tab: TabHandle,
    session: Option<String>,
    events: mpsc::Receiver<TabEvent>,
}

enum EventJob {
    Tab {
        tab: TabHandle,
        session: Option<String>,
        event: TabEvent,
        timestamp: f64,
    },
    Lifecycle(BrowserLifecycleEvent),
    Prompt(PromptEvent),
}

enum CreatedInfos {
    Discovered(Value),
    Attached(Value),
    Both { discovered: Value, attached: Value },
}

enum PendingEvent {
    Navigated {
        tab: TabHandle,
        session: Option<String>,
        timestamp: f64,
        url: BoxFuture<'static, String>,
    },
    SameDocument {
        tab: TabHandle,
        session: Option<String>,
        url: BoxFuture<'static, String>,
    },
    DocumentOpened {
        tab: TabHandle,
        session: Option<String>,
        timestamp: f64,
        url: BoxFuture<'static, String>,
    },
    LifecycleCreated {
        tab: TabId,
        infos: BoxFuture<'static, CreatedInfos>,
    },
    PromptOpened {
        info: ActivePromptInfo,
        url: BoxFuture<'static, String>,
    },
}

enum ResolvedWork {
    Navigated {
        tab: TabHandle,
        session: Option<String>,
        timestamp: f64,
        url: String,
    },
    SameDocument {
        tab: TabHandle,
        session: Option<String>,
        url: String,
    },
    DocumentOpened {
        tab: TabHandle,
        session: Option<String>,
        timestamp: f64,
        url: String,
    },
    LifecycleCreated {
        tab: TabId,
        infos: CreatedInfos,
    },
    PromptOpened {
        info: ActivePromptInfo,
        url: String,
    },
}

enum WorkState {
    Pending(Box<PendingEvent>),
    Ready(ResolvedWork),
}

impl PendingEvent {
    fn poll(mut self: Box<Self>, cx: &mut Context<'_>) -> WorkState {
        match *self {
            PendingEvent::Navigated {
                tab,
                session,
                timestamp,
                mut url,
            } => match url.as_mut().poll(cx) {
                Poll::Ready(url) => WorkState::Ready(ResolvedWork::Navigated {
                    tab,
                    session,
                    timestamp,
                    url,
                }),
                Poll::Pending => {
                    *self = PendingEvent::Navigated {
                        tab,
                        session,
                        timestamp,
                        url,
                    };
                    WorkState::Pending(self)
                }
            },
            PendingEvent::SameDocument {
                tab,
                session,
                mut url,
            } => match url.as_mut().poll(cx) {
                Poll::Ready(url) => {
                    WorkState::Ready(ResolvedWork::SameDocument { tab, session, url })
                }
                Poll::Pending => {
                    *self = PendingEvent::SameDocument { tab, session, url };
                    WorkState::Pending(self)
                }
            },
            PendingEvent::DocumentOpened {
                tab,
                session,
                timestamp,
                mut url,
            } => match url.as_mut().poll(cx) {
                Poll::Ready(url) => WorkState::Ready(ResolvedWork::DocumentOpened {
                    tab,
                    session,
                    timestamp,
                    url,
                }),
                Poll::Pending => {
                    *self = PendingEvent::DocumentOpened {
                        tab,
                        session,
                        timestamp,
                        url,
                    };
                    WorkState::Pending(self)
                }
            },
            PendingEvent::LifecycleCreated { tab, mut infos } => match infos.as_mut().poll(cx) {
                Poll::Ready(infos) => {
                    WorkState::Ready(ResolvedWork::LifecycleCreated { tab, infos })
                }
                Poll::Pending => {
                    *self = PendingEvent::LifecycleCreated { tab, infos };
                    WorkState::Pending(self)
                }
            },
            PendingEvent::PromptOpened { info, mut url } => match url.as_mut().poll(cx) {
                Poll::Ready(url) => WorkState::Ready(ResolvedWork::PromptOpened { info, url }),
                Poll::Pending => {
                    *self = PendingEvent::PromptOpened { info, url };
                    WorkState::Pending(self)
                }
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    CloseBrowser,
}

enum Phase {
    Running,
    Finished,
}

struct Outcome {
    reply: Value,
    close: bool,
    deferred: bool,
}

enum DispatchResult {
    Immediate(Value),
    Deferred,
}

enum RuntimeEntry {
    Evaluate,
    CallFunctionOn,
}

impl RuntimeEntry {
    fn decode(
        self,
        params: params::RawParams<'_>,
    ) -> Result<(RuntimeSource, params::RuntimeOptions), DispatchError> {
        match self {
            Self::Evaluate => {
                let request: params::RuntimeEvaluate = params.parse()?;
                Ok((
                    RuntimeSource::Evaluate {
                        expression: request.expression,
                    },
                    request.options,
                ))
            }
            Self::CallFunctionOn => {
                let request: params::RuntimeCallFunctionOn = params.parse()?;
                Ok((
                    RuntimeSource::CallFunctionOn {
                        declaration: request.function_declaration,
                        object_id: request.object_id,
                        arguments: request.arguments.unwrap_or_default(),
                    },
                    request.options,
                ))
            }
        }
    }
}

enum RuntimeSource {
    Evaluate {
        expression: String,
    },
    CallFunctionOn {
        declaration: String,
        object_id: Option<String>,
        arguments: Vec<params::CallArgument>,
    },
}

// https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-callFunctionOn
const MISSING_HANDLE: &str = "Could not find object with given id";

struct RuntimeTarget<'a> {
    tab: &'a TabHandle,
    frame: FrameId,
    isolated_world: Option<&'a str>,
    allow_unsafe_eval: bool,
}

impl RuntimeTarget<'_> {
    async fn execute(&self, script: &str) -> Result<RemoteValue, Value> {
        self.tab
            .execute_script(ExecuteScriptOptions {
                frame: self.frame,
                source: self.script_source(script),
                timeout: None,
            })
            .await
            .map_err(|error| exception_reply(&error))
    }

    fn script_source<'a>(&'a self, script: &'a str) -> browser::ScriptSource<&'a str> {
        match self.isolated_world {
            Some(world) => browser::ScriptSource::Isolated {
                world,
                source: script,
            },
            None if !self.allow_unsafe_eval => browser::ScriptSource::BrowserStrict(script),
            None => browser::ScriptSource::Browser(script),
        }
    }
}

struct RuntimeScript {
    source: String,
    missing: String,
}

enum RuntimeSchedule {
    Evaluation,
    MissingHandle,
}

impl Session {
    pub fn new(browser: BrowserHandle, tab: Option<TabHandle>, files: Arc<dyn FileReader>) -> Self {
        let lifecycle = browser.subscribe();
        let automation = browser.open_automation_session();
        Self {
            browser,
            automation,
            sessions: HashMap::new(),
            next_session_id: 1,
            tab,
            files,
            subscriptions: Vec::new(),
            lifecycle,
            jobs: VecDeque::new(),
            pending: None,
            deferred: Vec::new(),
            outbound: Vec::new(),
            phase: Phase::Running,
            clock_origin: Instant::now(),
            auto_attach: false,
            auto_attach_reply_to: None,
            auto_attached_tabs: HashSet::new(),
            discover_targets: false,
            discover_targets_reply_to: None,
            network_enabled: HashSet::new(),
            prompt_tabs: HashSet::new(),
            fetch_intercepts: HashMap::new(),
            network_rx: None,
            prompt_rx: None,
            compiled_scripts: HashMap::new(),
            compiled_script_order: VecDeque::new(),
            next_script: 1,
            next_exception_id: 1,
            events: Vec::new(),
            loader_ids: HashMap::new(),
            current_loaders: HashMap::new(),
            default_contexts: HashMap::new(),
            frame_contexts: HashMap::new(),
            lifecycle_events: false,
            isolated_worlds: HashMap::new(),
            isolated_contexts: HashMap::new(),
            omit_background: HashMap::new(),
            response_bodies: HashMap::new(),
            response_body_order: VecDeque::new(),
            next_loader: 1,
            next_context: 1000,
            next_evaluation: 1,
        }
    }

    pub async fn handle(&mut self, text: &str) -> Flow {
        self.finish_pending().await;
        let outcome = self.dispatch_text(text).await;
        if !outcome.deferred {
            self.events.push(outcome.reply);
        }
        self.flush_events();
        if outcome.close {
            Flow::CloseBrowser
        } else {
            Flow::Continue
        }
    }

    pub fn take_outbound(&mut self) -> Vec<String> {
        std::mem::take(&mut self.outbound)
    }

    fn defer<F>(&mut self, future: F)
    where
        F: Future<Output = Value> + Send + 'static,
    {
        self.deferred.push(Box::pin(future));
    }

    #[must_use]
    pub fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Finished)
    }

    pub async fn wait(&mut self) {
        loop {
            self.flush_events();
            if matches!(self.phase, Phase::Finished) || !self.outbound.is_empty() {
                return;
            }
            if self.pending.is_none()
                && let Some(job) = self.jobs.pop_front()
            {
                self.start_job(job);
                continue;
            }
            let wake = tokio::select! {
                biased;
                result = self.lifecycle.recv() => Wake::Lifecycle(result),
                result = recv_optional(&mut self.network_rx) => Wake::Network(result),
                result = recv_optional(&mut self.prompt_rx) => Wake::Prompt(result),
                (tab, session, event) = next_subscription(&mut self.subscriptions) => {
                    Wake::Subscription(tab, session, event)
                }
                work = next_work(&mut self.pending) => Wake::Work(work),
                (index, reply) = next_deferred(&mut self.deferred) => Wake::Deferred(index, reply),
            };
            match wake {
                Wake::Lifecycle(Ok(event)) => self.jobs.push_back(EventJob::Lifecycle(event)),
                Wake::Lifecycle(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    logging::warn!(
                        target: "cdp",
                        "lifecycle broadcast lagged by {skipped} events; resyncing targets"
                    );
                    self.resync_lifecycle_tabs();
                }
                Wake::Lifecycle(Err(broadcast::error::RecvError::Closed)) => {
                    self.phase = Phase::Finished;
                }
                Wake::Network(Ok(event)) => {
                    let messages = self.handle_network_event(event);
                    self.events.extend(messages);
                }
                Wake::Network(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    logging::warn!(target: "cdp", "network broadcast lagged by {skipped} events");
                }
                Wake::Network(Err(broadcast::error::RecvError::Closed)) => self.network_rx = None,
                Wake::Prompt(Ok(event)) => self.jobs.push_back(EventJob::Prompt(event)),
                Wake::Prompt(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    logging::warn!(target: "cdp", "prompt broadcast lagged by {skipped} events");
                }
                Wake::Prompt(Err(broadcast::error::RecvError::Closed)) => self.prompt_rx = None,
                Wake::Subscription(tab, session, event) => {
                    let timestamp = self.clock_origin.elapsed().as_secs_f64();
                    self.jobs.push_back(EventJob::Tab {
                        tab,
                        session,
                        event,
                        timestamp,
                    });
                }
                Wake::Work(work) => self.apply_work(work),
                Wake::Deferred(index, reply) => {
                    drop(self.deferred.remove(index));
                    self.events.push(reply);
                }
            }
        }
    }

    async fn finish_pending(&mut self) {
        loop {
            if self.pending.is_some() {
                let work = next_work(&mut self.pending).await;
                self.apply_work(work);
                continue;
            }
            let Some(job) = self.jobs.pop_front() else {
                break;
            };
            self.start_job(job);
        }
    }

    fn flush_events(&mut self) {
        for message in std::mem::take(&mut self.events) {
            self.outbound.push(message.to_string());
        }
    }

    fn start_job(&mut self, job: EventJob) {
        match job {
            EventJob::Tab {
                tab,
                session,
                event,
                timestamp,
            } => self.start_tab_job(tab, session, event, timestamp),
            EventJob::Lifecycle(event) => self.start_lifecycle_job(event),
            EventJob::Prompt(event) => self.start_prompt_job(event),
        }
    }

    fn start_tab_job(
        &mut self,
        tab: TabHandle,
        session: Option<String>,
        event: TabEvent,
        timestamp: f64,
    ) {
        let work = match event {
            TabEvent::Navigated => {
                let page = tab.clone();
                Some(PendingEvent::Navigated {
                    tab,
                    session,
                    timestamp,
                    url: Box::pin(async move {
                        let url = page.document_url().await.unwrap_or_default();
                        let _ = page.execute_browser_script(RUNTIME_CLEAR_HANDLES).await;
                        url
                    }),
                })
            }
            TabEvent::SameDocumentNavigation { frame, .. } if frame == FrameId::MAIN => {
                let page = tab.clone();
                Some(PendingEvent::SameDocument {
                    tab,
                    session,
                    url: Box::pin(async move { page.document_url().await.unwrap_or_default() }),
                })
            }
            TabEvent::DocumentOpened => {
                let page = tab.clone();
                Some(PendingEvent::DocumentOpened {
                    tab,
                    session,
                    timestamp,
                    url: Box::pin(async move { page.document_url().await.unwrap_or_default() }),
                })
            }
            event => {
                let messages = self.event_messages(&tab, session.as_deref(), event, timestamp);
                self.events.extend(messages);
                None
            }
        };
        self.pending = work.map(Box::new);
    }

    fn start_lifecycle_job(&mut self, event: BrowserLifecycleEvent) {
        match event {
            BrowserLifecycleEvent::TabCreated {
                tab, user_context, ..
            } => {
                let discover = self.discover_targets;
                let attach = self.auto_attach && !self.auto_attached_tabs.contains(&tab);
                if !discover && !attach {
                    return;
                }
                let browser = self.browser.clone();
                let context_id = cdp_context_id(&user_context);
                let infos = match (discover, attach) {
                    (true, true) => Box::pin(async move {
                        let discovered = target_info(&browser, tab, &context_id).await;
                        let mut attached = target_info(&browser, tab, &context_id).await;
                        if let Some(object) = attached.as_object_mut() {
                            object.insert("attached".into(), json!(true));
                        }
                        CreatedInfos::Both {
                            discovered,
                            attached,
                        }
                    }) as BoxFuture<'static, CreatedInfos>,
                    (true, false) => Box::pin(async move {
                        CreatedInfos::Discovered(target_info(&browser, tab, &context_id).await)
                    }),
                    (false, true) => Box::pin(async move {
                        let mut attached = target_info(&browser, tab, &context_id).await;
                        if let Some(object) = attached.as_object_mut() {
                            object.insert("attached".into(), json!(true));
                        }
                        CreatedInfos::Attached(attached)
                    }),
                    (false, false) => return,
                };
                self.pending = Some(Box::new(PendingEvent::LifecycleCreated { tab, infos }));
            }
            BrowserLifecycleEvent::TabClosed { tab, .. } => {
                let messages = self.lifecycle_closed_messages(tab);
                self.events.extend(messages);
            }
        }
    }

    fn start_prompt_job(&mut self, event: PromptEvent) {
        match event {
            PromptEvent::Opened { info, .. } => {
                let browser = self.browser.clone();
                let tab = info.tab;
                self.pending = Some(Box::new(PendingEvent::PromptOpened {
                    info,
                    url: Box::pin(async move {
                        match browser.tab(tab) {
                            Ok(tab) => tab.document_url().await.unwrap_or_default(),
                            Err(_) => String::new(),
                        }
                    }),
                }));
            }
            PromptEvent::Closed {
                tab,
                accepted,
                user_text,
                ..
            } => {
                let messages = self.prompt_closed_messages(tab, accepted, user_text.as_deref());
                self.events.extend(messages);
            }
        }
    }

    fn apply_work(&mut self, work: ResolvedWork) {
        let messages = match work {
            ResolvedWork::Navigated {
                tab,
                session,
                timestamp,
                url,
            } => {
                let mut messages = Vec::new();
                self.push_navigated(&mut messages, &tab, &url, session.as_deref());
                self.push_lifecycle_event(
                    &mut messages,
                    tab.id(),
                    "init",
                    timestamp,
                    session.as_deref(),
                );
                messages
            }
            ResolvedWork::SameDocument { tab, session, url } => {
                let mut messages = Vec::new();
                push_event(
                    &mut messages,
                    "Page.navigatedWithinDocument",
                    &json!({"frameId": tab.id().to_string(), "url": url}),
                    session.as_deref(),
                );
                messages
            }
            ResolvedWork::DocumentOpened {
                tab,
                session,
                timestamp,
                url,
            } => {
                let mut messages = Vec::new();
                self.push_document_opened(&mut messages, tab.id(), &url, session.as_deref());
                self.push_lifecycle_event(
                    &mut messages,
                    tab.id(),
                    "init",
                    timestamp,
                    session.as_deref(),
                );
                messages
            }
            ResolvedWork::LifecycleCreated { tab, infos } => {
                self.lifecycle_created_messages(tab, infos)
            }
            ResolvedWork::PromptOpened { info, url } => self.prompt_opened_messages(&info, &url),
        };
        self.events.extend(messages);
    }

    fn lifecycle_created_messages(&mut self, tab: TabId, infos: CreatedInfos) -> Vec<Value> {
        let mut messages = Vec::new();
        match infos {
            CreatedInfos::Discovered(info) => {
                push_event(
                    &mut messages,
                    "Target.targetCreated",
                    &json!({ "targetInfo": info }),
                    self.discover_targets_reply_to.as_deref(),
                );
            }
            CreatedInfos::Attached(info) => self.push_auto_attached(&mut messages, tab, &info),
            CreatedInfos::Both {
                discovered,
                attached,
            } => {
                push_event(
                    &mut messages,
                    "Target.targetCreated",
                    &json!({ "targetInfo": discovered }),
                    self.discover_targets_reply_to.as_deref(),
                );
                self.push_auto_attached(&mut messages, tab, &attached);
            }
        }
        messages
    }

    fn push_auto_attached(&mut self, messages: &mut Vec<Value>, tab: TabId, info: &Value) {
        if let Ok(handle) = self.browser.tab(tab) {
            let session_id = self.mint(Target::Page(handle));
            self.auto_attached_tabs.insert(tab);
            push_event(
                messages,
                "Target.attachedToTarget",
                &json!({
                    "sessionId": session_id,
                    "targetInfo": info,
                    "waitingForDebugger": false,
                }),
                self.auto_attach_reply_to.as_deref(),
            );
        }
    }

    fn prompt_opened_messages(&self, info: &ActivePromptInfo, url: &str) -> Vec<Value> {
        let mut messages = Vec::new();
        if !self.prompt_tabs.contains(&info.tab) {
            return messages;
        }
        let params = json!({
            "url": url,
            "message": info.message,
            "type": info.kind.as_str(),
            "hasBrowserHandler": true,
            "defaultPrompt": info.default_value.clone().unwrap_or_default(),
        });
        for sess in self.sessions_for_tab(info.tab) {
            push_event(
                &mut messages,
                "Page.javascriptDialogOpening",
                &params,
                sess.as_deref(),
            );
        }
        messages
    }

    fn prompt_closed_messages(
        &self,
        tab: TabId,
        accepted: bool,
        user_text: Option<&str>,
    ) -> Vec<Value> {
        let mut messages = Vec::new();
        if !self.prompt_tabs.contains(&tab) {
            return messages;
        }
        let params = json!({
            "result": accepted,
            "userInput": user_text.unwrap_or_default(),
        });
        for sess in self.sessions_for_tab(tab) {
            push_event(
                &mut messages,
                "Page.javascriptDialogClosed",
                &params,
                sess.as_deref(),
            );
        }
        messages
    }

    fn event_messages(
        &mut self,
        tab: &TabHandle,
        session: Option<&str>,
        event: TabEvent,
        timestamp: f64,
    ) -> Vec<Value> {
        let mut messages = Vec::new();
        let tab_id = tab.id();
        let sess = session;
        match event {
            TabEvent::Navigated
            | TabEvent::SameDocumentNavigation { .. }
            | TabEvent::NavigationStarted { .. }
            | TabEvent::NavigationBegan { .. }
            | TabEvent::HistoryUpdated { .. }
            | TabEvent::HistoryTraversal { .. }
            | TabEvent::DocumentOpened
            | TabEvent::LoadStopped
            | TabEvent::NavigationFailed(_)
            | TabEvent::FrameDomContentLoaded { .. }
            | TabEvent::FrameLoad { .. }
            | TabEvent::Timer(_)
            | TabEvent::Fetch { .. }
            | TabEvent::FetchFailed
            | TabEvent::ScriptFailed
            | TabEvent::WindowOpened(_) => {}
            TabEvent::Load => {
                self.push_lifecycle_pair(
                    &mut messages,
                    tab_id,
                    "load",
                    "Page.loadEventFired",
                    timestamp,
                    sess,
                );
            }
            TabEvent::DomContentLoaded => {
                self.push_lifecycle_pair(
                    &mut messages,
                    tab_id,
                    "DOMContentLoaded",
                    "Page.domContentEventFired",
                    timestamp,
                    sess,
                );
            }
            TabEvent::NavigationRequested { url } => {
                self.push_navigation_requested(&mut messages, tab_id, &url, timestamp, sess);
            }
            TabEvent::NavigationResponded {
                status,
                status_text,
                url,
                headers,
                body,
            } => {
                let response = NavigationResponse {
                    status,
                    status_text,
                    url,
                    headers,
                    body,
                };
                self.push_navigation_responded(&mut messages, tab_id, response, timestamp, sess);
            }
            TabEvent::Binding { name, payload } => {
                self.push_binding_called(&mut messages, tab_id, &name, &payload, sess);
            }
            TabEvent::Console { level, args } => {
                // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-consoleAPICalled
                self.push_console_called(&mut messages, tab_id, level, &args, timestamp, sess);
            }
            TabEvent::FrameAttached { frame, parent, .. } => {
                push_frame_attached(&mut messages, tab_id, frame, parent, sess);
                self.replace_frame_contexts(&mut messages, tab_id, frame, "about:blank", sess);
            }
            TabEvent::FrameNavigated { frame, parent, url } => {
                push_frame_navigated(&mut messages, tab_id, frame, parent, &url, sess);
                self.replace_frame_contexts(&mut messages, tab_id, frame, &url, sess);
            }
            TabEvent::FrameDetached { frame, .. } => {
                push_frame_detached(&mut messages, tab_id, frame, sess);
                self.destroy_frame_contexts(&mut messages, tab_id, frame, sess);
            }
            event @ TabEvent::ExceptionThrown { .. } => {
                self.push_exception_event(&mut messages, tab_id, &event, timestamp, sess);
            }
            TabEvent::Crashed => push_target_crashed(&mut messages, tab_id, sess),
        }
        messages
    }

    fn push_lifecycle_pair(
        &self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        lifecycle_name: &str,
        page_event: &str,
        timestamp: f64,
        sess: Option<&str>,
    ) {
        self.push_lifecycle_event(messages, tab_id, lifecycle_name, timestamp, sess);
        push_event(messages, page_event, &json!({"timestamp": timestamp}), sess);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-bindingCalled
    fn push_binding_called(
        &self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        name: &str,
        payload: &str,
        sess: Option<&str>,
    ) {
        let context = self
            .default_contexts
            .get(&tab_id)
            .copied()
            .unwrap_or_default();
        push_event(
            messages,
            "Runtime.bindingCalled",
            &json!({"name": name, "payload": payload, "executionContextId": context}),
            sess,
        );
    }

    fn next_exception_id(&mut self) -> u64 {
        let id = self.next_exception_id;
        self.next_exception_id = self.next_exception_id.saturating_add(1);
        id
    }

    fn push_exception_event(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        event: &TabEvent,
        timestamp: f64,
        sess: Option<&str>,
    ) {
        let TabEvent::ExceptionThrown {
            text,
            filename,
            line,
            column,
            ..
        } = event
        else {
            return;
        };
        let context = self
            .default_contexts
            .get(&tab_id)
            .copied()
            .unwrap_or_default();
        let exception_id = self.next_exception_id();
        push_event(
            messages,
            "Runtime.exceptionThrown",
            &json!({
                "timestamp": timestamp,
                "exceptionDetails": {
                    "exceptionId": exception_id,
                    "text": text,
                    "lineNumber": line,
                    "columnNumber": column,
                    "url": filename,
                    "executionContextId": context,
                },
            }),
            sess,
        );
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-lifecycleEvent
    fn push_lifecycle_event(
        &self,
        messages: &mut Vec<Value>,
        tab: TabId,
        name: &str,
        timestamp: f64,
        session: Option<&str>,
    ) {
        if !self.lifecycle_events {
            return;
        }
        let mut lifecycle = json!({
            "method": "Page.lifecycleEvent",
            "params": {
                "frameId": tab.to_string(),
                "loaderId": self.current_loader(tab),
                "name": name,
                "timestamp": timestamp,
            },
        });
        attach_session(&mut lifecycle, session);
        messages.push(lifecycle);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Network/#event-requestWillBeSent
    fn push_navigation_requested(
        &mut self,
        messages: &mut Vec<Value>,
        tab: TabId,
        url: &str,
        timestamp: f64,
        session: Option<&str>,
    ) {
        let loader_id = if let Some(id) = self.loader_ids.get(&tab) {
            id.clone()
        } else {
            let id = self.next_loader_id();
            self.loader_ids.insert(tab, id.clone());
            id
        };
        let mut sent = json!({
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": loader_id,
                "loaderId": loader_id,
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                },
                "timestamp": timestamp,
                "type": "Document",
                "frameId": tab.to_string(),
                "initiator": {"type": "other"},
            },
        });
        attach_session(&mut sent, session);
        messages.push(sent);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Network/#event-responseReceived
    fn push_navigation_responded(
        &mut self,
        messages: &mut Vec<Value>,
        tab: TabId,
        response: NavigationResponse,
        timestamp: f64,
        session: Option<&str>,
    ) {
        let Some(request_id) = self.loader_ids.get(&tab).cloned() else {
            return;
        };
        let encoded_len = response.body.len();
        let mime_type = browser::mime_from_headers(&response.headers);
        if encoded_len <= 4 * 1024 * 1024 {
            while self.response_body_order.len() >= 32 {
                if let Some(oldest) = self.response_body_order.pop_front() {
                    self.response_bodies.remove(&oldest);
                }
            }
            if !self.response_bodies.contains_key(&request_id) {
                self.response_body_order.push_back(request_id.clone());
            }
            self.response_bodies
                .insert(request_id.clone(), (tab, response.body));
        }
        let mut header_map = serde_json::Map::new();
        for (name, value) in response.headers {
            header_map.insert(name, Value::String(value));
        }
        let headers = Value::Object(header_map);
        let mut received = json!({
            "method": "Network.responseReceived",
            "params": {
                "requestId": request_id,
                "timestamp": timestamp,
                "type": "Document",
                "response": {
                    "url": response.url,
                    "status": response.status,
                    "statusText": response.status_text,
                    "headers": headers,
                    "mimeType": mime_type,
                    "connectionReused": false,
                    "connectionId": 0,
                    "fromDiskCache": false,
                    "fromPrefetchCache": false,
                    "encodedDataLength": encoded_len,
                    "timing": {
                        "requestTime": timestamp,
                        "proxyStart": -1,
                        "proxyEnd": -1,
                        "dnsStart": -1,
                        "dnsEnd": -1,
                        "connectStart": -1,
                        "connectEnd": -1,
                        "sslStart": -1,
                        "sslEnd": -1,
                        "workerStart": -1,
                        "workerReady": -1,
                        "workerFetchStart": -1,
                        "workerRespondWithSetCacheKey": -1,
                        "sendStart": 0,
                        "sendEnd": 0,
                        "pushStart": 0,
                        "pushEnd": 0,
                        "receiveHeadersEnd": 0,
                    },
                },
            },
        });
        attach_session(&mut received, session);
        messages.push(received);
        let mut finished = json!({
            "method": "Network.loadingFinished",
            "params": {
                "requestId": request_id,
                "timestamp": timestamp,
                "encodedDataLength": encoded_len,
            },
        });
        attach_session(&mut finished, session);
        messages.push(finished);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-consoleAPICalled
    fn push_console_called(
        &self,
        messages: &mut Vec<Value>,
        tab: TabId,
        level: ConsoleLevel,
        args: &str,
        timestamp: f64,
        session: Option<&str>,
    ) {
        let Ok(args) = serde_json::from_str::<Value>(args) else {
            return;
        };
        let context = self.default_contexts.get(&tab).copied().unwrap_or_default();
        let mut called = json!({
            "method": "Runtime.consoleAPICalled",
            "params": {
                "type": level.as_str(),
                "args": args,
                "executionContextId": context,
                "timestamp": timestamp,
            },
        });
        attach_session(&mut called, session);
        messages.push(called);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-lifecycleEvent
    fn current_loader(&self, tab: TabId) -> String {
        self.current_loaders.get(&tab).cloned().unwrap_or_default()
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#type-Frame
    fn next_loader_id(&mut self) -> String {
        let id = format!("{}", self.next_loader);
        self.next_loader = self.next_loader.saturating_add(1);
        id
    }

    fn push_navigated(
        &mut self,
        messages: &mut Vec<Value>,
        tab: &TabHandle,
        url: &str,
        session: Option<&str>,
    ) {
        let tab_id = tab.id();
        let frame_id = tab_id.to_string();
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#type-Frame
        let loader_id = match self.loader_ids.remove(&tab_id) {
            Some(id) => id,
            None => self.next_loader_id(),
        };
        self.current_loaders.insert(tab_id, loader_id.clone());
        // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-executionContextCreated
        self.push_execution_contexts(messages, tab_id, url, session);
        let mut navigated = json!({
            "method": "Page.frameNavigated",
            "params": {"frame": {
                "id": frame_id,
                "loaderId": loader_id,
                "url": url,
                "securityOrigin": url_security_origin(url),
                "mimeType": "text/html",
            }},
        });
        attach_session(&mut navigated, session);
        messages.push(navigated);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-documentOpened
    fn push_document_opened(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        url: &str,
        session: Option<&str>,
    ) {
        let mut opened = json!({
            "method": "Page.documentOpened",
            "params": {"frame": {
                "id": tab_id.to_string(),
                "loaderId": self.current_loader(tab_id),
                "url": url,
                "securityOrigin": url_security_origin(url),
                "mimeType": "text/html",
            }},
        });
        attach_session(&mut opened, session);
        messages.push(opened);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-executionContextsCleared
    fn push_execution_contexts(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        url: &str,
        session: Option<&str>,
    ) {
        let mut cleared = json!({
            "method": "Runtime.executionContextsCleared",
            "params": {},
        });
        attach_session(&mut cleared, session);
        messages.push(cleared);
        self.frame_contexts.retain(|(owner, _), _| *owner != tab_id);
        self.isolated_contexts
            .retain(|_, (owner, _, _)| *owner != tab_id);
        self.default_contexts.remove(&tab_id);
        self.create_frame_context(messages, tab_id, FrameId::MAIN, None, url, session);
        if let Some(worlds) = self.isolated_worlds.get(&(tab_id, FrameId::MAIN)).cloned() {
            for world in worlds {
                self.create_frame_context(
                    messages,
                    tab_id,
                    FrameId::MAIN,
                    Some(&world),
                    url,
                    session,
                );
            }
        }
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-executionContextCreated
    fn replace_frame_contexts(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        frame: FrameId,
        url: &str,
        session: Option<&str>,
    ) {
        self.destroy_frame_contexts(messages, tab_id, frame, session);
        self.create_frame_context(messages, tab_id, frame, None, url, session);
        if let Some(worlds) = self.isolated_worlds.get(&(tab_id, frame)).cloned() {
            for world in worlds {
                self.create_frame_context(messages, tab_id, frame, Some(&world), url, session);
            }
        }
    }

    fn create_frame_context(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        frame: FrameId,
        world: Option<&str>,
        url: &str,
        session: Option<&str>,
    ) {
        let context_id = self.next_context;
        self.next_context = self.next_context.saturating_add(1);
        let default = world.is_none();
        if default {
            self.frame_contexts.insert((tab_id, frame), context_id);
            if frame == FrameId::MAIN {
                self.default_contexts.insert(tab_id, context_id);
            }
        } else {
            self.isolated_contexts.insert(
                context_id,
                (tab_id, frame, world.unwrap_or_default().to_owned()),
            );
        }
        let mut created = json!({
            "method": "Runtime.executionContextCreated",
            "params": {"context": {
                "id": context_id,
                "origin": url_security_origin(url),
                "name": world.unwrap_or_default(),
                "uniqueId": format!("ctx-{context_id}"),
                "auxData": {
                    "isDefault": default,
                    "type": if default { "default" } else { "isolated" },
                    "frameId": cdp_frame_id(tab_id, frame),
                },
            }},
        });
        attach_session(&mut created, session);
        messages.push(created);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#event-executionContextDestroyed
    fn destroy_frame_contexts(
        &mut self,
        messages: &mut Vec<Value>,
        tab_id: TabId,
        frame: FrameId,
        session: Option<&str>,
    ) {
        let mut destroyed = Vec::new();
        self.frame_contexts.retain(|&(owner, id), context| {
            let remove = owner == tab_id && id == frame;
            if remove {
                destroyed.push(*context);
            }
            !remove
        });
        self.isolated_contexts.retain(|context, (owner, id, _)| {
            let remove = *owner == tab_id && *id == frame;
            if remove {
                destroyed.push(*context);
            }
            !remove
        });
        if frame == FrameId::MAIN {
            self.default_contexts.remove(&tab_id);
        }
        for context_id in destroyed {
            let mut event = json!({
                "method": "Runtime.executionContextDestroyed",
                "params": {"executionContextId": context_id},
            });
            attach_session(&mut event, session);
            messages.push(event);
        }
    }

    fn context_of(&self, id: TabId) -> String {
        match self.browser.tab(id) {
            Ok(tab) => cdp_context_id(tab.user_context()),
            Err(_) => DEFAULT_BROWSER_CONTEXT_ID.to_owned(),
        }
    }

    fn resolve_user_context(
        &self,
        raw: Option<&str>,
        fallback: &UserContextId,
    ) -> Result<UserContextId, DispatchError> {
        let Some(id) = raw else {
            return Ok(fallback.clone());
        };
        let Some(uc) = user_context_from_cdp(id) else {
            return Err(DispatchError::InvalidParams("browserContextId".to_owned()));
        };
        let known = self
            .browser
            .user_contexts()
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
        if !known.contains(&uc) {
            return Err(DispatchError::InvalidParams("browserContextId".to_owned()));
        }
        Ok(uc)
    }

    fn sessions_for_tab(&self, tab_id: TabId) -> Vec<Option<String>> {
        let mut out: Vec<Option<String>> = self
            .sessions
            .iter()
            .filter_map(|(sid, target)| match target {
                Target::Page(tab) if tab.id() == tab_id => Some(Some(sid.clone())),
                _ => None,
            })
            .collect();
        if self.tab.as_ref().is_some_and(|t| t.id() == tab_id) {
            out.push(None);
        }
        out
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-getTargetInfo
    async fn target_info_for(
        &mut self,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::GetTargetInfo = params.parse()?;
        match params.target_id {
            Some(raw) => {
                let id = raw
                    .parse::<u64>()
                    .map(TabId::new)
                    .map_err(|_| DispatchError::InvalidParams("targetId".to_owned()))?;
                let context_id = self.context_of(id);
                Ok(json!({"targetInfo": target_info(&self.browser, id, &context_id).await}))
            }
            None => Ok(json!({
                "targetInfo": {
                    "targetId": "browser",
                    "type": "browser",
                    "title": "",
                    "url": "",
                    "attached": true,
                    "canAccessOpener": false,
                }
            })),
        }
    }

    async fn set_auto_attach(
        &mut self,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::SetAutoAttach = params.parse()?;
        let auto_attach = params.auto_attach;
        self.auto_attach = auto_attach;
        self.auto_attach_reply_to = session.map(str::to_owned);
        if auto_attach {
            for id in self.browser.tabs().unwrap_or_default() {
                if self.auto_attached_tabs.contains(&id) {
                    continue;
                }
                if let Ok(tab) = self.browser.tab(id) {
                    let session_id = self.mint(Target::Page(tab.clone()));
                    self.auto_attached_tabs.insert(id);
                    self.push_attached(session, &session_id, &tab).await;
                }
            }
        }
        Ok(json!({}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-setDiscoverTargets
    async fn set_discover_targets(
        &mut self,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::SetDiscoverTargets = params.parse()?;
        self.discover_targets = params.discover;
        self.discover_targets_reply_to = if params.discover {
            session.map(str::to_owned)
        } else {
            None
        };
        if params.discover {
            for id in self.browser.tabs().unwrap_or_default() {
                let context_id = self.context_of(id);
                let info = target_info(&self.browser, id, &context_id).await;
                self.push_session_event(
                    session,
                    "Target.targetCreated",
                    &json!({ "targetInfo": info }),
                );
            }
        }
        Ok(json!({}))
    }

    fn mint(&mut self, session: Target) -> String {
        let session_id = format!("s{}", self.next_session_id);
        self.next_session_id = self.next_session_id.saturating_add(1);
        self.sessions.insert(session_id.clone(), session);
        session_id
    }

    async fn push_attached(&mut self, session: Option<&str>, session_id: &str, tab: &TabHandle) {
        let context_id = cdp_context_id(tab.user_context());
        let mut info = target_info(&self.browser, tab.id(), &context_id).await;
        if let Some(object) = info.as_object_mut() {
            object.insert("attached".into(), json!(true));
        }
        self.push_session_event(
            session,
            "Target.attachedToTarget",
            &json!({
                "sessionId": session_id,
                "targetInfo": info,
                "waitingForDebugger": false,
            }),
        );
    }

    async fn dispatch_text(&mut self, text: &str) -> Outcome {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(err) => {
                return Outcome {
                    reply: json!({
                        "id": Value::Null,
                        "error": {"code": -32700, "message": err.to_string()},
                    }),
                    close: false,
                    deferred: false,
                };
            }
        };
        let id = parsed.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = parsed.get("method").and_then(Value::as_str) else {
            return Outcome {
                reply: json!({
                    "id": id,
                    "error": {"code": -32600, "message": "missing method"},
                }),
                close: false,
                deferred: false,
            };
        };
        let params = params::RawParams::from_request(&parsed);
        let session = parsed.get("sessionId").and_then(Value::as_str);
        match self.dispatch(method, params, &id, session).await {
            Ok(DispatchResult::Immediate(result)) => {
                let mut reply = json!({"id": id, "result": result});
                attach_session(&mut reply, session);
                Outcome {
                    reply,
                    close: method == "Browser.close",
                    deferred: false,
                }
            }
            Ok(DispatchResult::Deferred) => Outcome {
                reply: Value::Null,
                close: false,
                deferred: true,
            },
            Err(error) => {
                let mut reply = json!({
                    "id": id,
                    "error": {
                        "code": error.code(),
                        "message": error.message(method),
                    },
                });
                attach_session(&mut reply, session);
                Outcome {
                    reply,
                    close: false,
                    deferred: false,
                }
            }
        }
    }

    async fn dispatch(
        &mut self,
        method: &str,
        params: params::RawParams<'_>,
        request_id: &Value,
        session: Option<&str>,
    ) -> Result<DispatchResult, DispatchError> {
        if method != "Browser.close" && self.browser.is_closed() {
            return Err(DispatchError::Failed("browser closed".into()));
        }
        let target = match session {
            Some(session) => self
                .sessions
                .get(session)
                .cloned()
                .ok_or_else(|| DispatchError::Failed("unknown session".into()))?,
            None => match self.tab.clone() {
                Some(tab) => Target::Page(tab),
                None => Target::Browser,
            },
        };
        let handler = route(method, &target).ok_or(DispatchError::MethodNotFound)?;
        self.dispatch_handler(handler, params, &target, request_id, session)
            .await
    }

    async fn dispatch_handler(
        &mut self,
        handler: Handler,
        params: params::RawParams<'_>,
        target: &Target,
        request_id: &Value,
        session: Option<&str>,
    ) -> Result<DispatchResult, DispatchError> {
        let target_uc = target_user_context(target);
        match handler {
            Handler::Accept(reason) => accept(reason, params).map(DispatchResult::Immediate),
            Handler::ClearBrowserCookies => {
                self.browser
                    .clear_cookies_in(&target_uc)
                    .map_err(|error| DispatchError::Failed(error.to_string()))?;
                Ok(DispatchResult::Immediate(json!({})))
            }
            Handler::ClearBrowserCache => {
                self.browser
                    .clear_cache_in(&target_uc)
                    .map_err(|error| DispatchError::Failed(error.to_string()))?;
                Ok(DispatchResult::Immediate(json!({})))
            }
            Handler::SetCacheDisabled => {
                let params: params::SetCacheDisabled = params.parse()?;
                self.browser
                    .set_cache_disabled_in(&target_uc, params.cache_disabled)
                    .map_err(|error| DispatchError::Failed(error.to_string()))?;
                Ok(DispatchResult::Immediate(json!({})))
            }
            Handler::StorageGetCookies => self
                .dispatch_storage_cookies(StorageCookieOp::Get, params, &target_uc)
                .map(DispatchResult::Immediate),
            Handler::StorageSetCookies => self
                .dispatch_storage_cookies(StorageCookieOp::Set, params, &target_uc)
                .map(DispatchResult::Immediate),
            Handler::StorageClearCookies => self
                .dispatch_storage_cookies(StorageCookieOp::Clear, params, &target_uc)
                .map(DispatchResult::Immediate),
            Handler::GetTargetInfo => match target {
                Target::Page(tab) => {
                    let context_id = cdp_context_id(tab.user_context());
                    let mut info = target_info(&self.browser, tab.id(), &context_id).await;
                    if let Some(object) = info.as_object_mut() {
                        object.insert("attached".into(), json!(true));
                    }
                    Ok(DispatchResult::Immediate(json!({"targetInfo": info})))
                }
                Target::Browser => self
                    .target_info_for(params)
                    .await
                    .map(DispatchResult::Immediate),
            },
            Handler::Page(handler) => match target {
                Target::Page(tab) => {
                    self.dispatch_page(handler, params, tab, request_id, session)
                        .await
                }
                Target::Browser => Err(DispatchError::MethodNotFound),
            },
            Handler::Browser(handler) => self
                .dispatch_browser(handler, params, session)
                .await
                .map(DispatchResult::Immediate),
        }
    }

    fn dispatch_storage_cookies(
        &self,
        op: StorageCookieOp,
        params: params::RawParams<'_>,
        fallback: &UserContextId,
    ) -> Result<Value, DispatchError> {
        match op {
            StorageCookieOp::Get => {
                let params: params::StorageBrowserContext = params.parse()?;
                let uc =
                    self.resolve_user_context(params.browser_context_id.as_deref(), fallback)?;
                let records = self
                    .browser
                    .all_cookie_records_in(&uc)
                    .map_err(|error| DispatchError::Failed(error.to_string()))?;
                let cookies: Vec<Value> = records.iter().map(cdp_cookie_json).collect();
                Ok(json!({ "cookies": cookies }))
            }
            StorageCookieOp::Set => {
                let params: params::SetCookies = params.parse()?;
                let uc =
                    self.resolve_user_context(params.browser_context_id.as_deref(), fallback)?;
                set_cdp_cookies(&self.browser, &uc, &params.cookies, None)?;
                Ok(json!({}))
            }
            StorageCookieOp::Clear => {
                let params: params::StorageBrowserContext = params.parse()?;
                let uc =
                    self.resolve_user_context(params.browser_context_id.as_deref(), fallback)?;
                self.browser
                    .clear_cookies_in(&uc)
                    .map_err(|error| DispatchError::Failed(error.to_string()))?;
                Ok(json!({}))
            }
        }
    }

    async fn dispatch_page(
        &mut self,
        handler: PageHandler,
        params: params::RawParams<'_>,
        tab: &TabHandle,
        request_id: &Value,
        session: Option<&str>,
    ) -> Result<DispatchResult, DispatchError> {
        match handler {
            PageHandler::RuntimeEvaluate => {
                let (source, options) = RuntimeEntry::Evaluate.decode(params)?;
                self.dispatch_runtime(source, options, tab, request_id, session)
                    .await
            }
            PageHandler::RuntimeCallFunctionOn => {
                let (source, options) = RuntimeEntry::CallFunctionOn.decode(params)?;
                self.dispatch_runtime(source, options, tab, request_id, session)
                    .await
            }
            PageHandler::RuntimeRunScript => {
                let req: params::RunScript = params.parse()?;
                let Some((owner, expression)) = self.compiled_scripts.get(&req.script_id) else {
                    return Err(DispatchError::Failed("unknown scriptId".to_owned()));
                };
                if *owner != tab.id() {
                    return Err(DispatchError::Failed("unknown scriptId".to_owned()));
                }
                let expression = expression.clone();
                self.dispatch_runtime(
                    RuntimeSource::Evaluate { expression },
                    req.options,
                    tab,
                    request_id,
                    session,
                )
                .await
            }
            PageHandler::Navigate => self.navigate_tab(params, tab, request_id, session).await,
            other => self
                .dispatch_page_sync(other, params, tab, session)
                .await
                .map(DispatchResult::Immediate),
        }
    }

    async fn dispatch_page_sync(
        &mut self,
        handler: PageHandler,
        params: params::RawParams<'_>,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        match handler {
            PageHandler::RuntimeEvaluate
            | PageHandler::RuntimeCallFunctionOn
            | PageHandler::RuntimeRunScript
            | PageHandler::Navigate => Err(DispatchError::MethodNotFound),
            PageHandler::Enable => self.page_enable(tab, session),
            PageHandler::Disable => Ok(self.page_disable(tab, session)),
            PageHandler::NavigateToHistoryEntry => {
                self.navigate_to_history_entry(params, tab).await
            }
            PageHandler::SetDocumentContent => set_document_content(tab, params).await,
            PageHandler::HandleJavaScriptDialog => self.handle_javascript_dialog(tab, params),
            PageHandler::StopLoading => {
                tab.stop_loading()
                    .await
                    .map_err(|err| DispatchError::Failed(err.to_string()))?;
                Ok(json!({}))
            }
            PageHandler::CaptureScreenshot => {
                let omit = self
                    .omit_background
                    .get(&tab.id())
                    .copied()
                    .unwrap_or(false);
                capture_screenshot(tab, params, omit).await
            }
            PageHandler::SetDefaultBackgroundColorOverride => {
                self.set_default_background_color_override(params, tab)
            }
            PageHandler::NetworkEnable => {
                self.subscribe_tab(tab, session)?;
                self.network_enabled.insert(tab.id());
                if self.network_rx.is_none() {
                    self.network_rx = Some(self.browser.network_broker().subscribe());
                }
                Ok(json!({}))
            }
            PageHandler::NetworkDisable => {
                self.network_enabled.remove(&tab.id());
                if !self.prompt_tabs.contains(&tab.id()) {
                    self.unsubscribe_tab(tab.id(), session);
                }
                self.maybe_drop_network_rx();
                Ok(json!({}))
            }
            PageHandler::NetworkGetResponseBody => self.get_response_body(tab, params),
            PageHandler::NetworkSetExtraHttpHeaders => set_extra_http_headers(tab, params).await,
            PageHandler::NetworkGetCookies => self.network_get_cookies(tab, params).await,
            PageHandler::NetworkGetAllCookies => self.network_get_all_cookies(tab),
            PageHandler::NetworkSetCookie => self.network_set_cookie(tab, params).await,
            PageHandler::NetworkSetCookies => self.network_set_cookies(tab, params).await,
            PageHandler::NetworkDeleteCookies => {
                let params: params::DeleteCookies = params.parse()?;
                delete_cdp_cookies(&self.browser, tab.user_context(), &params)?;
                Ok(json!({}))
            }
            PageHandler::NetworkSetBlockedUrls => self.network_set_blocked_urls(tab, params),
            PageHandler::FetchEnable => self.fetch_enable(tab, params),
            PageHandler::FetchDisable => {
                self.clear_fetch_intercepts(tab.id());
                Ok(json!({}))
            }
            PageHandler::FetchContinueRequest => self.fetch_continue_request(params),
            PageHandler::FetchContinueResponse => self.fetch_continue_response(params),
            PageHandler::FetchFulfillRequest => self.fetch_fulfill_request(params),
            PageHandler::FetchFailRequest => self.fetch_fail_request(params),
            PageHandler::RuntimeCompileScript => self.runtime_compile_script(tab, params).await,
            PageHandler::CreateIsolatedWorld => self.create_isolated_world(params, tab, session),
            PageHandler::SetLifecycleEventsEnabled => {
                let params: params::SetLifecycleEventsEnabled = params.parse()?;
                self.lifecycle_events = params.enabled;
                Ok(json!({}))
            }
            PageHandler::RuntimeEnable => self.runtime_enable(tab, session).await,
            PageHandler::RuntimeDisable | PageHandler::CssDisable => Ok(json!({})),
            PageHandler::RuntimeAddBinding => add_binding(params, tab).await,
            PageHandler::RuntimeReleaseObject => runtime_release_object(tab, params).await,
            PageHandler::RuntimeReleaseObjectGroup => {
                runtime_release_object_group(tab, params).await
            }
            PageHandler::CssEnable => self.css_enable(tab, session).await,
            PageHandler::TracingEnd => Ok(self.tracing_end(session)),
            PageHandler::Script(method) => {
                let world = params
                    .parse::<params::ExecutionContext>()
                    .ok()
                    .and_then(|ctx| ctx.execution_context_id)
                    .and_then(|id| self.isolated_contexts.get(&id))
                    .filter(|(owner, _, _)| *owner == tab.id())
                    .map(|(_, _, name)| name.clone());
                let files = Arc::clone(&self.files);
                run_script(method, params, tab, world.as_deref(), files).await
            }
        }
    }

    fn page_enable(
        &mut self,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        self.subscribe_tab(tab, session)?;
        self.prompt_tabs.insert(tab.id());
        if self.prompt_rx.is_none() {
            self.prompt_rx = Some(self.automation.subscribe_prompts());
        }
        self.automation.set_tab_prompt_behavior(
            tab.id(),
            Some(PromptBehaviorMap::uniform(PromptBehavior::Ignore)),
        );
        Ok(json!({}))
    }

    fn page_disable(&mut self, tab: &TabHandle, session: Option<&str>) -> Value {
        self.prompt_tabs.remove(&tab.id());
        if !self.network_enabled.contains(&tab.id()) {
            self.unsubscribe_tab(tab.id(), session);
        }
        self.automation.clear_tab_prompt(tab.id());
        if self.prompt_tabs.is_empty() {
            self.prompt_rx = None;
        }
        json!({})
    }

    fn network_set_blocked_urls(
        &self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::SetBlockedUrls = params.parse()?;
        self.automation.set_blocked_urls(tab.id(), params.urls);
        Ok(json!({}))
    }

    fn handle_javascript_dialog(
        &self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::HandleJavaScriptDialog = params.parse()?;
        if !self
            .browser
            .prompt_broker()
            .handle_prompt(tab.id(), params.accept, params.prompt_text)
        {
            return Err(DispatchError::Failed("No dialog is showing".to_owned()));
        }
        Ok(json!({}))
    }

    async fn network_get_cookies(
        &mut self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::GetCookies = params.parse()?;
        let urls: Vec<String> = match params.urls {
            Some(list) => list,
            None => vec![tab.document_url().await.unwrap_or_default()],
        };
        let mut seen = HashSet::new();
        let mut cookies = Vec::new();
        for raw in urls {
            let Ok(parsed) = url::Url::parse(&raw) else {
                continue;
            };
            if let Ok(records) = self.browser.cookie_records_in(tab.user_context(), &parsed) {
                for rec in records {
                    let key = (rec.name.clone(), rec.domain.clone(), rec.path.clone());
                    if seen.insert(key) {
                        cookies.push(cdp_cookie_json(&rec));
                    }
                }
            }
        }
        Ok(json!({ "cookies": cookies }))
    }

    fn network_get_all_cookies(&self, tab: &TabHandle) -> Result<Value, DispatchError> {
        let records = self
            .browser
            .all_cookie_records_in(tab.user_context())
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
        let cookies: Vec<Value> = records.iter().map(cdp_cookie_json).collect();
        Ok(json!({ "cookies": cookies }))
    }

    async fn network_set_cookie(
        &mut self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let param: params::CookieParam = params.parse()?;
        let current_url = tab.document_url().await.ok();
        let success = set_cdp_cookies(
            &self.browser,
            tab.user_context(),
            &[param],
            current_url.as_deref(),
        )?;
        Ok(json!({ "success": success }))
    }

    async fn network_set_cookies(
        &mut self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::SetCookies = params.parse()?;
        let current_url = tab.document_url().await.ok();
        set_cdp_cookies(
            &self.browser,
            tab.user_context(),
            &params.cookies,
            current_url.as_deref(),
        )?;
        Ok(json!({}))
    }

    async fn runtime_enable(
        &mut self,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let url = tab.document_url().await.unwrap_or_default();
        let mut events = Vec::new();
        self.replace_frame_contexts(&mut events, tab.id(), FrameId::MAIN, &url, session);
        let frames = tab.frames().await.unwrap_or_default();
        for frame in frames.into_iter().filter(|frame| frame.id != FrameId::MAIN) {
            self.replace_frame_contexts(&mut events, tab.id(), frame.id, &frame.url, session);
        }
        self.events.extend(events);
        Ok(json!({}))
    }

    async fn css_enable(
        &mut self,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        for mut header in css_stylesheets(tab).await? {
            if let Some(object) = header.as_object_mut() {
                object.insert("frameId".into(), json!(tab.id().to_string()));
            }
            self.push_session_event(session, "CSS.styleSheetAdded", &json!({"header": header}));
        }
        Ok(json!({}))
    }

    fn tracing_end(&mut self, session: Option<&str>) -> Value {
        self.push_session_event(
            session,
            "Tracing.dataCollected",
            &json!({"value": [{
                "name": "process_name", "ph": "M",
                "args": {"name": "tinybrowser"},
            }]}),
        );
        self.push_session_event(
            session,
            "Tracing.tracingComplete",
            &json!({"dataLossOccurred": false}),
        );
        json!({})
    }

    fn create_isolated_world(
        &mut self,
        params: params::RawParams<'_>,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::CreateIsolatedWorld = params.parse()?;
        let frame = requested_frame(tab, params.frame_id.as_deref())?;
        let context_id = self.next_context;
        self.next_context = self.next_context.saturating_add(1);
        let name = params.world_name.unwrap_or_default();
        if !name.is_empty() {
            let worlds = self.isolated_worlds.entry((tab.id(), frame)).or_default();
            if !worlds.contains(&name) {
                worlds.push(name.clone());
            }
            self.isolated_contexts
                .insert(context_id, (tab.id(), frame, name.clone()));
        }
        self.push_session_event(
            session,
            "Runtime.executionContextCreated",
            &json!({"context": {
                "id": context_id,
                "origin": "://",
                "name": name,
                "uniqueId": format!("ctx-{context_id}"),
                "auxData": {
                    "isDefault": false,
                    "type": "isolated",
                    "frameId": cdp_frame_id(tab.id(), frame),
                },
            }}),
        );
        Ok(json!({"executionContextId": context_id}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-navigateToHistoryEntry
    async fn navigate_to_history_entry(
        &mut self,
        params: params::RawParams<'_>,
        tab: &TabHandle,
    ) -> Result<Value, DispatchError> {
        let params: params::NavigateToHistoryEntry = params.parse()?;
        tab.traverse_to_entry(browser::EntryId::new(params.entry_id))
            .await
            .map_err(|error| DispatchError::Failed(error.to_string()))?;
        Ok(json!({}))
    }

    async fn dispatch_browser(
        &mut self,
        handler: BrowserHandler,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        match handler {
            BrowserHandler::GetVersion => Ok(json!({
                "protocolVersion": "1.3",
                "product": self.browser.identity().product.clone(),
                "revision": "0",
                "userAgent": self.browser.identity().user_agent.as_str(),
                "jsVersion": "QuickJS",
            })),
            BrowserHandler::Close => {
                let result = self.browser.close().await;
                self.sessions.clear();
                self.stop_subscriptions();
                self.tab = None;
                result.map_err(|error| DispatchError::Failed(error.to_string()))?;
                Ok(json!({}))
            }
            BrowserHandler::SetAutoAttach => self.set_auto_attach(params, session).await,
            BrowserHandler::SetDiscoverTargets => self.set_discover_targets(params, session).await,
            BrowserHandler::GetTargets => self.target_list().await,
            BrowserHandler::CreateTarget => self.create_target(params, session).await,
            BrowserHandler::CloseTarget => self.close_target(params, session).await,
            // https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-createBrowserContext
            BrowserHandler::CreateBrowserContext => {
                let uc = self
                    .browser
                    .create_user_context()
                    .await
                    .map_err(|err| DispatchError::Failed(err.to_string()))?;
                Ok(json!({ "browserContextId": uc.as_str() }))
            }
            // https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-disposeBrowserContext
            BrowserHandler::DisposeBrowserContext => {
                self.dispose_browser_context(params, session).await
            }
            // https://chromedevtools.github.io/devtools-protocol/tot/Target/#method-getBrowserContexts
            BrowserHandler::GetBrowserContexts => {
                let mut ids: Vec<String> = self
                    .browser
                    .user_contexts()
                    .map_err(|err| DispatchError::Failed(err.to_string()))?
                    .into_iter()
                    .filter(|uc| !uc.is_default())
                    .map(|uc| uc.as_str().to_owned())
                    .collect();
                ids.sort();
                Ok(json!({ "browserContextIds": ids }))
            }
            BrowserHandler::AttachToTarget => {
                let params: params::AttachToTarget = params.parse()?;
                let id = target_id(&params.target_id)?;
                if params.flatten != Some(true) {
                    return Err(DispatchError::Failed(
                        "attachToTarget requires flatten".into(),
                    ));
                }
                let tab = self
                    .browser
                    .tab(id)
                    .map_err(|err| DispatchError::Failed(err.to_string()))?;
                Ok(json!({ "sessionId": self.mint(Target::Page(tab)) }))
            }
            BrowserHandler::AttachToBrowserTarget => {
                Ok(json!({ "sessionId": self.mint(Target::Browser) }))
            }
            BrowserHandler::DetachFromTarget => {
                let params: params::DetachFromTarget = params.parse()?;
                if let Some(session) = params.session_id {
                    self.sessions.remove(&session);
                    self.unsubscribe_session(&session);
                }
                Ok(json!({}))
            }
        }
    }

    async fn create_target(
        &mut self,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::CreateTarget = params.parse()?;
        let uc = self.resolve_user_context(
            params.browser_context_id.as_deref(),
            &UserContextId::default_context(),
        )?;
        let url = params.url.as_str();
        let tab = self
            .browser
            .create_tab_in(uc)
            .await
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
        let open_result = if url.is_empty() || url == "about:blank" {
            tab.load_html("<!doctype html><title></title>")
                .await
                .map_err(|err| DispatchError::Failed(err.to_string()))
        } else {
            open_url(&tab, url).await.map(|_outcome| ())
        };
        if let Err(error) = open_result {
            let _result = self.browser.close_tab(tab.id()).await;
            return Err(error);
        }
        if self.auto_attach {
            let session_id = self.mint(Target::Page(tab.clone()));
            self.auto_attached_tabs.insert(tab.id());
            self.push_attached(session, &session_id, &tab).await;
        }
        Ok(json!({ "targetId": tab.id().to_string() }))
    }

    async fn dispose_browser_context(
        &mut self,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::DisposeBrowserContext = params.parse()?;
        let Some(uc) = user_context_from_cdp(&params.browser_context_id) else {
            return Err(DispatchError::Failed(format!(
                "unknown browser context: {}",
                params.browser_context_id
            )));
        };
        if uc.is_default() {
            return Err(DispatchError::Failed(
                "cannot dispose default browser context".to_owned(),
            ));
        }
        let tabs = self.browser.tabs_in(&uc).unwrap_or_default();
        for id in tabs {
            let _ = self.close_tab_id(id, session).await;
        }
        self.browser
            .remove_user_context(&uc)
            .await
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
        Ok(json!({}))
    }

    async fn close_target(
        &mut self,
        params: params::RawParams<'_>,
        session: Option<&str>,
    ) -> Result<Value, DispatchError> {
        let params: params::CloseTarget = params.parse()?;
        let id = target_id(&params.target_id)?;
        self.close_tab_id(id, session).await?;
        Ok(json!({ "success": true }))
    }

    async fn close_tab_id(
        &mut self,
        id: TabId,
        session: Option<&str>,
    ) -> Result<(), DispatchError> {
        if self.auto_attach {
            let detached: Vec<String> = self
                .sessions
                .iter()
                .filter(|(_, session)| match session {
                    Target::Page(tab) => tab.id() == id,
                    Target::Browser => false,
                })
                .map(|(session, _)| session.clone())
                .collect();
            for session_id in detached {
                self.push_session_event(
                    session,
                    "Target.detachedFromTarget",
                    &json!({
                        "sessionId": session_id,
                        "targetId": id.to_string(),
                    }),
                );
            }
        }
        self.browser
            .close_tab(id)
            .await
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
        self.cleanup_tab_state(id);
        Ok(())
    }

    fn cleanup_tab_state(&mut self, id: TabId) {
        self.sessions.retain(|_, session| match session {
            Target::Page(tab) => tab.id() != id,
            Target::Browser => true,
        });
        self.unsubscribe_tab_id(id);
        self.auto_attached_tabs.remove(&id);
        self.network_enabled.remove(&id);
        self.automation.clear_tab(id);
        if self.prompt_tabs.remove(&id) && self.prompt_tabs.is_empty() {
            self.prompt_rx = None;
        }
        self.clear_fetch_intercepts(id);
        self.loader_ids.remove(&id);
        self.current_loaders.remove(&id);
        self.default_contexts.remove(&id);
        self.frame_contexts.retain(|(owner, _), _| *owner != id);
        self.isolated_worlds.retain(|(owner, _), _| *owner != id);
        self.isolated_contexts
            .retain(|_, (owner, _, _)| *owner != id);
        self.compiled_scripts.retain(|_, (owner, _)| *owner != id);
        self.compiled_script_order
            .retain(|key| self.compiled_scripts.contains_key(key));
        self.response_bodies.retain(|_, (owner, _)| *owner != id);
        self.response_body_order
            .retain(|key| self.response_bodies.contains_key(key));
        self.omit_background.remove(&id);
        if self.tab.as_ref().is_some_and(|tab| tab.id() == id) {
            self.tab = None;
        }
    }

    async fn target_list(&mut self) -> Result<Value, DispatchError> {
        let mut target_infos = Vec::new();
        for id in self
            .browser
            .tabs()
            .map_err(|error| DispatchError::Failed(error.to_string()))?
        {
            let context_id = self.context_of(id);
            target_infos.push(target_info(&self.browser, id, &context_id).await);
        }
        Ok(json!({ "targetInfos": target_infos }))
    }

    async fn navigate_tab(
        &mut self,
        params: params::RawParams<'_>,
        tab: &TabHandle,
        request_id: &Value,
        session: Option<&str>,
    ) -> Result<DispatchResult, DispatchError> {
        let params: params::Navigate = params.parse()?;
        let url = if params.url.is_empty() {
            "about:blank"
        } else {
            params.url.as_str()
        };
        let frame_id = tab.id().to_string();
        let events = tab
            .subscribe()
            .map_err(|error| DispatchError::Failed(error.to_string()))?;
        let outcome = open_url_with_referrer(tab, url, params.referrer.as_deref()).await?;
        if outcome == GotoOutcome::Fragment {
            return Ok(DispatchResult::Immediate(json!({ "frameId": frame_id })));
        }
        let loader_id = self.next_loader_id();
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-frameNavigated
        self.loader_ids.insert(tab.id(), loader_id.clone());
        let req_id = request_id.clone();
        let session = session.map(str::to_owned);
        self.defer(async move {
            let result = match wait_for_navigation(events, Duration::from_secs(30)).await {
                Ok(()) => json!({"frameId": frame_id, "loaderId": loader_id}),
                Err(error_text) => json!({
                    "frameId": frame_id,
                    "loaderId": loader_id,
                    "errorText": error_text,
                }),
            };
            let mut reply = json!({"id": req_id, "result": result});
            attach_session(&mut reply, session.as_deref());
            reply
        });
        Ok(DispatchResult::Deferred)
    }

    fn set_default_background_color_override(
        &mut self,
        params: params::RawParams<'_>,
        tab: &TabHandle,
    ) -> Result<Value, DispatchError> {
        let params: params::DefaultBackgroundColorOverride = params.parse()?;
        let omit = params
            .color
            .and_then(|color| color.a)
            .is_some_and(|alpha| alpha == 0.0);
        if omit {
            self.omit_background.insert(tab.id(), true);
        } else {
            self.omit_background.remove(&tab.id());
        }
        Ok(json!({}))
    }

    fn get_response_body(
        &self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::GetResponseBody = params.parse()?;
        if let Some(raw_num) = params.request_id.strip_prefix("net-") {
            if let Ok(num) = raw_num.parse::<u64>()
                && let Some((owner, bytes)) = self
                    .browser
                    .network_broker()
                    .response_body_with_tab(NetworkRequestId::new(num))
                && owner == Some(tab.id())
            {
                return Ok(json!({
                    "body": BASE64_STANDARD.encode(&bytes),
                    "base64Encoded": true,
                }));
            }
            return Err(DispatchError::Failed(
                "No resource with given identifier found".into(),
            ));
        }
        if let Some((owner, bytes)) = self.response_bodies.get(&params.request_id)
            && *owner == tab.id()
        {
            return Ok(json!({
                "body": BASE64_STANDARD.encode(bytes),
                "base64Encoded": true,
            }));
        }
        Err(DispatchError::Failed(
            "No resource with given identifier found".into(),
        ))
    }

    fn maybe_drop_network_rx(&mut self) {
        if self.network_enabled.is_empty() && self.fetch_intercepts.is_empty() {
            self.network_rx = None;
        }
    }

    fn clear_fetch_intercepts(&mut self, tab_id: TabId) {
        if let Some(ids) = self.fetch_intercepts.remove(&tab_id) {
            for id in ids {
                let _ = self.automation.remove_intercept(id);
            }
        }
        self.maybe_drop_network_rx();
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Fetch/#method-enable
    fn fetch_enable(
        &mut self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::FetchEnable = params.parse()?;
        self.clear_fetch_intercepts(tab.id());
        if self.network_rx.is_none() {
            self.network_rx = Some(self.automation.subscribe_network());
        }
        let patterns = params.patterns.unwrap_or_default();
        let mut ids = Vec::new();
        if patterns.is_empty() {
            let id = self.automation.add_intercept(
                vec![InterceptPhase::BeforeRequestSent],
                InterceptScope::Tabs(vec![tab.id()]),
                vec![UrlPattern::Wildcard("*".to_owned())],
            );
            ids.push(id);
        } else {
            for pat in patterns {
                let phase = match pat.request_stage.as_deref() {
                    None | Some("Request") => InterceptPhase::BeforeRequestSent,
                    Some("Response") => InterceptPhase::ResponseStarted,
                    Some(_) => {
                        return Err(DispatchError::InvalidParams("requestStage".to_owned()));
                    }
                };
                let url_pat =
                    UrlPattern::Wildcard(pat.url_pattern.unwrap_or_else(|| "*".to_owned()));
                let id = self.automation.add_intercept(
                    vec![phase],
                    InterceptScope::Tabs(vec![tab.id()]),
                    vec![url_pat],
                );
                ids.push(id);
            }
        }
        self.fetch_intercepts.insert(tab.id(), ids);
        Ok(json!({}))
    }

    fn parse_fetch_request_id(raw: &str) -> Result<NetworkRequestId, DispatchError> {
        let stripped = raw.strip_prefix("net-").unwrap_or(raw);
        let num = stripped
            .parse::<u64>()
            .map_err(|_| DispatchError::InvalidParams("requestId".to_owned()))?;
        Ok(NetworkRequestId::new(num))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Fetch/#method-continueRequest
    fn fetch_continue_request(
        &self,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::FetchContinueRequest = params.parse()?;
        let req_id = Self::parse_fetch_request_id(&params.request_id)?;
        let headers = params
            .headers
            .map(|list| list.into_iter().map(|h| (h.name, h.value)).collect());
        let body = params
            .post_data
            .map(|b64| {
                BASE64_STANDARD
                    .decode(b64)
                    .map_err(|_| DispatchError::InvalidParams("postData".to_owned()))
            })
            .transpose()?;
        self.automation
            .resolve_intercept(
                req_id,
                InterceptDecision::ContinueRequest {
                    url: params.url,
                    method: params.method,
                    headers,
                    body,
                },
            )
            .map_err(|_| DispatchError::Failed("Invalid InterceptionId.".to_owned()))?;
        Ok(json!({}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Fetch/#method-continueResponse
    fn fetch_continue_response(
        &self,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        let params: params::FetchContinueResponse = params.parse()?;
        let req_id = Self::parse_fetch_request_id(&params.request_id)?;
        let headers = params
            .response_headers
            .map(|list| list.into_iter().map(|h| (h.name, h.value)).collect());
        self.automation
            .resolve_intercept(
                req_id,
                InterceptDecision::ContinueResponse {
                    status: params.response_code,
                    reason_phrase: params.response_phrase,
                    headers,
                },
            )
            .map_err(|_| DispatchError::Failed("Invalid InterceptionId.".to_owned()))?;
        Ok(json!({}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Fetch/#method-fulfillRequest
    fn fetch_fulfill_request(&self, params: params::RawParams<'_>) -> Result<Value, DispatchError> {
        let params: params::FetchFulfillRequest = params.parse()?;
        let req_id = Self::parse_fetch_request_id(&params.request_id)?;
        let headers = params
            .response_headers
            .unwrap_or_default()
            .into_iter()
            .map(|h| (h.name, h.value))
            .collect();
        let body = match params.body {
            Some(b64) => BASE64_STANDARD
                .decode(b64)
                .map_err(|_| DispatchError::InvalidParams("body".to_owned()))?,
            None => Vec::new(),
        };
        let reason_phrase = params.response_phrase.unwrap_or_else(|| "OK".to_owned());
        self.automation
            .resolve_intercept(
                req_id,
                InterceptDecision::ProvideResponse {
                    status: params.response_code,
                    reason_phrase,
                    headers,
                    body,
                },
            )
            .map_err(|_| DispatchError::Failed("Invalid InterceptionId.".to_owned()))?;
        Ok(json!({}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Fetch/#method-failRequest
    fn fetch_fail_request(&self, params: params::RawParams<'_>) -> Result<Value, DispatchError> {
        let params: params::FetchFailRequest = params.parse()?;
        let req_id = Self::parse_fetch_request_id(&params.request_id)?;
        self.automation
            .resolve_intercept(req_id, InterceptDecision::FailRequest)
            .map_err(|_| DispatchError::Failed("Invalid InterceptionId.".to_owned()))?;
        Ok(json!({}))
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-compileScript
    async fn runtime_compile_script(
        &mut self,
        tab: &TabHandle,
        params: params::RawParams<'_>,
    ) -> Result<Value, DispatchError> {
        const MAX_COMPILED_SCRIPTS: usize = 256;
        let params: params::CompileScript = params.parse()?;
        let _ = params.execution_context_id;
        let source_url = params.source_url.unwrap_or_default();
        let check = format!(
            "(() => {{ try {{ new Function({}); return ''; }} catch (e) {{ return String(e && e.message ? e.message : e); }} }})()",
            json_string(&format!("{}\n", params.expression))
        );
        match tab.execute_browser_script(&check).await {
            Ok(RemoteValue::String(err)) if !err.is_empty() => {
                let exception_id = self.next_exception_id();
                Ok(json!({
                    "exceptionDetails": {
                        "exceptionId": exception_id,
                        "text": err,
                        "lineNumber": 0,
                        "columnNumber": 0,
                        "url": source_url,
                    }
                }))
            }
            Ok(_) => {
                if params.persist_script.unwrap_or(false) {
                    while self.compiled_script_order.len() >= MAX_COMPILED_SCRIPTS {
                        if let Some(oldest) = self.compiled_script_order.pop_front() {
                            self.compiled_scripts.remove(&oldest);
                        }
                    }
                    self.next_script = self.next_script.saturating_add(1);
                    let id = format!("script-{}", self.next_script);
                    self.compiled_scripts
                        .insert(id.clone(), (tab.id(), params.expression));
                    self.compiled_script_order.push_back(id.clone());
                    Ok(json!({ "scriptId": id }))
                } else {
                    Ok(json!({}))
                }
            }
            Err(err) => {
                let exception_id = self.next_exception_id();
                Ok(json!({
                    "exceptionDetails": {
                        "exceptionId": exception_id,
                        "text": err.to_string(),
                        "lineNumber": 0,
                        "columnNumber": 0,
                        "url": source_url,
                    }
                }))
            }
        }
    }

    fn resync_lifecycle_tabs(&mut self) {
        let Ok(live) = self.browser.tabs() else {
            return;
        };
        let live_set: HashSet<TabId> = live.iter().copied().collect();
        let stale: Vec<TabId> = self
            .auto_attached_tabs
            .iter()
            .copied()
            .filter(|id| !live_set.contains(id))
            .collect();
        for tab in stale {
            let messages = self.lifecycle_closed_messages(tab);
            self.events.extend(messages);
        }
        if self.auto_attach {
            for tab in live {
                if self.auto_attached_tabs.contains(&tab) {
                    continue;
                }
                if let Ok(handle) = self.browser.tab(tab) {
                    let user_context = handle.user_context().clone();
                    self.jobs
                        .push_back(EventJob::Lifecycle(BrowserLifecycleEvent::TabCreated {
                            tab,
                            user_context,
                            opener: None,
                        }));
                }
            }
        }
    }

    fn lifecycle_closed_messages(&mut self, tab: TabId) -> Vec<Value> {
        let mut messages = Vec::new();
        if self.auto_attach {
            let detached: Vec<String> = self
                .sessions
                .iter()
                .filter(|(_, target)| matches!(target, Target::Page(t) if t.id() == tab))
                .map(|(sid, _)| sid.clone())
                .collect();
            for session_id in detached {
                push_event(
                    &mut messages,
                    "Target.detachedFromTarget",
                    &json!({
                        "sessionId": session_id,
                        "targetId": tab.to_string(),
                    }),
                    self.auto_attach_reply_to.as_deref(),
                );
            }
        }
        if self.discover_targets {
            push_event(
                &mut messages,
                "Target.targetDestroyed",
                &json!({ "targetId": tab.to_string() }),
                self.discover_targets_reply_to.as_deref(),
            );
        }
        self.cleanup_tab_state(tab);
        messages
    }

    fn handle_network_event(&self, event: NetworkEvent) -> Vec<Value> {
        let mut messages = Vec::new();
        let timestamp = self.clock_origin.elapsed().as_secs_f64();
        match event {
            NetworkEvent::BeforeRequestSent { .. } => {
                self.push_before_request_sent(&mut messages, event, timestamp);
            }
            NetworkEvent::ResponseStarted { .. } => {
                self.push_response_started(&mut messages, event);
            }
            NetworkEvent::ResponseCompleted { .. } => {
                self.push_response_completed(&mut messages, event, timestamp);
            }
            NetworkEvent::FetchError {
                request_id,
                tab,
                is_navigation,
                resource_type,
                error_text,
                ..
            } => {
                if let Some(tab_id) = tab
                    && !is_navigation
                    && self.network_enabled.contains(&tab_id)
                {
                    let failed = json!({
                        "requestId": format!("net-{request_id}"),
                        "timestamp": timestamp,
                        "type": resource_type,
                        "errorText": error_text,
                    });
                    for sess in self.sessions_for_tab(tab_id) {
                        push_event(
                            &mut messages,
                            "Network.loadingFailed",
                            &failed,
                            sess.as_deref(),
                        );
                    }
                }
            }
        }
        messages
    }

    fn push_before_request_sent(
        &self,
        messages: &mut Vec<Value>,
        event: NetworkEvent,
        timestamp: f64,
    ) {
        let NetworkEvent::BeforeRequestSent {
            request_id,
            tab: Some(tab_id),
            frame,
            is_navigation,
            url,
            method,
            headers,
            resource_type,
            is_blocked,
            intercepts,
            ..
        } = event
        else {
            return;
        };
        let net_id = format!("net-{request_id}");
        let frame_id = cdp_frame_id(tab_id, frame);
        let header_map: serde_json::Map<String, Value> = headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let owned_fetch = is_blocked
            && self
                .fetch_intercepts
                .get(&tab_id)
                .is_some_and(|mine| intercepts.iter().any(|id| mine.contains(id)));
        let sessions = self.sessions_for_tab(tab_id);
        if owned_fetch {
            let params = json!({
                "requestId": net_id,
                "request": {
                    "url": url,
                    "method": method,
                    "headers": Value::Object(header_map.clone()),
                },
                "frameId": frame_id,
                "resourceType": resource_type,
            });
            for sess in &sessions {
                push_event(messages, "Fetch.requestPaused", &params, sess.as_deref());
            }
        }
        if !is_navigation && self.network_enabled.contains(&tab_id) {
            let params = json!({
                "requestId": net_id,
                "loaderId": self.current_loader(tab_id),
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": method,
                    "headers": Value::Object(header_map),
                },
                "timestamp": timestamp,
                "type": resource_type,
                "frameId": frame_id,
                "initiator": {"type": "other"},
            });
            for sess in &sessions {
                push_event(
                    messages,
                    "Network.requestWillBeSent",
                    &params,
                    sess.as_deref(),
                );
            }
        }
    }

    fn push_response_started(&self, messages: &mut Vec<Value>, event: NetworkEvent) {
        let NetworkEvent::ResponseStarted {
            request_id,
            tab: Some(tab_id),
            frame,
            url,
            method,
            request_headers,
            resource_type,
            status,
            status_text,
            headers,
            is_blocked,
            intercepts,
            ..
        } = event
        else {
            return;
        };
        let owned_fetch = is_blocked
            && self
                .fetch_intercepts
                .get(&tab_id)
                .is_some_and(|mine| intercepts.iter().any(|id| mine.contains(id)));
        if !owned_fetch {
            return;
        }
        let req_header_map: serde_json::Map<String, Value> = request_headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let resp_headers: Vec<Value> = headers
            .into_iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        let params = json!({
            "requestId": format!("net-{request_id}"),
            "request": {
                "url": url,
                "method": method,
                "headers": Value::Object(req_header_map),
            },
            "frameId": cdp_frame_id(tab_id, frame),
            "resourceType": resource_type,
            "responseStatusCode": status,
            "responseStatusText": status_text,
            "responseHeaders": resp_headers,
        });
        for sess in self.sessions_for_tab(tab_id) {
            push_event(messages, "Fetch.requestPaused", &params, sess.as_deref());
        }
    }

    fn push_response_completed(
        &self,
        messages: &mut Vec<Value>,
        event: NetworkEvent,
        timestamp: f64,
    ) {
        let NetworkEvent::ResponseCompleted {
            request_id,
            tab: Some(tab_id),
            frame,
            is_navigation,
            url,
            resource_type,
            status,
            status_text,
            headers,
            mime_type,
            from_cache,
            encoded_data_length,
            ..
        } = event
        else {
            return;
        };
        if is_navigation || !self.network_enabled.contains(&tab_id) {
            return;
        }
        let net_id = format!("net-{request_id}");
        let header_map: serde_json::Map<String, Value> = headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let received = json!({
            "requestId": net_id,
            "loaderId": self.current_loader(tab_id),
            "frameId": cdp_frame_id(tab_id, frame),
            "timestamp": timestamp,
            "type": resource_type,
            "response": {
                "url": url,
                "status": status,
                "statusText": status_text,
                "headers": Value::Object(header_map),
                "mimeType": mime_type,
                "connectionReused": false,
                "connectionId": 0,
                "fromDiskCache": from_cache,
                "fromPrefetchCache": false,
                "encodedDataLength": encoded_data_length,
            },
        });
        let finished = json!({
            "requestId": net_id,
            "timestamp": timestamp,
            "encodedDataLength": encoded_data_length,
        });
        for sess in self.sessions_for_tab(tab_id) {
            push_event(
                messages,
                "Network.responseReceived",
                &received,
                sess.as_deref(),
            );
            push_event(
                messages,
                "Network.loadingFinished",
                &finished,
                sess.as_deref(),
            );
        }
    }

    fn push_session_event(&mut self, session: Option<&str>, method: &str, params: &Value) {
        let mut message = json!({"method": method, "params": params});
        attach_session(&mut message, session);
        self.events.push(message);
    }

    fn resolve_runtime_target(
        &self,
        tab: &TabHandle,
        options: &params::RuntimeOptions,
    ) -> Result<(FrameId, Option<String>), DispatchError> {
        let mut frame = requested_frame(tab, options.frame_id.as_deref())?;
        let Some(id) = options.context_id.or(options.execution_context_id) else {
            return Ok((frame, None));
        };
        if let Some((_, context_frame, name)) = self
            .isolated_contexts
            .get(&id)
            .filter(|(owner, _, _)| *owner == tab.id())
        {
            return Ok((*context_frame, Some(name.clone())));
        }
        if let Some(((_, context_frame), _)) = self
            .frame_contexts
            .iter()
            .find(|((owner, _), context)| *owner == tab.id() && **context == id)
        {
            frame = *context_frame;
        }
        Ok((frame, None))
    }

    async fn dispatch_runtime(
        &mut self,
        source: RuntimeSource,
        options: params::RuntimeOptions,
        tab: &TabHandle,
        request_id: &Value,
        session: Option<&str>,
    ) -> Result<DispatchResult, DispatchError> {
        let (frame, context_world) = self.resolve_runtime_target(tab, &options)?;
        let return_by_value = options.return_by_value.unwrap_or(false);
        let await_promise = options.await_promise.unwrap_or(false);
        let object_group = options.object_group.as_deref().unwrap_or("");
        let allow_unsafe_eval = options.allow_unsafe_eval_blocked_by_csp.unwrap_or(true);
        let await_timeout = match options.timeout.filter(|millis| *millis > 0.0) {
            Some(millis) => Duration::try_from_secs_f64(millis / 1000.0)
                .map_err(|_| DispatchError::InvalidParams("timeout".to_owned()))?,
            None => AWAIT_PROMISE_TIMEOUT,
        };
        let isolated_world = context_world.or_else(|| runtime_source_world(&source));
        let script = runtime_source_expression(source);
        let target = RuntimeTarget {
            tab,
            frame,
            isolated_world: isolated_world.as_deref(),
            allow_unsafe_eval,
        };
        if return_by_value || await_promise {
            let evaluation = self.next_evaluation;
            self.next_evaluation = self.next_evaluation.saturating_add(1);
            let eval_id = json_string(&evaluation.to_string());
            let make = if return_by_value {
                "host.remoteObject(v, { __proto__: null, returnByValue: true })".to_owned()
            } else {
                format!(
                    "{{ __proto__: null, value: host.remoteObject(v, {{ __proto__: null, objectGroup: {} }}) }}",
                    json_string(object_group)
                )
            };
            match Self::schedule_runtime_slot(&target, &script, &make, &eval_id).await {
                Ok(RuntimeSchedule::Evaluation) => {}
                Ok(RuntimeSchedule::MissingHandle) => {
                    return Err(DispatchError::Failed(MISSING_HANDLE.to_owned()));
                }
                Err(reply) => return Ok(DispatchResult::Immediate(reply)),
            }
            match Self::try_read_runtime_slot(tab, frame, &eval_id).await {
                Ok(Some(parsed)) => {
                    return Ok(DispatchResult::Immediate(format_runtime_result(
                        &parsed,
                        return_by_value,
                    )));
                }
                Err(reply) => return Ok(DispatchResult::Immediate(reply)),
                Ok(None) => {}
            }
            let tab = tab.clone();
            let req_id = request_id.clone();
            let session = session.map(str::to_owned);
            self.defer(async move {
                let result =
                    match Self::wait_and_read_runtime_slot(&tab, frame, await_timeout, &eval_id)
                        .await
                    {
                        Ok(parsed) => format_runtime_result(&parsed, return_by_value),
                        Err(reply) => reply,
                    };
                let mut reply = json!({"id": req_id, "result": result});
                attach_session(&mut reply, session.as_deref());
                reply
            });
            return Ok(DispatchResult::Deferred);
        }
        Self::runtime_handle(&target, &script, object_group)
            .await
            .map(DispatchResult::Immediate)
    }

    async fn runtime_handle(
        target: &RuntimeTarget<'_>,
        script: &RuntimeScript,
        object_group: &str,
    ) -> Result<Value, DispatchError> {
        let handle_script = RUNTIME_HANDLE
            .replace("__MISSING__", &script.missing)
            .replace("__GROUP__", &json_string(object_group))
            .replace("__SOURCE__", &script.source);
        let value = match target.execute(&handle_script).await {
            Ok(value) => value,
            Err(reply) => return Ok(reply),
        };
        let RemoteValue::String(text) = value else {
            return Ok(exception_text_reply("unexpected script result"));
        };
        if text == "missing-handle" {
            return Err(DispatchError::Failed(MISSING_HANDLE.to_owned()));
        }
        match serde_json::from_str::<Value>(&text) {
            Ok(parsed) => Ok(json!({"result": parsed})),
            Err(_) => Ok(exception_text_reply("unexpected script result")),
        }
    }

    async fn schedule_runtime_slot(
        target: &RuntimeTarget<'_>,
        script: &RuntimeScript,
        make: &str,
        id: &str,
    ) -> Result<RuntimeSchedule, Value> {
        let schedule = RUNTIME_SCHEDULE
            .replace("__MISSING__", &script.missing)
            .replace("__ID__", id)
            .replace("__MAKE__", make)
            .replace("__SOURCE__", &script.source);
        match target.execute(&schedule).await? {
            RemoteValue::String(text) if text == "missing-handle" => {
                Ok(RuntimeSchedule::MissingHandle)
            }
            _ => Ok(RuntimeSchedule::Evaluation),
        }
    }

    async fn try_read_runtime_slot(
        tab: &TabHandle,
        frame: FrameId,
        id: &str,
    ) -> Result<Option<Value>, Value> {
        let read = RUNTIME_READ.replace("__ID__", id);
        let value = tab
            .execute_script(ExecuteScriptOptions {
                frame,
                source: browser::ScriptSource::Browser(&read),
                timeout: None,
            })
            .await
            .map_err(|error| exception_reply(&error))?;
        if let RemoteValue::String(text) = value
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
        {
            if parsed.get("pending").and_then(Value::as_bool) == Some(true) {
                return Ok(None);
            }
            if let Some(error) = parsed.get("error").and_then(Value::as_str) {
                return Err(exception_text_reply(error));
            }
            return Ok(Some(parsed));
        }
        Err(exception_text_reply("unexpected script result"))
    }

    async fn wait_and_read_runtime_slot(
        tab: &TabHandle,
        frame: FrameId,
        timeout: Duration,
        id: &str,
    ) -> Result<Value, Value> {
        let ready = format!("Boolean(host.__tbHasEvaluation({id}))");
        // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-callFunctionOn
        let mut events = tab.subscribe().ok();
        let run = tab.run_until_js_true(RunUntilJsTrueOptions {
            frame,
            source: browser::ScriptSource::Browser(&ready),
            timeout,
        });
        tokio::pin!(run);
        let settled = loop {
            tokio::select! {
                biased;
                result = &mut run => break result,
                event = next_tab_event(&mut events) => match event {
                    Some(TabEvent::Navigated) if frame == FrameId::MAIN => {
                        return Err(exception_text_reply("execution context was destroyed"));
                    }
                    Some(_) => {}
                    None => events = None,
                },
            }
        };
        match settled {
            Ok(true) => {}
            Ok(false) => {
                let _ = tab
                    .execute_script(ExecuteScriptOptions {
                        frame,
                        source: browser::ScriptSource::Browser(&format!(
                            "(() => {{ host.__tbTakeEvaluation({id}); }})()"
                        )),
                        timeout: None,
                    })
                    .await;
                return Err(exception_text_reply("awaitPromise timed out"));
            }
            Err(error) => return Err(exception_reply(&error)),
        }
        match Self::try_read_runtime_slot(tab, frame, id).await? {
            Some(parsed) => Ok(parsed),
            None => Err(exception_text_reply("unexpected script result")),
        }
    }

    fn subscribe_tab(
        &mut self,
        tab: &TabHandle,
        session: Option<&str>,
    ) -> Result<(), DispatchError> {
        if self
            .subscriptions
            .iter()
            .any(|item| item.tab.id() == tab.id() && item.session.as_deref() == session)
        {
            return Ok(());
        }
        let events = tab
            .subscribe()
            .map_err(|error| DispatchError::Failed(error.to_string()))?;
        self.subscriptions.push(TabSubscription {
            tab: tab.clone(),
            session: session.map(str::to_owned),
            events,
        });
        Ok(())
    }

    fn remove_subscriptions(&mut self, mut matches: impl FnMut(&TabSubscription) -> bool) {
        self.subscriptions
            .retain(|subscription| !matches(subscription));
    }

    fn unsubscribe_tab(&mut self, tab_id: TabId, session: Option<&str>) {
        self.remove_subscriptions(|s| s.tab.id() == tab_id && s.session.as_deref() == session);
    }

    fn stop_subscriptions(&mut self) {
        self.remove_subscriptions(|_| true);
    }

    fn unsubscribe_tab_id(&mut self, tab_id: TabId) {
        self.remove_subscriptions(|s| s.tab.id() == tab_id);
    }

    fn unsubscribe_session(&mut self, session: &str) {
        self.remove_subscriptions(|s| s.session.as_deref() == Some(session));
    }
}

enum Wake {
    Lifecycle(Result<BrowserLifecycleEvent, broadcast::error::RecvError>),
    Network(Result<NetworkEvent, broadcast::error::RecvError>),
    Prompt(Result<PromptEvent, broadcast::error::RecvError>),
    Subscription(TabHandle, Option<String>, TabEvent),
    Work(ResolvedWork),
    Deferred(usize, Value),
}

async fn recv_optional<T: Clone>(
    receiver: &mut Option<broadcast::Receiver<T>>,
) -> Result<T, broadcast::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_subscription(
    subscriptions: &mut Vec<TabSubscription>,
) -> (TabHandle, Option<String>, TabEvent) {
    poll_fn(|cx| {
        let mut ended = Vec::new();
        let mut ready = None;
        for (index, subscription) in subscriptions.iter_mut().enumerate() {
            match subscription.events.poll_recv(cx) {
                Poll::Ready(Some(event)) => {
                    ready = Some((
                        subscription.tab.clone(),
                        subscription.session.clone(),
                        event,
                    ));
                    break;
                }
                Poll::Ready(None) => ended.push(index),
                Poll::Pending => {}
            }
        }
        for index in ended.into_iter().rev() {
            subscriptions.remove(index);
        }
        match ready {
            Some(ready) => Poll::Ready(ready),
            None => Poll::Pending,
        }
    })
    .await
}

async fn next_work(slot: &mut Option<Box<PendingEvent>>) -> ResolvedWork {
    poll_fn(|cx| {
        let Some(pending) = slot.take() else {
            return Poll::Pending;
        };
        match pending.poll(cx) {
            WorkState::Ready(work) => Poll::Ready(work),
            WorkState::Pending(pending) => {
                *slot = Some(pending);
                Poll::Pending
            }
        }
    })
    .await
}

async fn next_deferred(deferred: &mut [BoxFuture<'static, Value>]) -> (usize, Value) {
    poll_fn(|cx| {
        for (index, reply) in deferred.iter_mut().enumerate() {
            if let Poll::Ready(reply) = reply.as_mut().poll(cx) {
                return Poll::Ready((index, reply));
            }
        }
        Poll::Pending
    })
    .await
}

fn runtime_source_world(source: &RuntimeSource) -> Option<String> {
    match source {
        RuntimeSource::Evaluate { .. } => None,
        RuntimeSource::CallFunctionOn { object_id, .. } => object_id
            .as_deref()
            .and_then(dispatch::isolated_world_of_handle)
            .map(str::to_owned),
    }
}

fn runtime_source_expression(source: RuntimeSource) -> RuntimeScript {
    match source {
        RuntimeSource::Evaluate { expression } => RuntimeScript {
            source: format!("host.evaluatePage({})", json_string(&expression)),
            missing: "false".to_owned(),
        },
        RuntimeSource::CallFunctionOn {
            declaration,
            object_id,
            arguments,
        } => {
            let missing = missing_handles_expression(object_id.as_deref(), &arguments);
            let receiver = object_id.map_or_else(
                || "undefined".to_owned(),
                |id| format!("host.__tb_handles[{}]", json_string(&id)),
            );
            RuntimeScript {
                source: format!(
                    "host.apply(host.evaluatePage({}), {receiver}, {})",
                    json_string(&format!("({declaration})")),
                    arguments_expression(&arguments)
                ),
                missing,
            }
        }
    }
}

async fn set_extra_http_headers(
    tab: &TabHandle,
    params: params::RawParams<'_>,
) -> Result<Value, DispatchError> {
    let params: params::SetExtraHttpHeaders = params.parse()?;
    let mut headers = Vec::with_capacity(params.headers.len());
    for (name, value) in params.headers {
        let Some(text) = value.as_str() else {
            return Err(DispatchError::InvalidParams("headers".to_owned()));
        };
        headers.push((name, text.to_owned()));
    }
    tab.set_extra_headers(headers)
        .await
        .map_err(|error| DispatchError::InvalidParams(error.to_string()))?;
    Ok(json!({}))
}

async fn next_tab_event(receiver: &mut Option<mpsc::Receiver<TabEvent>>) -> Option<TabEvent> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn target_user_context(target: &Target) -> UserContextId {
    match target {
        Target::Page(tab) => tab.user_context().clone(),
        Target::Browser => UserContextId::default_context(),
    }
}

fn push_frame_attached(
    messages: &mut Vec<Value>,
    tab_id: TabId,
    frame: FrameId,
    parent: FrameId,
    sess: Option<&str>,
) {
    push_event(
        messages,
        "Page.frameAttached",
        &json!({
            "frameId": cdp_frame_id(tab_id, frame),
            "parentFrameId": cdp_frame_id(tab_id, parent),
        }),
        sess,
    );
}

fn push_frame_navigated(
    messages: &mut Vec<Value>,
    tab_id: TabId,
    frame: FrameId,
    parent: FrameId,
    url: &str,
    sess: Option<&str>,
) {
    push_event(
        messages,
        "Page.frameNavigated",
        &json!({
            "frame": {
                "id": cdp_frame_id(tab_id, frame),
                "parentId": cdp_frame_id(tab_id, parent),
                "loaderId": "",
                "url": url,
                "securityOrigin": url_security_origin(url),
                "mimeType": "text/html",
            }
        }),
        sess,
    );
}

fn push_frame_detached(
    messages: &mut Vec<Value>,
    tab_id: TabId,
    frame: FrameId,
    sess: Option<&str>,
) {
    push_event(
        messages,
        "Page.frameDetached",
        &json!({
            "frameId": cdp_frame_id(tab_id, frame),
            "reason": "remove",
        }),
        sess,
    );
}

async fn set_document_content(
    tab: &TabHandle,
    params: params::RawParams<'_>,
) -> Result<Value, DispatchError> {
    let params: params::SetDocumentContent = params.parse()?;
    let frame = requested_frame(tab, Some(params.frame_id.as_str()))?;
    if frame == FrameId::MAIN {
        tab.load_html(&params.html)
            .await
            .map_err(|err| DispatchError::Failed(err.to_string()))?;
    } else {
        let script = format!(
            "(() => {{ document.open(); document.write({}); document.close(); }})()",
            json_string(&params.html)
        );
        tab.execute_script(ExecuteScriptOptions {
            frame,
            source: browser::ScriptSource::Browser(&script),
            timeout: None,
        })
        .await
        .map_err(|err| DispatchError::Failed(err.to_string()))?;
    }
    Ok(json!({}))
}

struct NavigationResponse {
    status: u16,
    status_text: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum StorageCookieOp {
    Get,
    Set,
    Clear,
}

fn push_target_crashed(messages: &mut Vec<Value>, tab_id: TabId, session: Option<&str>) {
    // https://chromedevtools.github.io/devtools-protocol/tot/Inspector/#event-targetCrashed
    push_event(messages, "Inspector.targetCrashed", &json!({}), session);
    // https://chromedevtools.github.io/devtools-protocol/tot/Target/#event-targetCrashed
    push_event(
        messages,
        "Target.targetCrashed",
        &json!({
            "targetId": tab_id.to_string(),
            "status": "crashed",
            "errorCode": 1,
        }),
        None,
    );
}

fn push_event(messages: &mut Vec<Value>, method: &str, params: &Value, session: Option<&str>) {
    let mut message = json!({"method": method, "params": params});
    attach_session(&mut message, session);
    messages.push(message);
}

fn format_runtime_result(parsed: &Value, return_by_value: bool) -> Value {
    if return_by_value {
        json!({"result": parsed})
    } else {
        json!({"result": parsed.get("value").cloned().unwrap_or(Value::Null)})
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use browser::{Browser, BrowserOptions, ProfilePersistence};

    use super::*;
    use crate::core::files::FileReadError;

    static TEST_DIR: AtomicU64 = AtomicU64::new(1);

    struct NoFiles;

    impl FileReader for NoFiles {
        fn read_files(
            &self,
            _paths: Vec<String>,
        ) -> BoxFuture<'_, Result<Vec<Value>, FileReadError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn test_browser() -> (Browser, std::path::PathBuf) {
        let data_home = std::env::temp_dir().join(format!(
            "tinybrowser-cdp-test-{}-{}",
            std::process::id(),
            TEST_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let browser = Browser::new(BrowserOptions {
            persistence: ProfilePersistence::File {
                data_home: Some(data_home.clone()),
            },
            ..BrowserOptions::default()
        })
        .expect("test browser");
        (browser, data_home)
    }

    fn test_session(browser: &Browser) -> Session {
        Session::new(browser.handle().clone(), None, Arc::new(NoFiles))
    }

    fn reply(session: &mut Session) -> Value {
        let outbound = session.take_outbound();
        assert_eq!(outbound.len(), 1, "{outbound:?}");
        serde_json::from_str(&outbound[0]).expect("json reply")
    }

    #[test]
    fn missing_handles_are_checked_before_evaluation() {
        let arguments: Vec<params::CallArgument> = serde_json::from_value(json!([
            {"objectId": "h2"},
            {"value": 1},
            {},
        ]))
        .expect("arguments");
        assert_eq!(
            missing_handles_expression(Some("h1"), &arguments),
            r#"host.__tb_handles["h1"] === undefined || host.__tb_handles["h2"] === undefined"#
        );
        assert_eq!(missing_handles_expression(None, &[]), "false");
    }

    #[tokio::test]
    async fn unknown_method_reports_exact_method_not_found() {
        let (browser, data_home) = test_browser();
        let mut session = test_session(&browser);

        let flow = session
            .handle(r#"{"id":7,"method":"Foo.bar","params":{}}"#)
            .await;

        assert_eq!(flow, Flow::Continue);
        assert_eq!(
            reply(&mut session),
            json!({
                "id": 7,
                "error": {"code": -32601, "message": "'Foo.bar' wasn't found"},
            })
        );

        browser.close().await.expect("close");
        let _ = std::fs::remove_dir_all(data_home);
    }

    #[tokio::test]
    async fn page_params_are_parsed_at_the_boundary() {
        let (browser, data_home) = test_browser();
        let mut session = test_session(&browser);
        let tab = browser.handle().create_tab().await.expect("tab");
        let session_id = session.mint(Target::Page(tab));

        let default_media = json!({
            "id": 1,
            "method": "Emulation.setEmulatedMedia",
            "params": {
                "media": "",
                "features": [
                    {"name": "prefers-color-scheme", "value": ""},
                    {"name": "prefers-reduced-motion", "value": ""},
                ],
            },
            "sessionId": session_id,
        });
        session.handle(&default_media.to_string()).await;
        assert_eq!(reply(&mut session)["result"], json!({}));

        let print_media = json!({
            "id": 2,
            "method": "Emulation.setEmulatedMedia",
            "params": {"media": "print"},
            "sessionId": session_id,
        });
        session.handle(&print_media.to_string()).await;
        assert_eq!(reply(&mut session)["error"]["code"], json!(-32601));

        let cache_disabled = json!({
            "id": 3,
            "method": "Network.setCacheDisabled",
            "params": {"cacheDisabled": true},
            "sessionId": session_id,
        });
        session.handle(&cache_disabled.to_string()).await;
        assert_eq!(reply(&mut session)["result"], json!({}));

        let cache_enabled = json!({
            "id": 4,
            "method": "Network.setCacheDisabled",
            "params": {"cacheDisabled": false},
            "sessionId": session_id,
        });
        session.handle(&cache_enabled.to_string()).await;
        assert_eq!(reply(&mut session)["result"], json!({}));

        let clear_cache = json!({
            "id": 5,
            "method": "Network.clearBrowserCache",
            "params": {},
            "sessionId": session_id,
        });
        session.handle(&clear_cache.to_string()).await;
        assert_eq!(reply(&mut session)["result"], json!({}));

        let get_properties = json!({
            "id": 6,
            "method": "Runtime.getProperties",
            "params": {"ownProperties": true},
            "sessionId": session_id,
        });
        session.handle(&get_properties.to_string()).await;
        let reply = reply(&mut session);
        assert_eq!(reply["error"]["code"], json!(-32602));
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Invalid params")),
            "{reply}"
        );

        browser.close().await.expect("close");
        let _ = std::fs::remove_dir_all(data_home);
    }

    #[tokio::test]
    async fn browser_close_returns_the_close_flow_after_its_reply() {
        let (browser, data_home) = test_browser();
        let mut session = test_session(&browser);

        let flow = session
            .handle(r#"{"id":9,"method":"Browser.close","params":{}}"#)
            .await;

        assert_eq!(flow, Flow::CloseBrowser);
        assert_eq!(reply(&mut session), json!({"id": 9, "result": {}}));
        let _ = std::fs::remove_dir_all(data_home);
    }
}
