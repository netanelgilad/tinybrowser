use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use renderer::{DialCancellation, DialCompletion, DialFailure, DialRequest, Stop};
use tokio::sync::{Notify, watch};

use crate::carrier::{FRAME_CAPACITY, RendererCarrier, RendererLink};
use crate::exchange::{self, Frame, Queue, RequestId};
use crate::prompt::PromptHandler;
use crate::renderer_session::{HostClient, Session, SyncServiceHost};
use crate::wire::{
    BrowserCall, FromRenderer, NetworkCall, RendererAssignmentId, RendererNotice, ServiceCall,
    ServiceReply, ToRenderer,
};

// https://html.spec.whatwg.org/multipage/webappapis.html#integration-with-the-javascript-agent-cluster-construct — embedded sessions share one agent cluster and event loop, so the cap is fixed rather than memory-derived.
const EMBEDDED_RENDERER_LIMIT: usize = 8;

// https://html.spec.whatwg.org/multipage/browsers.html#top-level-browsing-context — a page runs the same Rust DOM and layout code on an embedded renderer thread as in the renderer process, whose main thread gets the platform default stack, so this thread reserves the same amount: deep document walks and serializations recurse past a smaller one.
#[cfg(not(target_family = "wasm"))]
const EMBEDDED_RENDERER_STACK_BYTES: usize = 8 * 1024 * 1024;

pub struct EmbeddedCarrier {
    prompt_handler: Option<Arc<PromptHandler>>,
    turn_budget: std::time::Duration,
}

impl Default for EmbeddedCarrier {
    fn default() -> Self {
        Self::new()
    }
}

impl EmbeddedCarrier {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prompt_handler: None,
            turn_budget: renderer::TURN_SCRIPT_BUDGET,
        }
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — a host that drives the clock must regain control between page turns.
    #[must_use]
    pub const fn with_turn_budget(mut self, turn_budget: std::time::Duration) -> Self {
        self.turn_budget = turn_budget;
        self
    }

    // https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#simple-dialogs
    #[must_use]
    pub fn with_prompt_handler(mut self, handler: Arc<PromptHandler>) -> Self {
        self.prompt_handler = Some(handler);
        self
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RendererCarrier for EmbeddedCarrier {
    fn renderer_limit(&self) -> usize {
        EMBEDDED_RENDERER_LIMIT
    }

    fn prompt_handler(&self) -> Option<Arc<PromptHandler>> {
        self.prompt_handler.clone()
    }

    fn spawn(
        &self,
        kill: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = io::Result<RendererLink>> + Send + '_>> {
        let turn_budget = self.turn_budget;
        Box::pin(async move {
            let (to_renderer, to_renderer_rx) = exchange::pair(FRAME_CAPACITY, FRAME_CAPACITY);
            let (from_renderer_tx, from_renderer) = exchange::pair(FRAME_CAPACITY, FRAME_CAPACITY);
            let (broken, broken_rx) = watch::channel(false);
            let (services, services_rx) = tokio::sync::oneshot::channel();
            let stop = Arc::new(Stop::new());
            // https://fetch.spec.whatwg.org/#concept-stream — a renderer reads a body synchronously, so native gives it its own thread while the browser keeps streaming.
            #[cfg(target_family = "wasm")]
            let task = rt::spawn_local(
                Drive {
                    inbox: to_renderer_rx,
                    from_renderer: from_renderer_tx,
                    services: services_rx,
                    stop,
                    wake: Arc::new(Notify::new()),
                    kill,
                    broken,
                    turn_budget,
                }
                .run(),
            );
            #[cfg(not(target_family = "wasm"))]
            let task = {
                let (exited, exit) = tokio::sync::oneshot::channel();
                std::thread::Builder::new()
                    .name("tinybrowser-renderer".to_owned())
                    .stack_size(EMBEDDED_RENDERER_STACK_BYTES)
                    .spawn(move || {
                        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            let _ = broken.send(true);
                            let _ = exited.send(());
                            return;
                        };
                        let local = tokio::task::LocalSet::new();
                        runtime.block_on(
                            local.run_until(
                                Drive {
                                    inbox: to_renderer_rx,
                                    from_renderer: from_renderer_tx,
                                    services: services_rx,
                                    stop,
                                    wake: Arc::new(Notify::new()),
                                    kill,
                                    broken,
                                    turn_budget,
                                }
                                .run(),
                            ),
                        );
                        let _ = exited.send(());
                    })
                    .map_err(io::Error::other)?;
                rt::spawn(async move {
                    let _ = exit.await;
                })
            };
            Ok(RendererLink {
                to_renderer,
                from_renderer,
                broken: broken_rx,
                tasks: vec![task],
                services: Some(services),
            })
        })
    }
}

struct EmbeddedClient {
    inner: Arc<ClientInner>,
}

type Pending = Box<dyn FnOnce(Result<ServiceReply, exchange::Error>) + Send + 'static>;

struct ClientInner {
    from_renderer: exchange::Sender<FromRenderer>,
    services: Arc<dyn SyncServiceHost>,
    pending: Mutex<HashMap<RequestId, Pending>>,
    next: AtomicU64,
}

impl ClientInner {
    fn deliver(&self, id: RequestId, body: ServiceReply) {
        if let Some(callback) = lock(&self.pending).remove(&id) {
            callback(Ok(body));
        }
    }

    fn close(&self) {
        let waiting: Vec<Pending> = lock(&self.pending)
            .drain()
            .map(|(_, callback)| callback)
            .collect();
        for callback in waiting {
            callback(Err(exchange::Error::Closed));
        }
    }

    fn send_with(
        &self,
        assignment: RendererAssignmentId,
        call: ServiceCall,
        callback: Pending,
    ) -> Option<RequestId> {
        let id = RequestId::new(self.next.fetch_add(1, Ordering::Relaxed));
        lock(&self.pending).insert(id, callback);
        if self
            .from_renderer
            .try_send(Frame::Call {
                id,
                body: BrowserCall { assignment, call },
            })
            .is_err()
        {
            if let Some(callback) = lock(&self.pending).remove(&id) {
                callback(Err(exchange::Error::Closed));
            }
            return None;
        }
        Some(id)
    }
}

impl HostClient for EmbeddedClient {
    fn call(&self, assignment: RendererAssignmentId, call: ServiceCall) -> Option<ServiceReply> {
        self.inner.services.call(assignment, call)
    }

    fn clock(&self) -> net::Clock {
        self.inner.services.clock()
    }

    fn start_dial(
        &self,
        assignment: RendererAssignmentId,
        request: DialRequest,
        completion: DialCompletion,
    ) -> DialCancellation {
        let id = self.inner.send_with(
            assignment,
            ServiceCall::Network(NetworkCall::Dial(Box::new(request))),
            Box::new(move |reply| match reply {
                Ok(ServiceReply::Dial(outcome)) => completion(*outcome),
                Ok(_) | Err(_) => completion(Err(DialFailure::Connect)),
            }),
        );
        let inner = Arc::clone(&self.inner);
        Box::new(move || {
            if let Some(id) = id {
                let _sent = inner.send_with(
                    assignment,
                    ServiceCall::Network(NetworkCall::CancelDial { id }),
                    Box::new(|_| {}),
                );
            }
        })
    }

    // https://fetch.spec.whatwg.org/#synchronous-flag — the renderer session and the host share this thread, so a blocking dial can never be settled by the same thread; fail it now instead of waiting out the deadline.
    fn dial_blocking(
        &self,
        _assignment: RendererAssignmentId,
        _request: DialRequest,
        _timeout: std::time::Duration,
    ) -> Result<renderer::DialOutcome, DialFailure> {
        Err(DialFailure::Connect)
    }
}

struct Drive {
    inbox: exchange::Receiver<ToRenderer>,
    from_renderer: exchange::Sender<FromRenderer>,
    services: tokio::sync::oneshot::Receiver<Arc<dyn SyncServiceHost>>,
    stop: Arc<Stop>,
    wake: Arc<Notify>,
    kill: watch::Receiver<bool>,
    broken: watch::Sender<bool>,
    turn_budget: std::time::Duration,
}

impl Drive {
    async fn run(self) {
        let Self {
            inbox,
            from_renderer,
            services,
            stop,
            wake,
            mut kill,
            broken,
            turn_budget,
        } = self;
        let mut inbox = inbox;
        let Ok(services) = services.await else {
            let _ = broken.send(true);
            return;
        };
        let client = Arc::new(EmbeddedClient {
            inner: Arc::new(ClientInner {
                from_renderer: from_renderer.clone(),
                services,
                pending: Mutex::new(HashMap::new()),
                next: AtomicU64::new(1),
            }),
        });
        let mut session = Session::new(
            Arc::clone(&stop),
            Arc::clone(&wake),
            Arc::clone(&client) as Arc<dyn HostClient>,
        )
        .with_turn_budget(turn_budget);
        let mut out = |message| from_renderer.try_send(message).is_ok();
        let _ready = from_renderer.try_send(Frame::Notify(RendererNotice::Ready));
        // https://w3c.github.io/hr-time/#dfn-monotonic-clock
        let manual = client.clock().is_manual();
        loop {
            if stop.is_set() || *kill.borrow() {
                stop.request();
                break;
            }
            // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — host commands and service replies are queued tasks; drain every ready one before running a page turn, so a page with continuous work cannot delay a command by a turn.
            let mut alive = true;
            while alive {
                match poll_frame(&mut inbox, &mut kill).await {
                    Polled::Frame(Some(frame)) => {
                        alive = route(frame, &mut session, &client, &mut out);
                    }
                    Polled::Frame(None) | Polled::Killed => alive = false,
                    Polled::Empty => break,
                }
            }
            if !alive {
                stop.request();
                break;
            }
            let pumped = session.pump(
                Instant::now(),
                &mut out,
                from_renderer.room(Queue::Data) > 1,
            );
            if pumped.failed {
                stop.request();
                break;
            }
            if pumped.ran {
                // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — a busy page must yield between slices so timers, host commands and the clock driver run.
                tokio::task::yield_now().await;
                continue;
            }
            let deadline = pumped.next_deadline;
            let alive = tokio::select! {
                biased;
                () = wait_signal(&mut kill) => false,
                received = inbox.recv() => match received {
                    Some(frame) => route(frame, &mut session, &client, &mut out),
                    None => false,
                },
                () = wake.notified() => true,
                () = wait_for_deadline(deadline, manual) => true,
            };
            if !alive {
                stop.request();
                break;
            }
        }
        session.shutdown();
        client.inner.close();
        let _ = broken.send(true);
    }
}

fn route(
    frame: ToRenderer,
    session: &mut Session,
    client: &EmbeddedClient,
    out: &mut impl FnMut(FromRenderer) -> bool,
) -> bool {
    match frame {
        Frame::Reply { id, body } => {
            client.inner.deliver(id, body);
            true
        }
        other => session.handle(Some(other), out),
    }
}

enum Polled {
    Frame(Option<ToRenderer>),
    Empty,
    Killed,
}

async fn poll_frame(
    inbox: &mut exchange::Receiver<ToRenderer>,
    kill: &mut watch::Receiver<bool>,
) -> Polled {
    tokio::select! {
        biased;
        () = wait_signal(kill) => Polled::Killed,
        received = inbox.recv() => Polled::Frame(received),
        () = std::future::ready(()) => Polled::Empty,
    }
}

async fn wait_signal(signal: &mut watch::Receiver<bool>) {
    loop {
        if *signal.borrow_and_update() {
            return;
        }
        if signal.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_for_deadline(deadline: Option<Instant>, manual: bool) {
    if manual {
        // https://w3c.github.io/hr-time/#dfn-monotonic-clock — only the manual clock's driver moves virtual time, so sleeping on it would wait out the wall clock.
        std::future::pending::<()>().await;
        return;
    }
    match deadline {
        Some(deadline) => rt::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use renderer::{FrameId, RemoteValue, ScriptSource};
    use tokio::sync::watch;
    use tokio::task::LocalSet;

    use super::EmbeddedCarrier;
    use crate::actor::{ExecuteScriptOptions, RunUntilJsTrueOptions};
    use crate::browser::{Browser, BrowserOptions};
    use crate::carrier::{RendererCarrier, RendererLink};
    use crate::exchange::{Frame, RequestId};
    use crate::network::TransportFactory;
    use crate::profile::{Profile, ProfilePersistence};
    use crate::prompt::{PromptHandler, PromptRequest};
    use crate::renderer_session::SyncServiceHost;
    use crate::wire::{
        Command, RendererAssignmentId, RendererCall, ServiceCall, ServiceReply, ToRenderer,
    };

    const FALLBACK_FONT: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../renderer/assets/fallback-sans.woff2"
    ));

    fn transport() -> TransportFactory {
        Arc::new(|_options: &net::AgentOptions| Arc::new(TestTransport) as Arc<dyn net::Transport>)
    }

    fn open(carrier: Arc<dyn RendererCarrier>) -> Browser {
        Browser::new(BrowserOptions {
            profile: Profile::default(),
            persistence: ProfilePersistence::Memory,
            network: net::AgentOptions::default(),
            transport: transport(),
            carrier,
        })
        .expect("browser opens")
    }

    struct TestTransport;

    impl net::Transport for TestTransport {
        fn exchange(
            &self,
            request: net::WireRequest,
            _budget: net::HopBudget,
        ) -> Pin<Box<dyn Future<Output = Result<net::WireResponse, net::NetError>> + Send + '_>>
        {
            Box::pin(async move {
                let body = match request.url.path() {
                    "/a" => "<!doctype html><title>a</title>",
                    "/b" => "<!doctype html><title>b</title>",
                    _ => "<!doctype html><title>test</title>",
                };
                let mut headers = net::HeaderMap::new();
                headers
                    .insert("content-type", "text/html; charset=utf-8")
                    .expect("a valid content type");
                Ok(net::WireResponse {
                    status: 200,
                    headers,
                    body: net::buffered_body(bytes::Bytes::from_static(body.as_bytes())),
                    http2: false,
                })
            })
        }
    }

    fn page(source: &str) -> ExecuteScriptOptions<'_> {
        ExecuteScriptOptions {
            frame: FrameId::MAIN,
            source: ScriptSource::Page(source),
            timeout: None,
        }
    }

    fn string(value: RemoteValue) -> String {
        match value {
            RemoteValue::String(text) => text,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    struct NullServices;

    impl SyncServiceHost for NullServices {
        fn call(
            &self,
            _assignment: RendererAssignmentId,
            _call: ServiceCall,
        ) -> Option<ServiceReply> {
            None
        }

        fn clock(&self) -> net::Clock {
            net::Clock::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn embedded_carrier_answers_synchronous_host_calls_on_one_thread() {
        let local = LocalSet::new();
        let _entered = local.enter();
        let completed = rt::timeout(
            Duration::from_secs(30),
            local.run_until(async {
                    let transport: TransportFactory = Arc::new(
                        |_options: &net::AgentOptions| Arc::new(TestTransport) as Arc<dyn net::Transport>,
                    );
                    let browser = Browser::new(BrowserOptions {
                        profile: Profile::default(),
                        persistence: ProfilePersistence::Memory,
                        network: net::AgentOptions::default(),
                        transport,
                        carrier: Arc::new(EmbeddedCarrier::new()),
                    })
                    .expect("browser opens");
                    let handle = browser.handle();
                    let first = handle.create_tab().await.expect("first tab");
                    first.goto("https://example.test/a").await.expect("first page");
                    let second = handle.create_tab().await.expect("second tab");
                    second.goto("https://example.test/b").await.expect("second page");

                    second
                        .execute_script(page(
                            "window.received = null; new BroadcastChannel('sync').onmessage = (event) => { window.received = event.data; };",
                        ))
                        .await
                        .expect("listener installs");
                    first
                        .execute_script(page(
                            "localStorage.setItem('key', 'value'); document.cookie = 'session=abc; path=/'; new BroadcastChannel('sync').postMessage('hello');",
                        ))
                        .await
                        .expect("synchronous writes complete");

                    let stored = first
                        .execute_script(page("localStorage.getItem('key')"))
                        .await
                        .expect("localStorage read");
                    assert_eq!(string(stored), "value");
                    let cookie = first
                        .execute_script(page("document.cookie"))
                        .await
                        .expect("cookie read");
                    assert!(
                        string(cookie).contains("session=abc"),
                        "the engine reads its own cookie back"
                    );

                    let received = second
                        .run_until_js_true(RunUntilJsTrueOptions {
                            frame: FrameId::MAIN,
                            source: ScriptSource::Page("window.received === 'hello'"),
                            timeout: Duration::from_secs(10),
                        })
                        .await
                        .expect("broadcast arrives");
                    assert!(
                        received,
                        "the second tab receives the BroadcastChannel message"
                    );
                    let value = second
                        .execute_script(page("window.received"))
                        .await
                        .expect("broadcast read");
                    assert_eq!(string(value), "hello");

                    let sync = first
                        .execute_script(page(
                            "(() => { const xhr = new XMLHttpRequest(); xhr.open('GET', 'https://example.test/missing', false); try { xhr.send(); return 'ok'; } catch (error) { return error.name; } })()",
                        ))
                        .await
                        .expect("sync XHR returns");
                    assert_eq!(
                        string(sync),
                        "NetworkError",
                        "a synchronous XHR fails instead of blocking the shared thread"
                    );

                    browser.close().await.expect("browser closes");
                }),
        )
        .await;
        assert!(
            completed.is_ok(),
            "the embedded carrier deadlocked a synchronous service call"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kill_breaks_the_embedded_session_and_fails_requests() {
        let local = LocalSet::new();
        let _entered = local.enter();
        let completed = rt::timeout(
            Duration::from_secs(10),
            local.run_until(async {
                let (kill, kill_rx) = watch::channel(false);
                let carrier = EmbeddedCarrier::new();
                let RendererLink {
                    to_renderer,
                    mut from_renderer,
                    mut broken,
                    tasks,
                    services,
                } = carrier.spawn(kill_rx).await.expect("spawn");
                let installed = services
                    .expect("embedded carriers install services")
                    .send(Arc::new(NullServices));
                assert!(installed.is_ok(), "the session accepts services");
                let _sent = kill.send(true);
                for task in tasks {
                    task.await.expect("the session stops on kill");
                }
                while from_renderer.recv().await.is_some() {}
                let request: ToRenderer = Frame::Call {
                    id: RequestId::new(1),
                    body: RendererCall::Command {
                        assignment: RendererAssignmentId::new(1),
                        command: Command::ContentSize {
                            frame: FrameId::MAIN,
                        },
                    },
                };
                assert!(
                    to_renderer.try_send(request).is_err(),
                    "a killed session cannot accept requests"
                );
                loop {
                    if *broken.borrow_and_update() {
                        break;
                    }
                    if broken.changed().await.is_err() {
                        break;
                    }
                }
                assert!(
                    *broken.borrow_and_update(),
                    "the killed session reports itself broken"
                );
            }),
        )
        .await;
        assert!(completed.is_ok(), "kill did not stop the embedded session");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evaluate_returns_the_javascript_string_coercion() {
        let local = LocalSet::new();
        let _entered = local.enter();
        let completed = rt::timeout(
            Duration::from_secs(60),
            local.run_until(async {
                let browser = open(Arc::new(EmbeddedCarrier::new()));
                let tab = browser.handle().create_tab().await.expect("tab");
                tab.goto("https://example.test/a")
                    .await
                    .expect("first page");

                let cases = [
                    ("null", ""),
                    ("undefined", ""),
                    ("[1, 2]", "1,2"),
                    ("({ a: 1 })", "[object Object]"),
                    ("1e21", "1e+21"),
                ];
                for (source, expected) in cases {
                    assert_eq!(
                        tab.evaluate(source).await.expect(source),
                        expected,
                        "{source} coerces with ToString"
                    );
                }
                assert_eq!(
                    tab.evaluate_in(FrameId::MAIN, "document.title")
                        .await
                        .expect("title"),
                    "a",
                    "evaluate-in reads the requested frame"
                );

                browser.close().await.expect("browser closes");
            }),
        )
        .await;
        assert!(
            completed.is_ok(),
            "evaluate did not answer through the embedded carrier"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn embedded_render_document_generation_and_fonts() {
        let local = LocalSet::new();
        let _entered = local.enter();
        let completed = rt::timeout(
            Duration::from_secs(60),
            local.run_until(async {
                let browser = open(Arc::new(EmbeddedCarrier::new()));
                let handle = browser.handle();
                let tab = handle.create_tab().await.expect("tab");
                tab.goto("https://example.test/a")
                    .await
                    .expect("first page");
                let first = tab
                    .document_generation(FrameId::MAIN)
                    .await
                    .expect("first generation");
                tab.set_viewport(renderer::Viewport::new(
                    64,
                    48,
                    renderer::DeviceScaleFactor::DEFAULT,
                ))
                .await
                .expect("viewport");
                let frame = tab.render().await.expect("render");
                assert_eq!(frame.width, 64, "render uses the tab viewport width");
                assert_eq!(frame.height, 48, "render uses the tab viewport height");
                assert_eq!(
                    frame.pixels.len(),
                    64 * 48 * 4,
                    "one tightly packed RGBA pixel per device pixel"
                );
                assert!(
                    frame.pixels.iter().any(|pixel| *pixel != 0),
                    "the rendered frame has painted pixels"
                );

                tab.set_viewport(renderer::Viewport::new(
                    2100,
                    2000,
                    renderer::DeviceScaleFactor::DEFAULT,
                ))
                .await
                .expect("large viewport");
                let large = tab.render().await.expect("streamed render");
                assert_eq!(
                    large.pixels.len(),
                    2100 * 2000 * 4,
                    "a frame past the control-frame cap streams every pixel"
                );

                tab.goto("https://example.test/b")
                    .await
                    .expect("second page");
                let second = tab
                    .document_generation(FrameId::MAIN)
                    .await
                    .expect("second generation");
                assert!(
                    second > first,
                    "a new document advances the generation: {first} -> {second}"
                );

                handle
                    .register_font(FALLBACK_FONT.to_vec())
                    .expect("the browser registers a fallback font");
                browser.close().await.expect("browser closes");
            }),
        )
        .await;
        assert!(
            completed.is_ok(),
            "the embedded carrier failed render, document generation, or font registration"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn embedded_prompt_handler_answers_synchronously() {
        let local = LocalSet::new();
        let _entered = local.enter();
        let completed = rt::timeout(
            Duration::from_secs(30),
            local.run_until(async {
                let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
                let handler: Arc<PromptHandler> = {
                    let seen = Arc::clone(&seen);
                    Arc::new(move |request: PromptRequest| {
                        let answer = match request.kind {
                            renderer::PromptKind::Prompt => renderer::PromptOutcome::Accepted {
                                text: Some("typed".to_owned()),
                            },
                            renderer::PromptKind::Confirm => {
                                renderer::PromptOutcome::Accepted { text: None }
                            }
                            renderer::PromptKind::Alert => renderer::PromptOutcome::Dismissed,
                        };
                        seen.lock().expect("prompt log").push(request);
                        answer
                    })
                };
                let browser = open(Arc::new(
                    EmbeddedCarrier::new().with_prompt_handler(handler),
                ));
                let tab = browser.handle().create_tab().await.expect("tab");
                tab.goto("https://example.test/a").await.expect("page");

                let answer = tab
                    .execute_script(page("window.prompt('name?')"))
                    .await
                    .expect("prompt returns");
                match answer {
                    RemoteValue::String(text) => assert_eq!(text, "typed"),
                    other => panic!("window.prompt returned {other:?}"),
                }
                let confirmed = tab
                    .execute_script(page("window.confirm('ok?')"))
                    .await
                    .expect("confirm returns");
                assert_eq!(
                    confirmed,
                    RemoteValue::Bool(true),
                    "confirm returns the handler's acceptance"
                );

                {
                    let seen = seen.lock().expect("prompt log");
                    assert_eq!(seen.len(), 2, "each dialog reached the handler once");
                    assert_eq!(seen[0].kind, renderer::PromptKind::Prompt);
                    assert_eq!(seen[0].message, "name?");
                    assert_eq!(seen[1].kind, renderer::PromptKind::Confirm);
                }
                browser.close().await.expect("browser closes");
            }),
        )
        .await;
        assert!(
            completed.is_ok(),
            "the synchronous prompt handler deadlocked or was ignored"
        );
    }
}
