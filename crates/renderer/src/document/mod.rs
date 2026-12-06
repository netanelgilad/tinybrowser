use enumerated::Enumerated;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant as WallClock;

use tokio::sync::Notify;

use blitz_traits::net::NetHandler;
use net::cors::CrossOrigin;
use url::Url;

use crate::Parsed;
use crate::ReadyState;
use crate::js::{
    FrameNavigation, FrameRuntime, JsFetchId, JsRuntimeHandle, PageTimerId, PolicyContainer, World,
};
use crate::messaging::{DocumentId, SharedHandle};
use crate::protocol::TargetOrigin;
use crate::protocol::{
    BrowserEvent, BrowserServices, DialOutcome, DialRequest, FrameId, Mount, RendererEvent,
    ResponseHead, ScriptFailure, TabError, TimerId, Viewport,
};

use self::dials::DialLedger;
use self::load::{LoadDelay, LoadDelayGuard};
use self::modules::{ModuleContinuation, ModuleFetches, ModuleJobId, ModuleRoot};
use self::state::{CspState, RefreshState, ResponseStage, UiEventQueue};

mod csp;
pub(crate) mod dial;
mod dials;
pub(crate) mod dom;
mod drain;
mod intern;
mod load;
mod modules;
pub(crate) mod parser;
mod state;

pub(crate) use crate::js::ScriptValue;

// https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
pub(crate) enum CreatedFrame {
    Child {
        frame: FrameId,
        container: crate::dom::tree::NodeId,
        document: Document,
    },
    Auxiliary {
        frame: FrameId,
        document: Document,
    },
}

const MAX_PENDING_JS_FETCHES: usize = 256;
const MAX_PENDING_EVENTS: usize = 2048;

pub(crate) fn blitz_viewport(viewport: Viewport) -> blitz_traits::shell::Viewport {
    let (physical_width, physical_height) = viewport.physical_size();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the device scale factor fits in f32 at the precision the style engine uses"
    )]
    let scale = viewport.device_scale_factor.get() as f32;
    #[expect(
        clippy::cast_precision_loss,
        reason = "the CSS viewport sides are capped at 4096, exactly representable"
    )]
    let (width, height) = (viewport.width as f32, viewport.height as f32);
    blitz_traits::shell::Viewport::new(
        physical_width,
        physical_height,
        scale,
        blitz_traits::shell::ColorScheme::Light,
    )
    .with_layout_size(width, height)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct DialId(u64);

impl DialId {
    fn take_next(&mut self) -> Self {
        let id = *self;
        self.0 += 1;
        id
    }
}

#[derive(Clone, Copy)]
struct DialTiming {
    start: f64,
    end: f64,
}

impl DialTiming {
    fn new(started: std::time::Instant, end: f64) -> Self {
        Self {
            start: end - started.elapsed().as_secs_f64() * 1000.0,
            end,
        }
    }
}

enum Task {
    Timer(TimerId),
    DialFinished(DialId, Box<CompletedDial>),
    DialFailed(DialId, DialContext),
    WindowMessage(WindowMessage),
    StorageEvent(crate::storage::PendingStorageEvent),
    RemoteMessage(crate::protocol::PostedMessage),
    BroadcastMessage {
        origin: String,
        name: String,
        message: crate::messaging::SerializedMessage,
        source: Option<u64>,
    },
    PortMessage {
        endpoint: u64,
        message: crate::messaging::SerializedMessage,
    },
    PortClosed {
        endpoint: u64,
    },
    WorkerMessage {
        worker: crate::worker::WorkerId,
        message: crate::messaging::SerializedMessage,
    },
    WorkerError(crate::worker::WorkerError),
    // https://html.spec.whatwg.org/multipage/workers.html#worker-processing-model
    WorkerLoadFailed(crate::worker::WorkerId),
    // https://html.spec.whatwg.org/multipage/images.html#updating-the-image-data
    // https://html.spec.whatwg.org/multipage/semantics.html#the-link-element
    NodeLoad(crate::dom::tree::NodeId),
    NodeError(crate::dom::tree::NodeId),
    // https://w3c.github.io/webappsec-csp/#report-violation
    CspViolation(Vec<crate::csp::Violation>),
    // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#set-the-selection-range
    SelectionChanged(crate::dom::tree::NodeId),
    // https://html.spec.whatwg.org/multipage/interactive-elements.html#queue-a-details-toggle-event-task
    // https://html.spec.whatwg.org/multipage/interactive-elements.html#queue-a-dialog-toggle-event-task
    ToggleEvent(crate::dom::tree::NodeId),
    // https://html.spec.whatwg.org/multipage/interactive-elements.html#the-dialog-element:close-event
    DialogClose(crate::dom::tree::NodeId),
    // https://drafts.csswg.org/cssom-view/#run-the-scroll-steps
    ScrollEvents,
    // https://drafts.csswg.org/css-animations-1/#events
    AnimationEvents,
    // https://html.spec.whatwg.org/multipage/webappapis.html#notify-about-rejected-promises
    RejectionTasks(crate::task_queue::RealmId),
    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    DocumentEnd,
}

// https://html.spec.whatwg.org/multipage/webappapis.html#queue-a-global-task
// https://html.spec.whatwg.org/multipage/webappapis.html#concept-task-runnable
pub(crate) struct WindowMessage {
    pub(crate) source: FrameId,
    pub(crate) origin: String,
    pub(crate) target_origin: TargetOrigin,
    pub(crate) message: crate::messaging::SerializedMessage,
}

#[derive(Clone, Copy)]
pub(crate) enum DialContext {
    JsFetch {
        id: JsFetchId,
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
        realm: crate::task_queue::RealmId,
    },
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
    ModuleScript {
        job: ModuleJobId,
        delays_load: bool,
    },
    ClassicScript {
        element: crate::dom::tree::NodeId,
        // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
        run: crate::js::world::ScriptRunMode,
    },
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate
    FrameLoad {
        embedder: Option<FrameId>,
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#determine-navigation-params
        sandbox: crate::protocol::SandboxFlags,
    },
    BlitzResource {
        id: u64,
        destination: Option<crate::csp::Destination>,
    },
    // https://w3c.github.io/webappsec-csp/#report-violation
    CspReport,
}

pub(crate) struct QueuedDial {
    pub(crate) context: DialContext,
    pub(crate) req: DialRequest,
    pub(crate) started: std::time::Instant,
    // https://w3c.github.io/webappsec-csp/#frame-ancestors-navigation-response
    pub(crate) ancestors: Vec<Url>,
    pub(crate) integrity: Option<String>,
}

impl QueuedDial {
    pub(crate) fn new(
        context: DialContext,
        policy: crate::protocol::RequestPolicy,
        url: &Url,
        initiator: &url::Origin,
    ) -> Self {
        Self {
            req: crate::protocol::DialRequest::new(policy, url, initiator),
            context,
            started: std::time::Instant::now(),
            ancestors: Vec::new(),
            integrity: None,
        }
    }
}

pub(crate) struct CompletedDial {
    pub(crate) context: DialContext,
    pub(crate) outcome: DialOutcome,
    pub(crate) req: DialRequest,
    pub(crate) started: std::time::Instant,
    pub(crate) ancestors: Vec<Url>,
    pub(crate) integrity: Option<String>,
}

struct ActiveParse {
    buffer: String,
    delay: LoadDelayGuard,
}

// https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
#[derive(Clone)]
pub(crate) struct LocalDocumentState {
    pub(crate) url: Url,
    pub(crate) base_url: Option<Url>,
    pub(crate) cookie_url: Option<Url>,
    pub(crate) referrer: Option<Url>,
    pub(crate) referrer_url: Url,
    pub(crate) origin: url::Origin,
    pub(crate) policy: PolicyContainer,
    pub(crate) sandbox: crate::protocol::SandboxFlags,
}

// https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
fn subresource_request(
    kind: blitz_traits::net::RequestKind,
    crossorigin: Option<CrossOrigin>,
) -> (
    crate::protocol::RequestPolicy,
    Option<crate::csp::Destination>,
) {
    use blitz_traits::net::RequestKind;
    match kind {
        RequestKind::Stylesheet => (
            crate::protocol::RequestPolicy::Stylesheet { crossorigin },
            Some(crate::csp::Destination::StyleSheet),
        ),
        RequestKind::Image => (
            crate::protocol::RequestPolicy::Image { crossorigin },
            Some(crate::csp::Destination::Img),
        ),
        RequestKind::Font => (
            crate::protocol::RequestPolicy::Font,
            Some(crate::csp::Destination::Font),
        ),
        RequestKind::Other => (crate::protocol::RequestPolicy::Image { crossorigin }, None),
    }
}

fn frame_host(new_frames: &Rc<RefCell<Vec<CreatedFrame>>>) -> crate::js::world::FrameHost {
    crate::js::world::FrameHost {
        child: Rc::new({
            let new_frames = Rc::clone(new_frames);
            move |world_rc: &Rc<RefCell<World>>, frame, container| {
                materialize_iframe_document(world_rc, frame, container, &new_frames);
            }
        }),
        auxiliary: Rc::new({
            let new_frames = Rc::clone(new_frames);
            move |world_rc: &Rc<RefCell<World>>, frame, opener: crate::protocol::OpenerPolicy| {
                materialize_auxiliary_document(world_rc, frame, opener, &new_frames);
            }
        }),
    }
}

// https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
fn materialize_iframe_document(
    world_rc: &Rc<RefCell<World>>,
    frame: FrameId,
    container: crate::dom::tree::NodeId,
    new_frames: &Rc<RefCell<Vec<CreatedFrame>>>,
) {
    // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-browsing-contexts
    let base_url = world_rc.borrow().main_base_url();
    let (runtime, referrer_url, init_scripts, bindings, viewport) = {
        let world = world_rc.borrow();
        let doc = world.doc();
        let win = world.win();
        (
            world.runtime.clone(),
            doc.referrer_url.clone(),
            Rc::clone(&win.init_scripts),
            Rc::clone(&win.bindings),
            win.viewport.get(),
        )
    };
    // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-creation-sandboxing-flags
    let sandbox = sandboxing_flags(world_rc, container);
    let origin = if sandbox.origin_is_opaque() {
        url::Origin::new_opaque()
    } else {
        world_rc.borrow().doc().origin.clone()
    };
    let mut document = Document::with_shared(frame, &runtime, &init_scripts, &bindings);
    document.set_viewport_without_relayout(viewport);
    {
        let world_handle = document.world();
        let mut world = world_handle.borrow_mut();
        {
            let mut doc = world.doc_mut();
            doc.policy = world_rc.borrow().doc().policy.clone();
            doc.sandbox = sandbox;
            doc.top_level = Some(world_rc.borrow().top_level_origin());
        }
        world.set_parent_context(&world_rc.borrow());
    }
    document.load_about_blank_tree(
        Some(&base_url),
        &world_rc.borrow().cookie_url(),
        Some(InheritedOrigin {
            origin,
            domain: Rc::clone(&world_rc.borrow().doc().domain),
        }),
    );
    // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
    document.set_document_referrer(Some(referrer_url));
    if let Some(root) = document.document_root() {
        world_rc
            .borrow()
            .registry()
            .borrow_mut()
            .set_frame_document(container, root);
    }
    new_frames.borrow_mut().push(CreatedFrame::Child {
        frame,
        container,
        document,
    });
}

// https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
fn materialize_auxiliary_document(
    world_rc: &Rc<RefCell<World>>,
    frame: FrameId,
    opener: crate::protocol::OpenerPolicy,
    new_frames: &Rc<RefCell<Vec<CreatedFrame>>>,
) {
    let (runtime, url, origin, policy, sandbox, init_scripts, bindings, viewport) = {
        let world = world_rc.borrow();
        let doc = world.doc();
        let win = world.win();
        (
            world.runtime.clone(),
            doc.document_url.clone(),
            doc.origin.clone(),
            doc.policy.clone(),
            doc.sandbox.auxiliary_flags(),
            Rc::clone(&win.init_scripts),
            Rc::clone(&win.bindings),
            win.viewport.get(),
        )
    };
    let mut document = Document::with_shared(frame, &runtime, &init_scripts, &bindings);
    document.set_viewport_without_relayout(viewport);
    // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
    {
        let world_handle = document.world();
        let mut world = world_handle.borrow_mut();
        world.doc_mut().policy = policy;
        world.install_sandbox(sandbox);
    }
    let origin = if sandbox.origin_is_opaque() {
        url::Origin::new_opaque()
    } else {
        origin
    };
    document.load_about_blank_tree(
        Some(&url),
        &world_rc.borrow().cookie_url(),
        Some(InheritedOrigin {
            origin,
            domain: Rc::clone(&world_rc.borrow().doc().domain),
        }),
    );
    if opener == crate::protocol::OpenerPolicy::NoReferrer {
        document.set_document_referrer(None);
    }
    new_frames
        .borrow_mut()
        .push(CreatedFrame::Auxiliary { frame, document });
}

// https://html.spec.whatwg.org/multipage/browsers.html#determining-the-creation-sandboxing-flags
pub(crate) fn sandboxing_flags(
    world_rc: &Rc<RefCell<World>>,
    container: crate::dom::tree::NodeId,
) -> crate::protocol::SandboxFlags {
    let world = world_rc.borrow();
    let sandbox = world.doc().sandbox;
    let Some(parsed) = world.document(container) else {
        return sandbox;
    };
    let base = &parsed.document.base;
    if !crate::dom::tree::is_html_element(base, container.node, "iframe") {
        return sandbox;
    }
    let attribute = crate::dom::tree::attr(base, container.node, "sandbox");
    crate::protocol::SandboxFlags::parse(attribute).union(sandbox)
}

enum ParseStep {
    Base(crate::dom::tree::NodeId),
    Meta(crate::dom::tree::NodeId),
    Script(crate::dom::tree::NodeId),
}

// https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
struct ParseWalk {
    document: u32,
    generation: u64,
    stack: Vec<crate::dom::tree::BlitzId>,
}

type SubresourceKey = (Url, Option<blitz_traits::net::CorsSetting>);

const SUBRESOURCE_CACHE_CAPACITY: usize = 4 * 1024 * 1024;
const SUBRESOURCE_ENTRY_MAX: usize = 2 * 1024 * 1024;
// https://html.spec.whatwg.org/multipage/rendering.html#the-noscript-element — scripting is enabled, so the element is not rendered; the namespace guard keeps an SVG `noscript` visible.
const NOSCRIPT_HIDDEN_CSS: &str = "@namespace html url(http://www.w3.org/1999/xhtml);\nhtml|noscript { display: none !important; }";

// https://html.spec.whatwg.org/multipage/links.html#link-type-stylesheet
#[derive(Default)]
struct SubresourceBytes {
    entries: HashMap<SubresourceKey, Vec<u8>>,
    order: VecDeque<SubresourceKey>,
    total: usize,
}

impl SubresourceBytes {
    fn get(&self, key: &SubresourceKey) -> Option<&[u8]> {
        self.entries.get(key).map(Vec::as_slice)
    }

    fn insert(&mut self, key: SubresourceKey, value: Vec<u8>) {
        if value.len() > SUBRESOURCE_ENTRY_MAX {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.total = self.total.saturating_sub(previous.len());
            self.order.retain(|entry| entry != &key);
        }
        while self.total + value.len() > SUBRESOURCE_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total = self.total.saturating_sub(evicted.len());
            }
        }
        self.total += value.len();
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total = 0;
    }
}

// https://fetch.spec.whatwg.org/#concept-request-client
struct BlitzRequest {
    handler: crate::render::CountingHandler,
    key: blitz_dom::ImageKey,
    referrer_policy: Option<blitz_traits::net::ReferrerPolicy>,
    node: Option<crate::dom::tree::NodeId>,
    destination: Option<crate::csp::Destination>,
}

pub(crate) use net::about_blank;

#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool mirrors an HTML document or parser flag"
)]
pub(crate) struct Document {
    services: Arc<dyn BrowserServices>,
    world: Rc<RefCell<World>>,
    js_runtime: JsRuntimeHandle,
    wake: Arc<Notify>,
    net_provider: std::sync::Arc<crate::render::TinyNetProvider>,
    blitz_shell: std::sync::Arc<crate::render::TinyShell>,
    #[cfg(test)]
    blitz_resolve_passes: u64,
    image_settle_rx: std::sync::mpsc::Receiver<blitz_dom::ImageSettlement>,
    blitz_fetch_rx:
        std::sync::mpsc::Receiver<(crate::render::BlitzFetch, crate::render::CountingHandler)>,
    blitz_requests: HashMap<u64, BlitzRequest>,
    // https://drafts.csswg.org/css-fonts-4/#font-face-loading
    // https://html.spec.whatwg.org/multipage/semantics.html#the-link-element
    blitz_response_pending: bool,
    // https://html.spec.whatwg.org/multipage/links.html#link-type-stylesheet
    // https://drafts.csswg.org/css-fonts-4/#font-face-rule
    subresource_bytes: SubresourceBytes,
    // https://w3c.github.io/webappsec-referrer-policy/#integration-with-css
    style_policies: HashMap<String, net::ReferrerPolicy>,
    frame: FrameId,
    // https://w3c.github.io/hr-time/#dfn-time-origin
    nav_start: Option<std::time::Instant>,
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
    committed: bool,
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
    name_resolved: bool,
    // https://chromedevtools.github.io/devtools-protocol/tot/Emulation/#method-setDeviceMetricsOverride
    pub(crate) viewport: Viewport,
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element
    // https://drafts.csswg.org/cssom-view/#dom-window-innerwidth
    layout_epoch: u64,
    parent_layout_epoch: u64,
    shared: SharedHandle,
    url: Url,
    tasks: crate::task_queue::TaskQueue<Task>,
    toggles: crate::task_queue::ToggleCoalescer,
    ui_events: UiEventQueue,
    timers: crate::timers::TimerQueue<Option<(crate::task_queue::RealmId, PageTimerId)>>,
    dials: DialLedger,
    // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
    deferred_image_events: VecDeque<(crate::task_queue::TaskSource, Task)>,
    // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
    // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
    image_load_delays: HashMap<crate::dom::tree::NodeId, LoadDelayGuard>,
    // https://html.spec.whatwg.org/multipage/images.html#updating-the-image-data
    connected_images: HashSet<crate::dom::tree::NodeId>,
    // https://html.spec.whatwg.org/multipage/semantics.html#the-link-element
    linked_sheets: HashMap<crate::dom::tree::NodeId, String>,
    // https://html.spec.whatwg.org/multipage/links.html#link-type-modulepreload
    modulepreload_links: HashMap<crate::dom::tree::NodeId, String>,
    stylesheet_generation: u64,
    modulepreload_generation: u64,
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    initial_blank: bool,
    // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
    pending_frame_loads: HashMap<crate::dom::tree::NodeId, LoadDelayGuard>,
    frame_traversals: Vec<i32>,
    // https://html.spec.whatwg.org/multipage/document-sequences.html#document-tree-child-navigable
    new_frames: Rc<RefCell<Vec<CreatedFrame>>>,
    load_fired: bool,
    // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
    dom_content_loaded_fired: bool,
    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    pending_document_end: bool,
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#stop-document-loading
    loading_stopped: bool,
    refresh: RefreshState,
    event_seq: Rc<std::cell::Cell<u64>>,
    events: Vec<(u64, RendererEvent)>,
    events_overflowed: bool,
    js: Option<crate::js::JsRealm>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
    isolated_js: HashMap<crate::task_queue::RealmId, (Rc<RefCell<World>>, crate::js::JsRealm)>,
    isolated_names: HashMap<String, crate::task_queue::RealmId>,
    js_timers: HashMap<(crate::task_queue::RealmId, PageTimerId), TimerId>,
    load_delay: LoadDelay,
    init_scripts_deferred: bool,
    defer_js: bool,
    active_parse: Option<ActiveParse>,
    // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
    stream_guard: Option<LoadDelayGuard>,
    parse_walk: Option<ParseWalk>,
    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    running_scripts: usize,
    executed_scripts: HashSet<crate::dom::tree::NodeId>,
    parser_eof: bool,
    decoder: Option<dial::ResponseDecoder>,
    response: ResponseStage,
    csp: CspState,
    deferred_modules: Vec<DeferredModule>,
    // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
    pending_module_evals: Vec<PendingModuleEval>,
    module_fetches: ModuleFetches,
    // https://html.spec.whatwg.org/multipage/parsing.html#the-end — the deferred script list is waiting on a fetch before the remaining end steps.
    parser_end_waiting: bool,
    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing — a module that settles synchronously must not start a second drain of the list.
    running_deferred_scripts: bool,
    stop: Arc<crate::js::Stop>,
}

struct PendingModuleEval {
    element: crate::dom::tree::NodeId,
    name: Url,
    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
    load_fired: bool,
}

enum DeferredModule {
    Waiting {
        element: crate::dom::tree::NodeId,
    },
    Ready {
        element: crate::dom::tree::NodeId,
        name: Url,
    },
    Blocked(crate::dom::tree::NodeId),
    Failed(crate::dom::tree::NodeId),
}

enum DeferredScriptStep {
    Waiting,
    Ready(Url),
    Failed,
    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-element — a parser-inserted script that is not a module (an external import map).
    Dynamic,
    Skip,
}

impl DeferredModule {
    fn element(&self) -> crate::dom::tree::NodeId {
        match self {
            Self::Waiting { element }
            | Self::Ready { element, .. }
            | Self::Blocked(element)
            | Self::Failed(element) => *element,
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        self.release();
    }
}

// https://html.spec.whatwg.org/multipage/semantics.html#attr-meta-http-equiv-refresh
fn parse_declarative_refresh(
    input: &str,
    document_url: &Url,
) -> Option<(Url, std::time::Duration)> {
    let mut position = 0;
    skip_ascii_whitespace(input, &mut position);
    let time_start = position;
    while next_char(input, position).is_some_and(|c| c.is_ascii_digit()) {
        position += 1;
    }
    let time = if position == time_start {
        if next_char(input, position) != Some('.') {
            return None;
        }
        0
    } else {
        input[time_start..position]
            .parse::<u64>()
            .unwrap_or(u64::MAX)
    };
    while next_char(input, position).is_some_and(|c| c.is_ascii_digit() || c == '.') {
        position += 1;
    }
    let mut target = document_url.clone();
    if position < input.len() {
        let separator = next_char(input, position)?;
        if separator != ';' && separator != ',' && !separator.is_ascii_whitespace() {
            return None;
        }
        skip_ascii_whitespace(input, &mut position);
        if matches!(next_char(input, position), Some(';' | ',')) {
            position += 1;
        }
        skip_ascii_whitespace(input, &mut position);
    }
    if position < input.len() {
        let mut url_start = position;
        if starts_with_ascii_case(&input[position..], "url") {
            let mut probe = position + 3;
            skip_ascii_whitespace(input, &mut probe);
            if next_char(input, probe) == Some('=') {
                probe += 1;
                skip_ascii_whitespace(input, &mut probe);
                url_start = probe;
            }
        }
        let mut text = input.get(url_start..)?;
        let quote = match text.chars().next() {
            Some(quote @ ('\'' | '"')) => {
                text = &text[1..];
                Some(quote)
            }
            _ => None,
        };
        let text = match quote {
            Some(quote) => text.split_once(quote).map_or(text, |(before, _)| before),
            None => text,
        };
        let text = text.trim();
        target = if text.is_empty() {
            document_url.clone()
        } else {
            document_url.join(text).ok()?
        };
        if target.scheme() == "javascript" {
            return None;
        }
    }
    Some((target, std::time::Duration::from_secs(time)))
}

fn skip_ascii_whitespace(input: &str, position: &mut usize) {
    while let Some(rest) = input.get(*position..) {
        match rest.chars().next() {
            Some(character) if character.is_ascii_whitespace() => {
                *position += character.len_utf8();
            }
            _ => break,
        }
    }
}

fn next_char(input: &str, position: usize) -> Option<char> {
    input.get(position..)?.chars().next()
}

fn starts_with_ascii_case(input: &str, prefix: &str) -> bool {
    input.len() >= prefix.len() && input[..prefix.len()].eq_ignore_ascii_case(prefix)
}

// https://html.spec.whatwg.org/multipage/browsers.html#relaxing-the-same-origin-restriction
pub(crate) struct InheritedOrigin {
    pub(crate) origin: url::Origin,
    pub(crate) domain: Rc<RefCell<Option<String>>>,
}

fn document_task_sink(
    tasks: crate::task_queue::TaskQueue<Task>,
    toggles: crate::task_queue::ToggleCoalescer,
) -> crate::task_queue::TaskSink {
    crate::task_queue::TaskSink::new(move |source, task| match task {
        crate::task_queue::RealmTask::SelectionChanged(id) => {
            tasks.push(source, Task::SelectionChanged(id));
        }
        crate::task_queue::RealmTask::ToggleEvent {
            id,
            old_state,
            new_state,
        } => {
            if toggles.push(id, old_state, new_state) {
                tasks.push(source, Task::ToggleEvent(id));
            }
        }
        crate::task_queue::RealmTask::DialogClose(id) => {
            tasks.push(source, Task::DialogClose(id));
        }
        crate::task_queue::RealmTask::RejectionTasks(realm) => {
            tasks.push(source, Task::RejectionTasks(realm));
        }
    })
}

impl Document {
    pub(crate) fn with_shared(
        frame: FrameId,
        runtime: &FrameRuntime,
        init_scripts: &Rc<RefCell<Vec<(u64, String)>>>,
        bindings: &Rc<RefCell<Vec<String>>>,
    ) -> Self {
        let document_url = about_blank();
        runtime.shared.lock().begin_document(frame);
        let world = Rc::new(RefCell::new(World::new(
            document_url.clone(),
            frame,
            runtime,
            Rc::clone(init_scripts),
            Rc::clone(bindings),
        )));
        runtime
            .registry
            .borrow_mut()
            .insert_frame(runtime.engine_id, frame, &world);
        let tasks = crate::task_queue::TaskQueue::default();
        let toggles = crate::task_queue::ToggleCoalescer::default();
        world
            .borrow_mut()
            .set_task_sink(document_task_sink(tasks.clone(), toggles.clone()));
        let new_frames: Rc<RefCell<Vec<CreatedFrame>>> = Rc::new(RefCell::new(Vec::new()));
        world.borrow_mut().set_frame_host(frame_host(&new_frames));
        let (blitz_tx, blitz_rx) = std::sync::mpsc::channel();
        let (settle_tx, settle_rx) = std::sync::mpsc::channel();
        let net_provider =
            std::sync::Arc::new(crate::render::TinyNetProvider::new(blitz_tx, settle_tx));
        Self {
            world,
            services: Arc::clone(&runtime.services),
            js_runtime: runtime.js_runtime.clone(),
            wake: Arc::clone(&runtime.wake),
            net_provider,
            blitz_shell: std::sync::Arc::new(crate::render::TinyShell::new()),
            #[cfg(test)]
            blitz_resolve_passes: 0,
            blitz_fetch_rx: blitz_rx,
            image_settle_rx: settle_rx,
            blitz_requests: HashMap::new(),
            blitz_response_pending: false,
            subresource_bytes: SubresourceBytes::default(),
            style_policies: HashMap::new(),
            frame,
            nav_start: None,
            committed: false,
            name_resolved: false,
            viewport: crate::engine::DEFAULT_VIEWPORT,
            layout_epoch: 0,
            parent_layout_epoch: u64::MAX,
            shared: runtime.shared.clone(),
            url: document_url,
            tasks,
            toggles,
            ui_events: UiEventQueue::default(),
            timers: crate::timers::TimerQueue::default(),
            dials: DialLedger::new(Arc::clone(&runtime.stop), Arc::clone(&runtime.wake)),
            deferred_image_events: VecDeque::new(),
            image_load_delays: HashMap::new(),
            connected_images: HashSet::new(),
            linked_sheets: HashMap::new(),
            modulepreload_links: HashMap::new(),
            stylesheet_generation: 0,
            modulepreload_generation: 0,
            initial_blank: true,
            pending_frame_loads: HashMap::new(),
            frame_traversals: Vec::new(),
            new_frames,
            load_fired: false,
            dom_content_loaded_fired: false,
            pending_document_end: false,
            loading_stopped: false,
            refresh: RefreshState::default(),
            event_seq: Rc::clone(&runtime.event_seq),
            events: Vec::new(),
            events_overflowed: false,
            js: None,
            isolated_js: HashMap::new(),
            isolated_names: HashMap::new(),
            js_timers: HashMap::new(),
            load_delay: LoadDelay::default(),
            init_scripts_deferred: false,
            defer_js: false,
            active_parse: None,
            stream_guard: None,
            parse_walk: None,
            running_scripts: 0,
            executed_scripts: HashSet::new(),
            parser_eof: true,
            decoder: None,
            response: ResponseStage::default(),
            csp: CspState::default(),
            deferred_modules: Vec::new(),
            pending_module_evals: Vec::new(),
            module_fetches: ModuleFetches::default(),
            parser_end_waiting: false,
            running_deferred_scripts: false,
            stop: Arc::clone(&runtime.stop),
        }
    }

    pub(crate) fn world(&self) -> Rc<RefCell<World>> {
        Rc::clone(&self.world)
    }

    // https://html.spec.whatwg.org/multipage/webstorage.html#the-localstorage-attribute
    pub(crate) fn storage_key(&self) -> Option<crate::protocol::StorageKey> {
        self.world.borrow().storage_origin()
    }

    pub(crate) fn document_root(&self) -> Option<crate::dom::tree::NodeId> {
        self.world
            .borrow()
            .with_main_document(|parsed| crate::dom::tree::NodeId {
                document: parsed.id,
                node: parsed.document.base.root_node().id,
            })
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-referrerpolicy
    #[must_use]
    pub(crate) fn frame_referrer_policy(
        &self,
        container: crate::dom::tree::NodeId,
    ) -> Option<net::ReferrerPolicy> {
        let world = self.world.borrow();
        world.document(container).and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, container.node, "referrerpolicy")
                .and_then(net::ReferrerPolicy::parse)
        })
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-src
    #[must_use]
    pub(crate) fn frame_src(&self, container: crate::dom::tree::NodeId) -> Option<String> {
        let world = self.world.borrow();
        let value = world.document(container).and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, container.node, "src").map(str::to_owned)
        })?;
        (!value.is_empty()).then_some(value)
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-srcdoc
    #[must_use]
    pub(crate) fn frame_srcdoc(&self, container: crate::dom::tree::NodeId) -> Option<String> {
        let world = self.world.borrow();
        world.document(container).and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, container.node, "srcdoc")
                .map(str::to_owned)
        })
    }

    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#parse-a-url
    #[must_use]
    pub(crate) fn resolve_frame_url(&self, spec: &str) -> Option<Url> {
        Url::parse(spec)
            .or_else(|_| self.base_url().join(spec))
            .ok()
    }

    // https://w3c.github.io/FileAPI/#blob-url-store
    #[must_use]
    pub(crate) fn object_url_contents(&self, url: &str) -> Option<Arc<str>> {
        self.world.borrow().object_url_contents(url)
    }

    #[must_use]
    pub(crate) fn object_url_type(&self, url: &str) -> Option<Arc<str>> {
        self.world.borrow().object_url_type(url)
    }

    #[must_use]
    pub(crate) fn object_url_origin(&self, url: &str) -> Option<url::Origin> {
        self.world.borrow().object_url_origin(url)
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    pub(crate) fn adopt_pending_frames(&mut self) {
        self.adopt_pending_frames_before_node(None);
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
    fn adopt_pending_frames_before_node(&mut self, before: Option<crate::dom::tree::NodeId>) {
        let created = self.world.borrow_mut().register_pending_frames(before);
        self.materialize_pending_frames();
        for container in created {
            // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
            self.mark_frame_load_pending(container);
        }
    }

    fn materialize_pending_frames(&mut self) {
        let pending = self.world.borrow_mut().take_pending_frames();
        if pending.is_empty() {
            return;
        }
        let base_url = self.base_url();
        let (runtime, referrer_url, origin, init_scripts, bindings, viewport) = {
            let world = self.world.borrow();
            let doc = world.doc();
            let win = world.win();
            (
                world.runtime.clone(),
                doc.referrer_url.clone(),
                doc.origin.clone(),
                Rc::clone(&win.init_scripts),
                Rc::clone(&win.bindings),
                win.viewport.get(),
            )
        };
        let mut loaded = Vec::with_capacity(pending.len());
        let inherited = self.world.borrow().doc().policy.clone();
        let top_level = self.world.borrow().top_level_origin();
        for (frame, container) in pending {
            // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-creation-sandboxing-flags
            let sandbox = sandboxing_flags(&self.world, container);
            let origin = if sandbox.origin_is_opaque() {
                url::Origin::new_opaque()
            } else {
                origin.clone()
            };
            let mut document = Document::with_shared(frame, &runtime, &init_scripts, &bindings);
            // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
            document.set_viewport_without_relayout(viewport);
            {
                let world_handle = document.world();
                let mut world = world_handle.borrow_mut();
                {
                    let mut doc = world.doc_mut();
                    doc.policy = inherited.clone();
                    doc.sandbox = sandbox;
                    doc.top_level = Some(top_level.clone());
                }
                world.set_parent_context(&self.world.borrow());
            }
            // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
            let cookie_url = self.world.borrow().cookie_url();
            document.load_about_blank_tree(
                Some(&base_url),
                &cookie_url,
                Some(InheritedOrigin {
                    origin,
                    domain: Rc::clone(&self.world.borrow().doc().domain),
                }),
            );
            document.set_document_referrer(Some(referrer_url.clone()));
            if let Some(root) = document.document_root() {
                document
                    .world()
                    .borrow()
                    .registry()
                    .borrow_mut()
                    .set_frame_document(container, root);
            }
            loaded.push(CreatedFrame::Child {
                frame,
                container,
                document,
            });
        }
        self.new_frames.borrow_mut().extend(loaded);
    }

    pub(crate) fn flush_frame_proxy_sets(&mut self, child: FrameId) {
        self.fire_js(|js| js.flush_frame_sets(child.get()));
        self.adopt_js_work();
    }

    #[must_use]
    pub(crate) const fn has_realm(&self) -> bool {
        self.js.is_some()
    }

    #[must_use]
    pub(crate) fn needs_proxy_sets_replay(&self) -> bool {
        self.world.borrow().needs_proxy_sets_replay()
    }

    // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
    #[must_use]
    pub(crate) fn awaits_proxy_replay(&self) -> bool {
        self.frame.get() != FrameId::MAIN.get() && self.needs_proxy_sets_replay()
    }

    #[must_use]
    pub(crate) fn has_pending_frame_load(&self) -> bool {
        self.dials.has_pending_frame_load()
    }

    pub(crate) fn mark_proxy_sets_replayed(&mut self) {
        self.world.borrow_mut().mark_proxy_sets_replayed();
    }

    pub(crate) fn take_new_frames(&mut self) -> Vec<CreatedFrame> {
        std::mem::take(&mut *self.new_frames.borrow_mut())
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-origin
    #[must_use]
    pub(crate) fn inherited_url(&self) -> Url {
        self.url.clone()
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
    pub(crate) fn set_document_referrer(&mut self, referrer: Option<Url>) {
        self.world.borrow().doc_mut().document_referrer = referrer;
    }

    pub(crate) fn local_document_state(&self) -> LocalDocumentState {
        let world = self.world.borrow();
        let doc = world.doc();
        LocalDocumentState {
            url: self.url.clone(),
            base_url: doc.base_url.clone(),
            cookie_url: doc.inherited_cookie_url.clone(),
            referrer: doc.document_referrer.clone(),
            referrer_url: doc.referrer_url.clone(),
            origin: doc.origin.clone(),
            policy: doc.policy.clone(),
            sandbox: doc.sandbox,
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#apply-the-history-step
    pub(crate) fn restore_local_document(
        &mut self,
        state: &LocalDocumentState,
        srcdoc: Option<&str>,
    ) {
        self.initial_blank = false;
        self.world.borrow_mut().install_sandbox(state.sandbox);
        if let Some(markup) = srcdoc {
            let base = state.base_url.as_ref().unwrap_or(&state.url);
            let cookie_url = state
                .cookie_url
                .clone()
                .unwrap_or_else(|| state.url.clone());
            self.load_frame_srcdoc(
                base,
                &cookie_url,
                &state.referrer_url,
                InheritedOrigin {
                    origin: state.origin.clone(),
                    domain: Rc::new(RefCell::new(None)),
                },
                &state.policy,
                markup,
            );
            return;
        }
        let cookie_url = state
            .cookie_url
            .clone()
            .unwrap_or_else(|| state.url.clone());
        self.load_about_blank(
            state.base_url.as_ref(),
            &cookie_url,
            Some(InheritedOrigin {
                origin: state.origin.clone(),
                domain: Rc::new(RefCell::new(None)),
            }),
        );
        self.set_document_referrer(state.referrer.clone());
        self.world.borrow().doc_mut().policy = state.policy.clone();
    }

    pub(crate) fn take_removed_containers(&mut self) -> Vec<crate::dom::tree::NodeId> {
        let disconnected_images = {
            let world = self.world.borrow();
            let Some(mut parsed) = world.main_document_mut() else {
                return Vec::new();
            };
            let document = parsed.id;
            let (added, removed) = parsed.document.take_tree_changes(document);
            if added.is_empty() && removed.is_empty() {
                return Vec::new();
            }
            let ::dom::documents::BlitzDocument { base, side } = &mut parsed.document;
            for root in &removed {
                let mut stack = vec![root.node];
                while let Some(node) = stack.pop() {
                    side.tracked_images.remove(&node);
                    if let Some(tree) = base.get_node(node) {
                        stack.extend(tree.children.iter().copied());
                    }
                }
            }
            for root in &added {
                let mut stack = vec![root.node];
                while let Some(node) = stack.pop() {
                    // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
                    if crate::dom::tree::is_html_element(base, node, "img") {
                        side.tracked_images.insert(node);
                    }
                    if let Some(tree) = base.get_node(node) {
                        stack.extend(tree.children.iter().copied());
                    }
                }
            }
            side.tracked_images
                .retain(|node| crate::dom::tree::is_connected(base, *node));
            let images: std::collections::HashSet<crate::dom::tree::NodeId> = side
                .tracked_images
                .iter()
                .map(|node| crate::dom::tree::NodeId {
                    document,
                    node: *node,
                })
                .collect();
            let previous = std::mem::replace(&mut self.connected_images, images);
            previous
                .into_iter()
                .filter(|element| !self.connected_images.contains(element))
                .collect::<std::collections::HashSet<_>>()
        };
        for element in disconnected_images {
            self.disconnect_image(element);
        }
        let known: Vec<crate::dom::tree::NodeId> = {
            let shared = self.shared.lock();
            shared
                .tree
                .children(self.frame)
                .iter()
                .filter_map(|child| shared.tree.container(*child))
                .collect()
        };
        let world = self.world.borrow();
        let Some(parsed) = world.main_document() else {
            return Vec::new();
        };
        let base = &parsed.document.base;
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element — a frame stays while its container is connected.
        known
            .into_iter()
            .filter(|container| !crate::dom::tree::is_connected(base, container.node))
            .collect()
    }

    pub(crate) fn take_frame_navigations(&mut self) -> Vec<FrameNavigation> {
        self.world.borrow_mut().take_frame_navigations()
    }

    pub(crate) fn take_frame_traversals(&mut self) -> Vec<i32> {
        std::mem::take(&mut self.frame_traversals)
    }

    pub(crate) fn take_stream_publish(&mut self) -> Option<bool> {
        let closed = std::mem::take(&mut self.world.borrow().doc_mut().stream_closed);
        closed.then_some(true)
    }

    pub(crate) fn fire_node_load(&mut self, id: crate::dom::tree::NodeId) {
        self.fire_js(|js| js.fire_node_load(id));
        self.adopt_js_work();
    }

    // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
    fn disconnect_image(&mut self, element: crate::dom::tree::NodeId) {
        self.world
            .borrow()
            .doc_mut()
            .state
            .creator_stacks
            .remove(&element);
    }

    // https://w3c.github.io/webappsec-upgrade-insecure-requests/#upgrade-request
    fn queue_dial(&mut self, mut dial: QueuedDial) {
        // https://github.com/privacycg/CHIPS#computing-the-cookie-partition-key
        dial.req.partition_key = self.world.borrow().partition_key();
        if self
            .world
            .borrow()
            .doc()
            .policy
            .csp
            .upgrades_insecure_requests()
        {
            let nested = matches!(
                dial.context,
                DialContext::FrameLoad {
                    embedder: Some(_),
                    ..
                }
            );
            let upgrades =
                if dial.req.policy.kind() == crate::protocol::DialKind::FrameLoad && !nested {
                    // https://w3c.github.io/webappsec-upgrade-insecure-requests/#upgrade-request
                    Self::same_host_port(&dial.req.url, &self.url)
                } else {
                    true
                };
            if upgrades {
                Self::upgrade_scheme(&mut dial.req.url);
            }
        }
        // https://w3c.github.io/webappsec-upgrade-insecure-requests/#upgrade-insecure-requests-http-request-header-field
        if dial.req.policy.kind() == crate::protocol::DialKind::FrameLoad
            && !dial
                .req
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("upgrade-insecure-requests"))
        {
            dial.req
                .headers
                .push(("Upgrade-Insecure-Requests".to_owned(), "1".to_owned()));
        }
        self.dials.queue(dial, &self.load_delay);
    }

    // https://url.spec.whatwg.org/#concept-url-host
    fn same_host_port(left: &Url, right: &Url) -> bool {
        left.host_str() == right.host_str()
            && left.port_or_known_default() == right.port_or_known_default()
    }

    fn upgrade_scheme(url: &mut Url) {
        if url.scheme() == "http" && url.set_scheme("https").is_ok() {}
    }

    pub(crate) fn navigate(
        &mut self,
        embedder: Option<FrameId>,
        mut req: crate::protocol::DialRequest,
        ancestors: Vec<Url>,
        sandbox: crate::protocol::SandboxFlags,
    ) {
        // https://w3c.github.io/hr-time/#dfn-time-origin
        self.begin_navigation();
        req.delivery = crate::protocol::BodyDelivery::Buffer;
        self.dials.cancel_frame_loads();
        self.initial_blank = false;
        self.queue_dial(QueuedDial {
            context: DialContext::FrameLoad { embedder, sandbox },
            req,
            started: std::time::Instant::now(),
            ancestors,
            integrity: None,
        });
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#aborting-navigation
    pub(crate) fn cancel_frame_navigation(&mut self) {
        self.dials.cancel_frame_loads();
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#secure-contexts
    pub(crate) fn set_creator_secure_context(&mut self, creator: Option<bool>) {
        self.response.creator_secure_context = creator;
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-settings-object-cross-origin-isolated-capability
    pub(crate) fn set_creator_cross_origin_isolated(&mut self, creator: Option<bool>) {
        self.response.creator_cross_origin_isolated = creator;
    }

    fn apply_blank_url(
        &mut self,
        inherited_url: Option<&Url>,
        cookie_url: &Url,
        inherited: Option<InheritedOrigin>,
    ) {
        let Some(base) = inherited_url else {
            return;
        };
        let blank = about_blank();
        // https://html.spec.whatwg.org/multipage/browsers.html#relaxing-the-same-origin-restriction
        let shares_domain =
            inherited.is_some() && !self.world.borrow().doc().sandbox.origin_is_opaque();
        let (origin, domain) = match inherited {
            Some(inherited) => (
                self.sandboxed_origin(Some(inherited.origin)),
                inherited.domain,
            ),
            None => (None, Rc::new(RefCell::new(None))),
        };
        self.commit_document_url(blank, origin);
        if shares_domain {
            self.world.borrow().doc_mut().domain = domain;
        }
        let world = self.world.borrow();
        let mut doc = world.doc_mut();
        doc.base_url = Some(base.clone());
        // https://html.spec.whatwg.org/multipage/dom.html#dom-document-cookie
        doc.inherited_cookie_url = Some(cookie_url.clone());
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-origin
    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#fallback-base-url
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
    pub(crate) fn load_about_blank(
        &mut self,
        inherited_url: Option<&Url>,
        cookie_url: &Url,
        inherited: Option<InheritedOrigin>,
    ) {
        self.apply_blank_url(inherited_url, cookie_url, inherited);
        // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
        self.world.borrow().doc_mut().document_referrer = inherited_url.cloned();
        self.csp.http_status = 0;
        self.load_html("");
        self.ensure_js_ok();
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-srcdoc
    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#fallback-base-url
    pub(crate) fn load_frame_srcdoc(
        &mut self,
        base: &Url,
        cookie_url: &Url,
        referrer_url: &Url,
        inherited: InheritedOrigin,
        policy: &PolicyContainer,
        markup: &str,
    ) {
        let url = Url::parse("about:srcdoc").expect("about:srcdoc parses");
        self.csp.http_status = 0;
        // https://html.spec.whatwg.org/multipage/browsers.html#relaxing-the-same-origin-restriction
        let shares_domain = !self.world.borrow().doc().sandbox.origin_is_opaque();
        let domain = inherited.domain;
        let origin = self.sandboxed_origin(Some(inherited.origin));
        self.commit_document_url(url, origin);
        if shares_domain {
            self.world.borrow().doc_mut().domain = domain;
        }
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.base_url = Some(base.clone());
            // https://html.spec.whatwg.org/multipage/dom.html#dom-document-cookie
            doc.inherited_cookie_url = Some(cookie_url.clone());
            doc.referrer_url = referrer_url.clone();
            // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
            doc.document_referrer = Some(referrer_url.clone());
        }
        self.response.inherited_policy = Some(policy.clone());
        self.initial_blank = false;
        self.load_html(markup);
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    pub(crate) fn load_about_blank_tree(
        &mut self,
        inherited_url: Option<&Url>,
        cookie_url: &Url,
        inherited: Option<InheritedOrigin>,
    ) {
        self.apply_blank_url(inherited_url, cookie_url, inherited);
        // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
        self.world.borrow().doc_mut().document_referrer = inherited_url.cloned();
        self.defer_js = true;
        self.load_html("");
        self.defer_js = false;
        self.initial_blank = true;
    }

    #[must_use]
    pub(crate) fn is_initial_blank(&self) -> bool {
        self.initial_blank
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#javascript-protocol
    pub(crate) fn load_javascript_frame(&mut self, script: &str, blocked: bool) {
        if self.js.is_none() {
            self.ensure_js_ok();
        }
        self.eval_frame_script(script, blocked);
    }

    // https://w3c.github.io/webappsec-csp/#should-block-navigation-request
    // https://w3c.github.io/webappsec-csp/#report-violation
    #[must_use]
    pub(crate) fn javascript_url_violations(&self, source: &str) -> Vec<crate::csp::Violation> {
        let world = self.world.borrow();
        Self::navigation_script_violations(&world.doc().policy.csp, &self.url, source)
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#javascript-protocol
    pub(crate) fn eval_frame_script(&mut self, script: &str, blocked: bool) {
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#javascript-protocol
        if script.is_empty() || self.world.borrow().doc().sandbox.scripts_disabled() || blocked {
            return;
        }
        match self.eval(script) {
            Ok(result) if !result.is_empty() => self.load_html(&result),
            Ok(_) => {}
            Err(_) => self.record_event(RendererEvent::ScriptFailed),
        }
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#sandboxed-origin-browsing-context-flag
    fn sandboxed_origin(&self, origin: Option<url::Origin>) -> Option<url::Origin> {
        if self.world.borrow().doc().sandbox.origin_is_opaque() {
            Some(url::Origin::new_opaque())
        } else {
            origin
        }
    }

    fn set_document_url(&mut self, url: Url, origin: Option<url::Origin>) {
        let mut world = self.world.borrow_mut();
        match origin {
            Some(origin) => world.set_url_with_origin(url.clone(), origin),
            None => world.set_url(url.clone()),
        }
        drop(world);
        self.url = url;
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#secure-contexts
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
    fn commit_document_url(&mut self, url: Url, origin: Option<url::Origin>) {
        let new_origin = origin.clone().unwrap_or_else(|| url.origin());
        let frame = self.frame;
        let previous = self.world.borrow().doc().origin.clone();
        let first_document = !self.committed;
        let resolved_by_browser = std::mem::take(&mut self.name_resolved);
        self.committed = true;
        let creation_url = url.clone();
        self.set_document_url(url, origin);
        // https://html.spec.whatwg.org/multipage/document-lifecycle.html#concept-document-creation-url
        self.world.borrow().doc_mut().creation_url = creation_url;
        if first_document || resolved_by_browser {
            return;
        }
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
        let cleared = self
            .world
            .borrow()
            .shared()
            .lock()
            .tree
            .reset_name_on_cross_origin_navigation(frame, previous == new_origin);
        if cleared && frame == FrameId::MAIN {
            let services = self.world.borrow().runtime.services.clone();
            services.set_window_name(crate::protocol::NameChange::Reset);
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-fragment
    pub(crate) fn queue_fragment_navigation(&self, url: Url) {
        let world = self.world.borrow();
        let (old_url, handling) = {
            let mut doc = world.doc_mut();
            let old_url = doc.document_url.as_str().to_owned();
            // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-fragment
            let handling = if doc.document_url == url {
                crate::protocol::HistoryHandling::Replace
            } else {
                crate::protocol::HistoryHandling::Push
            };
            doc.document_url = url.clone();
            doc.history.apply("null".to_owned(), handling);
            (old_url, handling)
        };
        world
            .outbox
            .borrow_mut()
            .push_back(crate::js::world::RealmRequest::FragmentNavigation {
                old_url,
                url,
                handling,
            });
    }

    // https://drafts.csswg.org/selectors-4/#the-target-pseudo
    fn update_url_target(&mut self) {
        let fragment = self.url.fragment().map(|fragment| {
            percent_encoding::percent_decode_str(fragment)
                .decode_utf8_lossy()
                .into_owned()
        });
        let fragment = fragment.as_deref();
        let world = self.world.borrow();
        let Some(id) = self.document_node() else {
            return;
        };
        let Some(mut parsed) = world.document_mut(id) else {
            return;
        };
        parsed.document.base.set_url_target(fragment);
    }

    fn apply_document_url_same_origin(&mut self, url: &str) {
        if let Ok(url) = Url::parse(url) {
            let (origin, domain) = {
                let world = self.world.borrow();
                let doc = world.doc();
                (doc.origin.clone(), Rc::clone(&doc.domain))
            };
            self.set_document_url(url, Some(origin));
            // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-fragment
            self.world.borrow().doc_mut().domain = domain;
        }
    }

    pub(crate) fn set_history(&mut self, history: &crate::protocol::HistorySnapshot) {
        self.world.borrow().doc_mut().history = history.clone();
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-history-length
    pub(crate) fn update_history_mirror(&mut self, history: &crate::protocol::HistorySnapshot) {
        self.set_history(history);
        if let Some(js) = self.js.as_ref() {
            let _ = js.restore_history(history.state.as_deref(), history.length);
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#update-document-for-history-step-application
    pub(crate) fn traverse_history(
        &mut self,
        url: &str,
        history: &crate::protocol::HistorySnapshot,
    ) -> Result<(), TabError> {
        let url = Url::parse(url).map_err(|_| TabError::InvalidUrl {
            spec: url.to_owned(),
        })?;
        if !self.world.borrow().url_matches_origin(&url) {
            return Err(TabError::InvalidUrl { spec: url.into() });
        }
        let previous_url = self.url.clone();
        let previous_history = self.world.borrow().doc().history.clone();
        self.apply_document_url_same_origin(url.as_str());
        self.world.borrow().doc_mut().history = history.clone();
        let restored_state = self
            .js
            .as_ref()
            .map(|js| js.restore_history(history.state.as_deref(), history.length))
            .transpose();
        match restored_state {
            Ok(Some(state)) => self.fire_js(|js| js.fire_popstate(&state)),
            Ok(None) => {}
            Err(error) => {
                self.apply_document_url_same_origin(previous_url.as_str());
                self.world.borrow().doc_mut().history = previous_history;
                return Err(TabError::from(error));
            }
        }
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#posted-message-task-source
    pub(crate) fn push_window_message(&mut self, message: WindowMessage) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::WindowMessage(message),
        );
    }

    pub(crate) fn matches_document(&self, id: DocumentId) -> bool {
        self.shared.lock().document_id(self.frame) == Some(id)
    }

    // https://html.spec.whatwg.org/multipage/webstorage.html#concept-storage-broadcast
    pub(crate) fn push_storage_event(&mut self, event: crate::storage::PendingStorageEvent) {
        self.tasks.push(
            crate::task_queue::TaskSource::DomManipulation,
            Task::StorageEvent(event),
        );
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#posted-message-task-source
    pub(crate) fn push_remote_message(&mut self, message: crate::protocol::PostedMessage) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::RemoteMessage(message),
        );
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts
    pub(crate) fn push_broadcast_message(
        &mut self,
        origin: String,
        name: String,
        message: crate::messaging::SerializedMessage,
        source: Option<u64>,
    ) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::BroadcastMessage {
                origin,
                name,
                message,
                source,
            },
        );
    }

    pub(crate) fn push_port_message(
        &mut self,
        endpoint: u64,
        message: crate::messaging::SerializedMessage,
    ) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::PortMessage { endpoint, message },
        );
    }

    pub(crate) fn push_port_closed(&mut self, endpoint: u64) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::PortClosed { endpoint },
        );
    }

    pub(crate) fn push_worker_message(
        &mut self,
        worker: crate::worker::WorkerId,
        message: crate::messaging::SerializedMessage,
    ) {
        self.tasks.push(
            crate::task_queue::TaskSource::PostedMessage,
            Task::WorkerMessage { worker, message },
        );
    }

    pub(crate) fn push_worker_error(&mut self, error: crate::worker::WorkerError) {
        self.tasks.push(
            crate::task_queue::TaskSource::DomManipulation,
            Task::WorkerError(error),
        );
    }

    pub(crate) fn push_worker_load_failed(&mut self, worker: crate::worker::WorkerId) {
        self.tasks.push(
            crate::task_queue::TaskSource::DomManipulation,
            Task::WorkerLoadFailed(worker),
        );
    }

    // https://w3c.github.io/webappsec-csp/#report-violation
    pub(crate) fn push_csp_violations(&mut self, violations: Vec<crate::csp::Violation>) {
        self.tasks.push(
            crate::task_queue::TaskSource::DomManipulation,
            Task::CspViolation(violations),
        );
    }

    fn deliver_remote_message(&mut self, message: &crate::protocol::PostedMessage) {
        // https://html.spec.whatwg.org/multipage/web-messaging.html#window-post-message-steps
        if !message
            .target_origin
            .admits(&self.world.borrow().doc().origin)
        {
            return;
        }
        if !self.ensure_js_ok() {
            return;
        }
        let origin = message.origin.to_string();
        self.fire_js(|js| js.deliver_remote_message(&origin, &message.payload));
        self.adopt_js_work();
    }

    fn deliver_broadcast_message(
        &mut self,
        origin: &str,
        name: &str,
        message: &crate::messaging::SerializedMessage,
        source: Option<u64>,
    ) {
        if !self.ensure_js_ok() {
            return;
        }
        let delivered = self.with_message_buffers(message, || {
            self.js
                .as_ref()
                .map(|js| js.deliver_broadcast_message(origin, name, &message.data, source))
        });
        if matches!(delivered, Some(Err(_))) {
            self.record_event(RendererEvent::ScriptFailed);
        }
        self.adopt_js_work();
    }

    // https://html.spec.whatwg.org/multipage/webstorage.html#concept-storage-broadcast
    fn deliver_storage_event(&mut self, event: &crate::storage::PendingStorageEvent) {
        if !self.ensure_js_ok() {
            return;
        }
        self.fire_js(|js| js.fire_storage_event(event));
        self.adopt_js_work();
    }

    fn deliver_window_message(&mut self, message: &WindowMessage) {
        // https://html.spec.whatwg.org/multipage/web-messaging.html#window-post-message-steps
        if !message
            .target_origin
            .admits(&self.world.borrow().doc().origin)
        {
            self.shared.lock().forget_endpoints(&message.message.ports);
            return;
        }
        if !self.ensure_js_ok() {
            return;
        }
        let delivered = self.with_message_buffers(&message.message, || {
            self.js.as_ref().map(|js| {
                js.deliver_window_message(
                    message.source.get(),
                    &message.origin,
                    &message.message.data,
                    &message.message.ports,
                )
            })
        });
        match delivered {
            Some(Ok(true)) => {}
            Some(Ok(false)) => self.fire_js(|js| {
                js.deliver_window_message_error(message.source.get(), &message.origin)
            }),
            Some(Err(_)) => self.record_event(RendererEvent::ScriptFailed),
            None => return,
        }
        self.adopt_js_work();
    }

    fn deliver_port_message(
        &mut self,
        endpoint: u64,
        message: crate::messaging::SerializedMessage,
    ) {
        // https://html.spec.whatwg.org/multipage/web-messaging.html#message-port-post-message-steps
        let Some(message) = self
            .shared
            .take_port_message_unless_owned(endpoint, self.frame, message)
        else {
            return;
        };
        if !self.ensure_js_ok() {
            return;
        }
        let delivered = self.with_message_buffers(&message, || {
            self.js
                .as_ref()
                .map(|js| js.deliver_port_message(endpoint, &message.data, &message.ports))
        });
        match delivered {
            Some(Ok(true)) => {}
            Some(Ok(false)) => self.fire_js(|js| js.deliver_port_message_error(endpoint)),
            Some(Err(_)) => self.record_event(RendererEvent::ScriptFailed),
            None => return,
        }
        self.adopt_js_work();
    }

    fn with_message_buffers<T>(
        &self,
        message: &crate::messaging::SerializedMessage,
        operation: impl FnOnce() -> T,
    ) -> T {
        let previous = self
            .world
            .borrow()
            .install_message_shared_buffers(message.shared_buffers.clone());
        let result = operation();
        self.world.borrow().restore_message_shared_buffers(previous);
        result
    }

    fn deliver_port_close(&mut self, endpoint: u64) {
        if !self
            .shared
            .take_port_close_unless_owned(endpoint, self.frame)
        {
            return;
        }
        if !self.ensure_js_ok() {
            return;
        }
        self.fire_js(|js| js.deliver_port_close(endpoint));
        self.adopt_js_work();
    }

    #[must_use]
    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    pub(crate) fn eval(&mut self, source: &str) -> Result<String, TabError> {
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
        if !self.world.borrow().doc().parser_active {
            self.adopt_pending_frames();
        }
        self.ensure_js()?;
        let Some(js) = self.js.as_ref() else {
            return Err(TabError::Script(ScriptFailure::HostMissing));
        };
        let out = js.eval(source).map_err(TabError::from);
        self.adopt_js_work();
        out
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
    pub(in crate::document) fn isolated_realm(&self, name: &str) -> Option<&crate::js::JsRealm> {
        let realm_id = self.isolated_names.get(name)?;
        self.isolated_js.get(realm_id).map(|(_, realm)| realm)
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
    fn ensure_isolated(&mut self, name: &str) -> Result<(), TabError> {
        if self.isolated_names.contains_key(name) {
            return Ok(());
        }
        let isolated_world = Rc::new(RefCell::new(World::new_isolated(
            &self.world.borrow(),
            name.to_owned(),
        )));
        let realm_id = isolated_world.borrow().realm_id();
        let realm = crate::js::JsRealm::new(
            &self.js_runtime,
            Rc::clone(&isolated_world),
            Arc::clone(&self.stop),
        )
        .map_err(TabError::from)?;
        self.isolated_names.insert(name.to_owned(), realm_id);
        self.isolated_js.insert(realm_id, (isolated_world, realm));
        Ok(())
    }

    pub(crate) fn execute_script_deadline(
        &mut self,
        source: crate::ScriptSource<&str>,
        deadline: Option<WallClock>,
    ) -> Result<ScriptValue, TabError> {
        self.ensure_js()?;
        if let crate::ScriptSource::Isolated {
            world: name,
            source,
        } = source
        {
            self.ensure_isolated(name)?;
            let Some(isolated_realm) = self.isolated_realm(name) else {
                return Err(TabError::Script(ScriptFailure::HostMissing));
            };
            let out = isolated_realm
                .eval_value_deadline(crate::ScriptSource::Browser(source), deadline)
                .map_err(TabError::from);
            self.adopt_js_work();
            return out;
        }
        let Some(js) = self.js.as_ref() else {
            return Err(TabError::Script(ScriptFailure::HostMissing));
        };
        let out = js
            .eval_value_deadline(source, deadline)
            .map_err(TabError::from);
        self.adopt_js_work();
        out
    }

    pub(crate) fn has_pending_events(&self) -> bool {
        !self.events.is_empty()
    }

    pub(crate) fn take_events(&mut self) -> Result<Vec<(u64, RendererEvent)>, ()> {
        if std::mem::take(&mut self.events_overflowed) {
            self.events.clear();
            return Err(());
        }
        Ok(std::mem::take(&mut self.events))
    }

    pub(crate) fn mount(&mut self, mount: &Mount) {
        // https://w3c.github.io/hr-time/#dfn-time-origin
        self.begin_navigation();
        self.set_history(&mount.head.history);
        self.set_document_referrer(None);
        self.install_tab_state(&mount.tab);
        self.install_response(&mount.head, &mount.body, None);
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-name
    // https://html.spec.whatwg.org/multipage/browsers.html#popup-sandboxing-flag-set
    pub(crate) fn install_tab_state(&mut self, tab: &crate::protocol::TabState) {
        debug_assert_eq!(
            self.frame,
            FrameId::MAIN,
            "a tab's browsing-context state belongs to its top-level document"
        );
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
        self.name_resolved = true;
        let frame = self.frame;
        {
            let world = self.world.borrow();
            let shared = world.shared();
            let mut shared = shared.lock();
            shared.tree.set_name(
                frame,
                tab.name
                    .as_ref()
                    .map_or_else(String::new, |name| name.as_str().to_owned()),
            );
            shared
                .tree
                .set_main_auxiliary_with_opener(tab.auxiliary_with_opener);
            shared.tree.set_popup_sandbox(frame, tab.popup_sandbox);
        }
        self.world.borrow_mut().install_sandbox(tab.popup_sandbox);
        self.world.borrow().win_mut().own_window = tab.id;
        if let Some(window_id) = tab.id {
            self.world
                .borrow()
                .runtime
                .registry
                .borrow_mut()
                .insert_window(window_id, &self.world);
        }
        self.set_creator_secure_context(tab.secure_context);
    }

    // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
    pub(crate) fn install_local_popup(
        &mut self,
        opener_world: &Rc<RefCell<World>>,
        tab: &crate::protocol::TabState,
        opener: crate::protocol::OpenerPolicy,
    ) {
        let (opener_url, opener_cookie_url, opener_origin, opener_domain, opener_policy, viewport) = {
            let world = opener_world.borrow();
            let doc = world.doc();
            (
                doc.document_url.clone(),
                world.cookie_url(),
                doc.origin.clone(),
                Rc::clone(&doc.domain),
                doc.policy.clone(),
                world.win().viewport.get(),
            )
        };
        self.set_viewport_without_relayout(viewport);
        self.world.borrow().doc_mut().policy = opener_policy;
        self.install_tab_state(tab);
        let origin = if tab.popup_sandbox.origin_is_opaque() {
            url::Origin::new_opaque()
        } else {
            opener_origin
        };
        self.load_about_blank(
            Some(&opener_url),
            &opener_cookie_url,
            Some(InheritedOrigin {
                origin,
                domain: opener_domain,
            }),
        );
        if opener == crate::protocol::OpenerPolicy::NoReferrer {
            self.set_document_referrer(None);
        }
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn streams_html(&self) -> bool {
        self.response
            .content_type
            .as_deref()
            .and_then(crate::sniff::extract_mime_type)
            .is_some_and(|mime| {
                mime.split(';')
                    .next()
                    .is_some_and(|essence| essence.trim_ascii().eq_ignore_ascii_case("text/html"))
            })
            // https://mimesniff.spec.whatwg.org/#xml-mime-type
            && self
                .response
                .content_type
                .as_deref()
                .and_then(crate::xml::navigated_content_type)
                .is_none()
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
    fn start_streaming_parser(&mut self) {
        let mut parsed = Parsed::empty_html(self.blitz_config());
        parsed.character_set = "UTF-8";
        if let Some(header) = self.response.content_type.as_deref() {
            parsed.content_type = crate::xml::document_content_type(header);
        }
        let document = self.world.borrow_mut().replace_document(parsed);
        self.register_document(document);
        self.apply_viewport();
        self.install_policy();
        self::parser::start(&self.world, document);
        self.world.borrow().doc_mut().parser_active = true;
        self.stream_guard = Some(self.load_delay.guard());
        // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream — parser-inserted scripts need the realm before the first token.
        self.ensure_js_ok();
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn start_buffered_parser(&mut self) {
        self.active_parse = Some(ActiveParse {
            buffer: String::new(),
            delay: self.load_delay.guard(),
        });
    }

    pub(crate) fn install_head(&mut self, head: &ResponseHead, origin: Option<url::Origin>) {
        // https://w3c.github.io/hr-time/#dfn-time-origin
        let time_origin = self
            .nav_start
            .take()
            .unwrap_or_else(|| self.world.borrow().runtime.clock.monotonic());
        self.world.borrow_mut().set_time_origin(time_origin);
        self.reset_js_realm();
        // https://w3c.github.io/webappsec-csp/#create-violation-for-global
        self.csp.http_status = head.source.status();
        self.set_reporting_endpoints(head.source.reporting_endpoints());
        if let Some(viewport) = head.viewport {
            self.viewport = viewport;
        }
        let policy = head.source.policy();
        // https://w3c.github.io/webappsec-csp/#sandbox
        if !policy.sandbox.is_empty() {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.sandbox = doc.sandbox.union(policy.sandbox);
        }
        self.install_response_url(head, origin);
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.base_url = None;
            doc.inherited_cookie_url = None;
        }
        self.response.reset_for_parse();
        let top_level = {
            let shared = self.shared.lock();
            shared.tree.top_level(self.frame) == self.frame
        };
        self.response.stage_head(head, top_level);
        // https://fetch.spec.whatwg.org/#concept-header-extract-mime-type
        self.decoder = Some(dial::ResponseDecoder::new(
            head.content_type
                .as_deref()
                .and_then(crate::sniff::extract_mime_type),
        ));
        self.parser_eof = false;
        if self.streams_html() {
            self.start_streaming_parser();
        } else {
            self.start_buffered_parser();
        }
        // https://html.spec.whatwg.org/multipage/document-lifecycle.html#creating-and-initializing-a-document-object
        if let Some(refresh) = head.source.refresh() {
            self.start_declarative_refresh(refresh);
        }
    }

    // https://w3c.github.io/FileAPI/#blob-url-entry
    // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-origin
    fn install_response_url(&mut self, head: &ResponseHead, origin: Option<url::Origin>) {
        self.initial_blank = false;
        let origin = self.sandboxed_origin(origin);
        self.commit_document_url(head.url.clone(), origin);
    }

    fn install_response(&mut self, head: &ResponseHead, body: &[u8], origin: Option<url::Origin>) {
        self.install_head(head, origin);
        self.write_body(body);
        self.end_body();
    }

    pub(crate) fn install_frame_response(
        &mut self,
        head: &ResponseHead,
        body: &[u8],
        origin: Option<url::Origin>,
    ) {
        self.install_response(head, body, origin);
        // https://html.spec.whatwg.org/multipage/window-object.html#the-window-object
        if self.js.is_none() && self.shared.lock().tree.parent(self.frame).is_none() {
            self.ensure_js_ok();
        }
    }

    // https://w3c.github.io/reporting/#header
    fn set_reporting_endpoints(&mut self, endpoints: Option<&str>) {
        self.csp.set_reporting_endpoints(endpoints);
    }

    fn set_character_set(&mut self, encoding: &'static str) {
        self.response.character_set = encoding;
        let world = self.world.borrow();
        if let Some(mut parsed) = world.main_document_mut() {
            parsed.character_set = encoding;
        }
    }

    pub(crate) fn write_body(&mut self, bytes: &[u8]) {
        self.response.push_sniff_bytes(bytes);
        let Some(decoder) = self.decoder.as_mut() else {
            return;
        };
        let text = decoder.push(bytes);
        if let Some(encoding) = decoder.encoding_name() {
            self.set_character_set(encoding);
        }
        self.write_text(&text);
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn streaming_document(&self) -> Option<u32> {
        let document = self.world.borrow().main_document_id()?;
        self::parser::has_parser(&self.world, document).then_some(document)
    }

    pub(crate) fn write_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(document) = self.streaming_document() {
            // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#script-created-parser — a `document.open()` aborted the network parse; its remaining bytes are dead.
            if self::parser::network_open(&self.world, document) {
                self::parser::push_network(&self.world, document, text);
                self.drive_streaming_parser(document);
            }
        } else if let Some(parse) = self.active_parse.as_mut() {
            parse.buffer.push_str(text);
        }
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn drive_parser_in_turn(&self, document: u32, close_input: bool) -> self::parser::Drive {
        let world = &self.world;
        let drive = || {
            if close_input {
                self::parser::close_input(world, document)
            } else {
                self::parser::drive(world, document)
            }
        };
        match self.js.as_ref() {
            Some(js) => js.with_parser_turn(drive),
            None => drive(),
        }
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn drive_streaming_parser(&mut self, document: u32) {
        if self.js.is_none() && !self.ensure_js_ok() {
            return;
        }
        let outcome = self.drive_parser_in_turn(document, false);
        self.adopt_js_work();
        self.deliver_mutations();
        if outcome == self::parser::Drive::Finished {
            self.finish_streaming_document(document);
        }
    }

    pub(crate) fn end_body(&mut self) {
        if let Some(decoder) = self.decoder.take() {
            let (text, encoding) = decoder.finish();
            self.set_character_set(encoding);
            self.write_text(&text);
        }
        self.parser_eof = true;
        if let Some(document) = self.streaming_document() {
            if self::parser::network_open(&self.world, document) {
                let outcome = self.drive_parser_in_turn(document, true);
                self.adopt_js_work();
                self.deliver_mutations();
                if outcome == self::parser::Drive::Finished {
                    self.finish_streaming_document(document);
                }
            }
        } else {
            self.finish_parse();
        }
    }

    pub(crate) fn abort_body(&mut self) {
        self.decoder = None;
        self.parser_eof = true;
        if let Some(document) = self.streaming_document() {
            if self::parser::network_open(&self.world, document) {
                let outcome = self.drive_parser_in_turn(document, true);
                self.adopt_js_work();
                if outcome == self::parser::Drive::Finished {
                    self.finish_streaming_document(document);
                }
            }
        } else {
            self.finish_parse();
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#stop-document-loading
    pub(crate) fn stop_loading(&mut self) {
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#abort-a-document
        self.dials.abort_document();
        if let Some(document) = self.streaming_document() {
            self::parser::abort(&self.world, document);
            // https://html.spec.whatwg.org/multipage/parsing.html#abort-a-parser
            self.set_ready_state(ReadyState::Interactive);
            self.world.borrow().doc_mut().parser_active = false;
        }
        self.deferred_modules.clear();
        self.pending_module_evals.clear();
        self.module_fetches = ModuleFetches::default();
        self.running_scripts = 0;
        self.parser_end_waiting = false;
        self.stream_guard = None;
        self.loading_stopped = true;
        // https://html.spec.whatwg.org/multipage/dom.html#current-document-readiness — Chromium completes the document and skips the load event when loading is stopped.
        self.set_ready_state(ReadyState::Complete);
        self.record_event(RendererEvent::Browser(BrowserEvent::LoadStopped));
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#javascript-protocol
    pub(crate) fn load_html(&mut self, input: &str) {
        // https://w3c.github.io/hr-time/#dfn-time-origin
        self.reset_time_origin();
        self.reset_js_realm();
        self.response.reset_for_parse();
        self.start_buffered_parser();
        if let Some(parse) = self.active_parse.as_mut() {
            parse.buffer.push_str(input);
        }
        self.parser_eof = true;
        self.finish_parse();
    }

    fn register_document(&self, document: u32) {
        let registry = self.world.borrow().registry();
        registry.borrow_mut().insert_document(document, &self.world);
    }

    fn fire_js(
        &mut self,
        operation: impl FnOnce(&crate::js::JsRealm) -> Result<(), crate::js::JsError>,
    ) {
        let failed = self.js.as_ref().is_some_and(|js| operation(js).is_err());
        if failed {
            self.record_event(RendererEvent::ScriptFailed);
        }
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
    fn fire_realm(
        &mut self,
        realm: crate::task_queue::RealmId,
        operation: impl FnOnce(&crate::js::JsRealm) -> Result<(), crate::js::JsError>,
    ) {
        let main_realm = self.world.borrow().realm_id();
        let failed = if main_realm == realm {
            self.js.as_ref().is_some_and(|js| operation(js).is_err())
        } else {
            self.isolated_js
                .get(&realm)
                .is_some_and(|(_, js)| operation(js).is_err())
        };
        if failed {
            self.record_event(RendererEvent::ScriptFailed);
        }
    }

    pub(crate) fn ensure_js_ok(&mut self) -> bool {
        if self.ensure_js().is_err() {
            self.record_event(RendererEvent::ScriptFailed);
            return false;
        }
        true
    }

    pub(crate) fn run_deferred_scripts(&mut self) -> bool {
        let scripts = self.world.borrow_mut().take_deferred_scripts();
        if scripts.is_empty() {
            return false;
        }
        if !self.ensure_js_ok() {
            return true;
        }
        for id in scripts {
            let failed = self
                .js
                .as_ref()
                .is_none_or(|js| js.run_deferred_inline_script(id).is_err());
            if failed {
                self.record_event(RendererEvent::ScriptFailed);
            }
        }
        self.adopt_js_work();
        true
    }

    fn ensure_js(&mut self) -> Result<(), TabError> {
        if self.js.is_none() {
            self.js = Some(
                crate::js::JsRealm::new(
                    &self.js_runtime,
                    self.world.clone(),
                    Arc::clone(&self.stop),
                )
                .map_err(TabError::from)?,
            );
            if self.decoder.is_some() && self.active_parse.is_some() {
                self.init_scripts_deferred = true;
            } else {
                self.run_init_scripts();
            }
        }
        Ok(())
    }

    fn run_init_scripts(&mut self) {
        let _turn = self.js.as_ref().map(crate::js::JsRealm::enter_turn);
        let scripts: Vec<String> = self
            .world
            .borrow()
            .win()
            .init_scripts
            .borrow()
            .iter()
            .map(|(_, source)| source.clone())
            .collect();
        for source in scripts {
            let failed = match self.js.as_ref() {
                Some(js) => js.eval(&source).is_err(),
                None => return,
            };
            if failed {
                self.record_event(RendererEvent::ScriptFailed);
            }
        }
    }

    pub(crate) fn run_init_script(&mut self, source: &str) {
        if !self.ensure_js_ok() {
            return;
        }
        let failed = match self.js.as_ref() {
            Some(js) => js.eval(source).is_err(),
            None => true,
        };
        if failed {
            self.record_event(RendererEvent::ScriptFailed);
        }
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-addBinding
    pub(crate) fn run_binding(&mut self, name: &str) {
        if !self.ensure_js_ok() {
            return;
        }
        let failed = match self.js.as_ref() {
            Some(js) => js.add_binding(name).is_err(),
            None => true,
        };
        if failed {
            self.record_event(RendererEvent::ScriptFailed);
        }
    }

    // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#document-open-steps
    fn document_opened(&mut self, document: u32) {
        if self.world.borrow().main_document_id() != Some(document) {
            return;
        }
        self.load_fired = false;
        self.dom_content_loaded_fired = false;
        self.pending_document_end = false;
        self.loading_stopped = false;
        self.parser_end_waiting = false;
        self.load_delay = LoadDelay::default();
        self.stream_guard = Some(self.load_delay.guard());
        self.pending_frame_loads.clear();
        if let Some(id) = self.refresh.reset() {
            self.timers.remove(id);
        }
        self.events.retain(|(_, event)| {
            !matches!(
                event,
                RendererEvent::Browser(BrowserEvent::Load | BrowserEvent::DomContentLoaded)
            )
        });
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-documentOpened
        self.record_event(RendererEvent::Browser(BrowserEvent::DocumentOpened));
    }

    fn reset_js_realm(&mut self) {
        // https://html.spec.whatwg.org/multipage/webappapis.html#concept-task-runnable
        for task in self.tasks.take_all() {
            match task {
                Task::WindowMessage(message) => {
                    self.shared.lock().forget_endpoints(&message.message.ports);
                }
                Task::PortMessage { message, .. } => {
                    self.shared.lock().forget_endpoints(&message.ports);
                }
                _ => {}
            }
        }
        self.shared.lock().begin_document(self.frame);
        // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-evaluate
        self.world
            .borrow()
            .win()
            .evaluation_replies
            .borrow_mut()
            .clear();
        let old = std::mem::replace(
            &mut self.dials,
            DialLedger::new(Arc::clone(&self.stop), Arc::clone(&self.wake)),
        );
        old.terminate();
        self.load_delay = LoadDelay::default();
        self.events.retain(|(_, event)| {
            !matches!(
                event,
                RendererEvent::Browser(BrowserEvent::Load | BrowserEvent::DomContentLoaded)
            )
        });
        // https://html.spec.whatwg.org/multipage/web-messaging.html#disentangle
        {
            let mut shared = self.shared.lock();
            shared.close_frame_ports(self.frame);
            shared.detach_child_frames(self.frame);
        }
        self.load_fired = false;
        self.dom_content_loaded_fired = false;
        self.pending_document_end = false;
        self.loading_stopped = false;
        if let Some(id) = self.refresh.reset() {
            self.timers.remove(id);
        }
        self.pending_frame_loads.clear();
        for (_, request) in self.blitz_requests.drain() {
            Box::new(request.handler)
                .bytes(String::new(), blitz_traits::net::Bytes::from(Vec::new()));
        }
        while self.blitz_fetch_rx.try_recv().is_ok() {}
        while self.image_settle_rx.try_recv().is_ok() {}
        self.subresource_bytes.clear();
        self.style_policies.clear();
        self.deferred_image_events.clear();
        self.csp.clear_pending_events();
        self.image_load_delays.clear();
        self.connected_images.clear();
        self.modulepreload_links.clear();
        self.modulepreload_generation = 0;
        if let Some(mut parsed) = self.world.borrow().main_document_mut() {
            parsed.document.invalidate_tree_tracking();
        }
        self.timers.retain(|_, handle| handle.is_none());
        self.js_timers.clear();
        self.toggles.clear();
        self.js = None;
        self.isolated_js.clear();
        self.isolated_names.clear();
        // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
        self.world.borrow_mut().await_proxy_sets_replay();
        self.world.borrow_mut().realm_context = None;
        self.init_scripts_deferred = false;
        self.active_parse = None;
        self.stream_guard = None;
        self.parser_eof = true;
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.parser_active = false;
            doc.state.current_script = None;
            doc.state.html_parsers.clear();
            doc.state.pending_inline_script = None;
            doc.state.pending_blocking_script = None;
            doc.state.deferred_parser_scripts.clear();
            doc.state.in_order_scripts.clear();
            doc.state.classic_script_results.clear();
            doc.state.parser_end_pending.clear();
            doc.import_map.clear();
        }
        self.world.borrow().clear_outbox();
        self.deferred_modules.clear();
        self.pending_module_evals.clear();
        self.module_fetches = ModuleFetches::default();
        self.running_scripts = 0;
        self.parser_end_waiting = false;
    }

    fn eval_classic(
        &mut self,
        source: &str,
        element: Option<crate::dom::tree::NodeId>,
        base_line: u32,
        filename: &str,
    ) {
        let inline = element.is_some_and(|element| {
            matches!(
                crate::js::script_at(&self.world.borrow(), element),
                Some(crate::js::Script::Classic(
                    crate::js::ScriptElementSource::Inline { .. }
                ))
            )
        });
        // https://html.spec.whatwg.org/multipage/webappapis.html#script-fetch-options
        let eval_name = match element {
            Some(element) if inline => format!("{filename}#inline-script-{element:?}"),
            _ => filename.to_owned(),
        };
        if let Some(element) = element {
            let options = self
                .world
                .borrow()
                .script_fetch_options(Some(element), &eval_name);
            self.world
                .borrow()
                .doc_mut()
                .state
                .classic_script_options
                .insert(eval_name.clone(), options);
        }
        // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-classic-script
        let previous = self.world.borrow().doc().state.current_script;
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state.current_script = element;
            doc.state.script_nesting_level += 1;
        }
        if !self.ensure_js_ok() {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state.script_nesting_level = doc.state.script_nesting_level.saturating_sub(1);
            return;
        }
        self.fire_js(|js| js.eval_classic_script(source, base_line, &eval_name, filename));
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state.script_nesting_level = doc.state.script_nesting_level.saturating_sub(1);
            // https://html.spec.whatwg.org/multipage/webappapis.html#clean-up-after-running-a-script
            doc.state.throw_on_dynamic_markup_insertion = 0;
            doc.state.current_script = previous;
        }
        self.adopt_js_work();
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#perform-a-microtask-checkpoint
    fn deliver_mutations(&mut self) {
        self.fire_js(crate::js::JsRealm::deliver_mutations);
    }

    fn blitz_config(&self) -> blitz_dom::DocumentConfig {
        // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#document-base-url
        let base_url = self.base_url();
        // https://html.spec.whatwg.org/multipage/scripting.html#the-noscript-element
        let scripting_enabled = !self.world.borrow().doc().sandbox.scripts_disabled();
        let mut ua_stylesheets = vec![blitz_dom::UserAgentStylesheet::default_sheet()];
        if scripting_enabled {
            ua_stylesheets.push(blitz_dom::UserAgentStylesheet::parse(NOSCRIPT_HIDDEN_CSS));
        }
        blitz_dom::DocumentConfig {
            ua_stylesheets,
            scripting_enabled,
            net_provider: Some(std::sync::Arc::clone(&self.net_provider)
                as std::sync::Arc<dyn blitz_traits::net::NetProvider>),
            navigation_provider: Some(std::sync::Arc::new(
                blitz_traits::navigation::DummyNavigationProvider,
            )
                as std::sync::Arc<dyn blitz_traits::navigation::NavigationProvider>),
            shell_provider: Some(std::sync::Arc::clone(&self.blitz_shell)
                as std::sync::Arc<dyn blitz_traits::shell::ShellProvider>),
            base_url: Some(crate::render::blitz_base_url(&base_url)),
            font_ctx: Some(self.shared_font_ctx()),
            image_settle: Some(std::sync::Arc::clone(&self.net_provider)
                as std::sync::Arc<dyn blitz_dom::ImageSettleObserver>),
            ..blitz_dom::DocumentConfig::default()
        }
    }

    fn shared_font_ctx(&self) -> parley::FontContext {
        self.world.borrow().runtime.font_ctx.clone()
    }

    // https://html.spec.whatwg.org/multipage/window-object.html#the-window-object
    fn skip_nested_html_realm(&self, parsed: &crate::Parsed) -> bool {
        if parsed.xml_document || html_needs_realm(parsed) {
            return false;
        }
        if !self.world.borrow().win().init_scripts.borrow().is_empty() {
            return false;
        }
        self.shared.lock().tree.parent(self.frame).is_some()
    }

    fn install_parsed(&mut self, parsed: Parsed) -> bool {
        if self.js.is_none() {
            let skip_js = self.defer_js || self.skip_nested_html_realm(&parsed);
            let document = self.world.borrow_mut().replace_document(parsed);
            self.register_document(document);
            self.apply_viewport();
            self.install_policy();
            self.mark_parser_scripts();
            if skip_js {
                return true;
            }
            self.ensure_js().is_ok()
        } else {
            let document = self.world.borrow_mut().set_document(parsed);
            self.register_document(document);
            self.apply_viewport();
            self.bind_realm_document();
            self.install_policy();
            self.mark_parser_scripts();
            true
        }
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#parser-inserted
    fn mark_parser_scripts(&mut self) {
        let scripts: Vec<crate::dom::tree::NodeId> = {
            let world = self.world.borrow();
            let Some(parsed) = world.main_document() else {
                return;
            };
            let base = &parsed.document.base;
            let document = parsed.id;
            let mut scripts = Vec::new();
            let mut stack = vec![base.root_node().id];
            while let Some(node) = stack.pop() {
                let Some(tree) = base.get_node(node) else {
                    continue;
                };
                stack.extend(tree.children.iter().copied());
                if crate::dom::tree::is_html_element(base, node, "script") {
                    scripts.push(crate::dom::tree::NodeId { document, node });
                }
            }
            scripts
        };
        let mut world = self.world.borrow_mut();
        for id in scripts {
            world.mark_parser_inserted(id);
        }
    }

    fn install_policy(&mut self) {
        if let Some(policy) = self.response.policy.clone() {
            self.world.borrow().doc_mut().policy = policy;
            return;
        }
        if let Some(policy) = self.response.inherited_policy.take() {
            self.world.borrow().doc_mut().policy = policy;
        }
    }

    fn bind_realm_document(&mut self) {
        if let Some(js) = self.js.as_ref()
            && js.refresh_document().is_err()
        {
            self.record_event(RendererEvent::ScriptFailed);
        }
        if std::mem::take(&mut self.init_scripts_deferred) {
            self.run_init_scripts();
        }
    }

    fn apply_viewport(&self) {
        self.world.borrow().win().viewport.set(self.viewport);
        let world = self.world.borrow();
        let Some(mut parsed) = world.main_document_mut() else {
            return;
        };
        parsed
            .document
            .base
            .set_viewport(blitz_viewport(self.viewport));
    }

    fn restart_images(&mut self) {
        let images: Vec<_> = self.connected_images.iter().copied().collect();
        let world = self.world.borrow();
        let Some(mut parsed) = world.main_document_mut() else {
            return;
        };
        for image in images {
            if crate::dom::tree::is_connected(&parsed.document.base, image.node)
                && crate::dom::tree::is_html_element(&parsed.document.base, image.node, "img")
            {
                parsed.document.base.restart_image(image.node);
            }
        }
    }

    pub(crate) fn set_viewport(&mut self, viewport: Viewport) {
        let scale_changed = self.viewport.device_scale_factor != viewport.device_scale_factor;
        self.viewport = viewport;
        self.apply_viewport();
        if scale_changed {
            self.restart_images();
        }
        self.settle_layout();
        // https://drafts.csswg.org/cssom-view/#evaluate-media-queries-and-report-changes
        // https://drafts.csswg.org/cssom-view/#run-the-resize-steps
        self.fire_js(super::js::JsRealm::report_media_changes);
        self.fire_js(super::js::JsRealm::report_visual_viewport_changes);
    }

    pub(crate) fn set_viewport_without_relayout(&mut self, viewport: Viewport) {
        self.viewport = viewport;
        self.world.borrow().win().viewport.set(viewport);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-getLayoutMetrics
    pub(crate) fn content_size(&mut self) -> (f32, f32) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "viewport sides are at most 4096, exactly representable"
        )]
        let mut content = (self.viewport.width as f32, self.viewport.height as f32);
        self.settle_layout();
        let world = self.world.borrow();
        let Some(mut parsed) = world.main_document_mut() else {
            return content;
        };
        let base = &mut parsed.document.base;
        // https://drafts.csswg.org/cssom-view/#scrolling-element
        let root = base.root_element();
        content.0 = content.0.max(root.scroll_width());
        content.1 = content.1.max(root.scroll_height());
        content
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    fn finish_streaming_document(&mut self, document: u32) {
        let pending = self
            .world
            .borrow()
            .doc()
            .state
            .parser_end_pending
            .contains(&document);
        if !pending || self.world.borrow().main_document_id() != Some(document) {
            return;
        }
        self.response.sniff_content_type();
        let charset = self.response.character_set;
        let content_type = self.response.content_type.clone();
        {
            let world = self.world.borrow();
            let Some(mut parsed) = world.main_document_mut() else {
                return;
            };
            parsed.character_set = charset;
            if let Some(header) = content_type.as_deref() {
                parsed.content_type = crate::xml::document_content_type(header);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode
            parsed.quirks_mode = match parsed.document.base.quirks_mode() {
                blitz_dom::StyleQuirksMode::Quirks => markup5ever::interface::QuirksMode::Quirks,
                blitz_dom::StyleQuirksMode::LimitedQuirks => {
                    markup5ever::interface::QuirksMode::LimitedQuirks
                }
                blitz_dom::StyleQuirksMode::NoQuirks => {
                    markup5ever::interface::QuirksMode::NoQuirks
                }
            };
            crate::dom::forms::initialize_controls(&mut parsed);
        }
        self.stream_guard = None;
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.parser_active = false;
            doc.state.parser_end_pending.remove(&document);
        }
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
        self::parser::drain_inserted(&self.world, document);
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#scroll-to-fragid
        self.update_url_target();
        // https://w3c.github.io/webappsec-csp/#should-block-inline
        // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
        self.check_parser_handler_attributes();
        self.deliver_mutations();
        self.fire_document_end();
        let _ = self.check_load();
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    fn finish_parse(&mut self) {
        if !self.parser_eof {
            return;
        }
        self.adopt_js_work();
        let Some(ActiveParse { buffer, delay }) = self.active_parse.take() else {
            return;
        };
        drop(delay);
        self.response.sniff_content_type();
        // https://html.spec.whatwg.org/multipage/parsing.html#xml-parser
        // https://mimesniff.spec.whatwg.org/#xml-mime-type
        let parsed = if let Some(content_type) = self
            .response
            .content_type
            .as_deref()
            .and_then(crate::xml::navigated_content_type)
        {
            let mut parsed =
                crate::xml::parse_navigated(&buffer, content_type, self.blitz_config());
            parsed.character_set = self.response.character_set;
            if let Some(header) = self.response.content_type.as_deref() {
                parsed.content_type = crate::xml::document_content_type(header);
            }
            parsed
        } else {
            // https://mimesniff.spec.whatwg.org/#sniffing-a-mime-type
            // https://html.spec.whatwg.org/multipage/rendering.html#the-pre-element
            let plain = self
                .response
                .content_type
                .as_deref()
                .and_then(crate::sniff::extract_mime_type)
                .is_some_and(|mime| {
                    mime.split(';').next().is_some_and(|essence| {
                        essence.trim_ascii().eq_ignore_ascii_case("text/plain")
                    })
                });
            let markup = if plain {
                let escaped = buffer
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                format!("<pre>\n{escaped}</pre>")
            } else {
                buffer
            };
            let mut parsed = crate::parse_html(&markup, self.blitz_config());
            parsed.character_set = self.response.character_set;
            // https://html.spec.whatwg.org/multipage/nav-history-apis.html#concept-document-content-type
            if let Some(header) = self.response.content_type.as_deref() {
                parsed.content_type = crate::xml::document_content_type(header);
            }
            parsed
        };
        if !self.install_parsed(parsed) {
            self.world.borrow().doc_mut().parser_active = false;
            self.record_event(RendererEvent::ScriptFailed);
            return;
        }
        self.deliver_mutations();
        self.resume_scripts();
    }

    // https://w3c.github.io/webappsec-csp/#should-block-inline
    // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-content-attributes
    fn check_parser_handler_attributes(&mut self) {
        let handlers: Vec<(crate::dom::tree::NodeId, String)> = {
            let world = self.world.borrow();
            let Some(parsed) = world.main_document() else {
                return;
            };
            let base = &parsed.document.base;
            let document = parsed.id;
            let mut handlers = Vec::new();
            let mut stack = vec![base.root_node().id];
            while let Some(node) = stack.pop() {
                let Some(tree) = base.get_node(node) else {
                    continue;
                };
                stack.extend(tree.children.iter().copied());
                let Some(element) = tree.data.downcast_element() else {
                    continue;
                };
                let id = crate::dom::tree::NodeId { document, node };
                for attribute in element.attrs.iter() {
                    if !attribute.name.ns.is_empty() {
                        continue;
                    }
                    let name = attribute.name.local.as_str();
                    let Some(typ) = name.strip_prefix("on") else {
                        continue;
                    };
                    if typ.is_empty()
                        || !typ.chars().all(|character| {
                            character.is_ascii_lowercase() || character.is_ascii_digit()
                        })
                        || attribute.value.trim().is_empty()
                    {
                        continue;
                    }
                    handlers.push((id, attribute.value.clone()));
                }
            }
            handlers
        };
        for (id, source) in handlers {
            let violations =
                crate::js::handler_attribute_violations(&self.world.borrow(), id, &source);
            if violations.is_empty() {
                continue;
            }
            let repeated = self
                .world
                .borrow()
                .doc_mut()
                .state
                .reported_handlers
                .insert((id, source.clone()), source.clone())
                .is_some_and(|previous| previous == source);
            if repeated {
                continue;
            }
            self.fire_csp_violations(id, &violations);
        }
    }

    fn resume_scripts(&mut self) {
        let _turn = self.js.as_ref().map(crate::js::JsRealm::enter_turn);
        if self.run_scripts() {
            return;
        }
        self.world.borrow().doc_mut().parser_active = false;
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#scroll-to-fragid
        self.update_url_target();
        self.check_parser_handler_attributes();
        self.deliver_mutations();
        self.fire_document_end();
        let _ = self.check_load();
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#pending-parsing-blocking-script
    fn resume_unblocked_parser(&mut self) {
        if let Some(document) = self.streaming_document() {
            self.drive_streaming_parser(document);
        } else {
            self.resume_scripts();
        }
    }

    // https://w3c.github.io/webappsec-csp/#meta-element
    fn apply_meta_csp(&mut self, id: crate::dom::tree::NodeId) {
        self.world.borrow_mut().apply_meta_policy(id);
    }

    pub(in crate::document) fn inline_script_violations(
        &self,
        source: &str,
        id: crate::dom::tree::NodeId,
    ) -> Vec<crate::csp::Violation> {
        let world = self.world.borrow();
        let doc = world.doc();
        let slot = doc.state.nonce_slots.get(&id).map(String::as_str);
        let parser_inserted = doc.state.parser_inserted.contains(&id);
        let (nonce, nonceable) = world.document(id).map_or_else(
            || (String::new(), false),
            |parsed| crate::csp::element_nonce(&parsed.document.base, id.node, slot),
        );
        let mut violations = doc.policy.csp.check_inline(
            &self.url,
            &crate::csp::InlineScript {
                source,
                nonce: &nonce,
                nonceable,
                parser_inserted,
                kind: crate::csp::InlineKind::Script,
            },
        );
        for violation in &mut violations {
            // https://w3c.github.io/webappsec-csp/#report-violation
            violation.element = Some(id.to_raw());
        }
        violations
    }

    fn navigation_script_violations(
        policy: &crate::csp::List,
        document_url: &Url,
        source: &str,
    ) -> Vec<crate::csp::Violation> {
        policy.check_inline(
            document_url,
            &crate::csp::InlineScript {
                source,
                nonce: "",
                nonceable: false,
                parser_inserted: false,
                kind: crate::csp::InlineKind::Navigation,
            },
        )
    }

    pub(in crate::document) fn script_url_violations(
        &self,
        url: &Url,
        id: crate::dom::tree::NodeId,
    ) -> Vec<crate::csp::Violation> {
        let world = self.world.borrow();
        let doc = world.doc();
        let slot = doc.state.nonce_slots.get(&id).map(String::as_str);
        let parser_inserted = doc.state.parser_inserted.contains(&id);
        let (nonce, integrity) = world.document(id).map_or_else(
            || (String::new(), String::new()),
            |parsed| {
                let (nonce, _) = crate::csp::element_nonce(&parsed.document.base, id.node, slot);
                let integrity = crate::dom::tree::attr(&parsed.document.base, id.node, "integrity")
                    .unwrap_or_default()
                    .to_owned();
                (nonce, integrity)
            },
        );
        doc.policy.csp.check_request(
            &doc.origin,
            &doc.document_url,
            url,
            crate::csp::Destination::Script,
            Some(crate::csp::ScriptRequest {
                nonce: &nonce,
                parser_inserted,
                integrity: &integrity,
            }),
        )
    }

    pub(crate) fn document_node(&self) -> Option<crate::dom::tree::NodeId> {
        self.world
            .borrow()
            .with_main_document(|parsed| crate::dom::tree::NodeId {
                document: parsed.id,
                node: parsed.document.base.root_node().id,
            })
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    fn next_parse_step(&mut self) -> Option<ParseStep> {
        let world = self.world.borrow();
        let Some(parsed) = world.main_document() else {
            self.parse_walk = None;
            return None;
        };
        let base = &parsed.document.base;
        let document = parsed.id;
        let generation = parsed.document.tree_generation();
        let root = base.root_node().id;
        let walk = self.parse_walk.get_or_insert_with(|| ParseWalk {
            document,
            generation,
            stack: vec![root],
        });
        if walk.document != document || walk.generation != generation {
            walk.document = document;
            walk.generation = generation;
            walk.stack.clear();
            walk.stack.push(root);
        }
        while let Some(id) = walk.stack.pop() {
            let Some(node) = base.get_node(id) else {
                continue;
            };
            walk.stack.extend(node.children.iter().rev().copied());
            let node_id = crate::dom::tree::NodeId { document, node: id };
            // https://html.spec.whatwg.org/multipage/semantics.html#meta-referrer
            let referrer_meta = crate::dom::tree::is_html_element(base, id, "meta")
                && crate::dom::tree::attr(base, id, "name")
                    .is_some_and(|name| name.eq_ignore_ascii_case("referrer"));
            if referrer_meta || crate::csp::meta_policy(base, id).is_some() {
                return Some(ParseStep::Meta(node_id));
            }
            // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#document-base-url
            if crate::dom::tree::is_html_element(base, id, "base")
                && crate::dom::tree::attr(base, id, "href").is_some()
            {
                return Some(ParseStep::Base(node_id));
            }
            // https://html.spec.whatwg.org/multipage/scripting.html#parser-inserted
            if crate::dom::tree::is_html_element(base, id, "script")
                && !world.doc().sandbox.scripts_disabled()
                && world.is_parser_inserted(node_id)
            {
                return Some(ParseStep::Script(node_id));
            }
        }
        self.parse_walk = None;
        None
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#pending-parsing-blocking-script
    // https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intext
    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    fn run_scripts(&mut self) -> bool {
        self.running_scripts += 1;
        let blocked = self.run_scripts_inner();
        self.running_scripts -= 1;
        blocked
    }

    fn run_scripts_inner(&mut self) -> bool {
        let mut parse_base = self.fallback_base_url();
        let mut base_seen = false;
        let _turn = self.js.as_ref().map(crate::js::JsRealm::enter_turn);
        while let Some(step) = self.next_parse_step() {
            let id = match step {
                ParseStep::Base(id) => {
                    if !base_seen {
                        base_seen = true;
                        // https://w3c.github.io/webappsec-csp/#is-base-allowed-for-document
                        if let Some(resolved) = self.world.borrow_mut().apply_base_element(id) {
                            parse_base = resolved;
                        }
                    }
                    continue;
                }
                ParseStep::Meta(id) => {
                    self.world.borrow_mut().apply_meta_referrer(id);
                    self.apply_meta_csp(id);
                    continue;
                }
                ParseStep::Script(id) => id,
            };
            if !self.ensure_js_ok() {
                return false;
            }
            if !self.executed_scripts.insert(id) {
                continue;
            }
            let launched = self.dynamic_script_launched(id);
            // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
            if let Some(mut parsed) = self.world.borrow().document_mut(id) {
                parsed.document.mark_script_started(id.node);
            }
            // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
            self.adopt_pending_frames_before_node(Some(id));
            self.deliver_mutations();
            let script = crate::js::script_at(&self.world.borrow(), id);
            match script {
                Some(crate::js::Script::Classic(crate::js::ScriptElementSource::Inline {
                    source,
                    line,
                })) => {
                    let violations = self.inline_script_violations(&source, id);
                    if !violations.is_empty() {
                        self.fire_csp_violations(id, &violations);
                    }
                    if crate::csp::blocks(&violations) {
                        continue;
                    }
                    let filename = self.url.as_str().to_owned();
                    self.eval_classic(&source, Some(id), line, &filename);
                }
                Some(crate::js::Script::Classic(crate::js::ScriptElementSource::Src(src))) => {
                    // https://html.spec.whatwg.org/multipage/scripting.html#attr-script-async
                    let mode = crate::js::parser_script_mode(&self.world.borrow(), id);
                    if mode == crate::js::ParserScriptMode::Deferred && !launched {
                        let world = self.world.borrow();
                        let mut doc = world.doc_mut();
                        doc.state.deferred_parser_scripts.push(id);
                        doc.state
                            .classic_script_results
                            .insert(id, crate::js::world::ClassicScriptResult::Pending);
                    }
                    if self.start_src_script(id, &src, launched, &parse_base, mode) {
                        return true;
                    }
                }
                Some(crate::js::Script::Module(source)) => {
                    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
                    self.world
                        .borrow()
                        .doc_mut()
                        .state
                        .deferred_parser_scripts
                        .push(id);
                    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
                    self.prepare_deferred_module(id, &source);
                }
                Some(crate::js::Script::ImportMap(crate::js::ScriptElementSource::Inline {
                    source,
                    ..
                })) => {
                    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
                    let violations = self.inline_script_violations(&source, id);
                    if !violations.is_empty() {
                        self.fire_csp_violations(id, &violations);
                    }
                    if crate::csp::blocks(&violations) {
                        continue;
                    }
                    if let Ok(map) = crate::js::modules::ImportMap::parse(&source, &parse_base) {
                        self.world.borrow().doc_mut().import_map.merge(map);
                    }
                }
                Some(crate::js::Script::ImportMap(crate::js::ScriptElementSource::Src(_))) => {
                    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
                    self.tasks.push(
                        crate::task_queue::TaskSource::DomManipulation,
                        Task::NodeError(id),
                    );
                }
                None => {}
            }
        }
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
        self.adopt_pending_frames();
        false
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    fn dynamic_script_launched(&self, id: crate::dom::tree::NodeId) -> bool {
        self.world
            .borrow()
            .document(id)
            .is_some_and(|parsed| parsed.document.script_already_started(id.node))
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    fn start_src_script(
        &mut self,
        id: crate::dom::tree::NodeId,
        src: &str,
        launched: bool,
        base: &Url,
        mode: crate::js::ParserScriptMode,
    ) -> bool {
        if launched {
            return false;
        }
        let run = crate::js::parser_run_mode(mode);
        let deferred = run == crate::js::world::ScriptRunMode::WhenDocumentFinishedParsing;
        let Ok(url) = Self::resolve_script_url(base, src) else {
            if deferred {
                self.reject_parser_deferred_script(id);
            }
            return false;
        };
        let violations = self.script_url_violations(&url, id);
        if !violations.is_empty() {
            self.fire_csp_violations(id, &violations);
        }
        if crate::csp::blocks(&violations) {
            if deferred {
                self.reject_parser_deferred_script(id);
            }
            return false;
        }
        // https://html.spec.whatwg.org/multipage/scripting.html#pending-parsing-blocking-script
        let blocking = mode == crate::js::ParserScriptMode::Blocking;
        if blocking {
            self.world.borrow().doc_mut().state.pending_blocking_script = Some(id);
        }
        let options = self.world.borrow().subresource_options(id);
        let mut dial = QueuedDial::new(
            DialContext::ClassicScript { element: id, run },
            crate::protocol::RequestPolicy::ClassicScript {
                crossorigin: crate::protocol::cross_origin(options.crossorigin),
            },
            &url,
            &self.dial_initiator(),
        );
        dial.req.referrer = crate::protocol::ReferrerRequest::Client {
            url: self.referrer_url(),
        };
        dial.req.referrer_policy = options
            .referrer_policy
            .map(crate::protocol::referrer_policy)
            .or(self.world.borrow().doc().policy.referrer_policy)
            .unwrap_or_default();
        dial.req.csp = Some(Box::new(
            self.redirect_gate(crate::csp::Destination::Script),
        ));
        dial.integrity = self.script_integrity(id);
        self.queue_dial(dial);
        blocking
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-element
    fn reject_parser_deferred_script(&mut self, id: crate::dom::tree::NodeId) {
        self.world
            .borrow()
            .doc_mut()
            .state
            .classic_script_results
            .insert(id, crate::js::world::ClassicScriptResult::Failed);
    }

    // https://www.w3.org/TR/SRI/#parse-metadata
    fn script_integrity(&self, id: crate::dom::tree::NodeId) -> Option<String> {
        let world = self.world.borrow();
        world.document(id).and_then(|parsed| {
            crate::dom::tree::attr(&parsed.document.base, id.node, "integrity").map(str::to_owned)
        })
    }

    pub(in crate::document) fn resolve_dial_url(&self, spec: &str) -> Result<Url, TabError> {
        let url = self
            .resolve_frame_url(spec)
            .ok_or_else(|| TabError::InvalidUrl { spec: spec.into() })?;
        // https://fetch.spec.whatwg.org/#scheme-fetch
        if url.scheme() != "http" && url.scheme() != "https" && url.scheme() != "data" {
            return Err(TabError::InvalidUrl { spec: spec.into() });
        }
        Ok(url)
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#concept-origin
    // https://fetch.spec.whatwg.org/#concept-request-origin
    pub(crate) fn dial_initiator(&self) -> url::Origin {
        self.world.borrow().doc().origin.clone()
    }

    // https://w3c.github.io/hr-time/#dom-performance-now
    fn performance_now(&self) -> f64 {
        self.world.borrow().hr_now()
    }

    // https://w3c.github.io/hr-time/#dfn-time-origin
    pub(crate) fn begin_navigation(&mut self) {
        self.nav_start = Some(self.world.borrow().runtime.clock.monotonic());
    }

    // https://w3c.github.io/hr-time/#dfn-time-origin
    pub(crate) fn reset_time_origin(&mut self) {
        self.world.borrow_mut().reset_time_origin();
    }

    // https://fetch.spec.whatwg.org/#concept-tao-check
    fn timing_allow_origin_passed(&self, outcome: &crate::protocol::DialOutcome) -> bool {
        if !outcome.crossed_origin {
            return true;
        }
        let origin = self.world.borrow().doc().origin.ascii_serialization();
        outcome.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("timing-allow-origin")
                && value.split(',').any(|part| {
                    let token = part.trim();
                    token == "*" || (origin != "null" && token == origin)
                })
        })
    }

    // https://w3c.github.io/resource-timing/#dfn-add-a-performanceresourcetiming-entry
    fn queue_resource_timing(
        &mut self,
        outcome: &crate::protocol::DialOutcome,
        initiator_type: &str,
        timing: DialTiming,
        encoded_body_size: u64,
    ) {
        let name = outcome.final_url.to_string();
        let response_status = outcome.status;
        let tao_passed = self.timing_allow_origin_passed(outcome);
        self.fire_js(|js| {
            js.queue_resource_timing(crate::js::ResourceTiming {
                name: &name,
                initiator_type,
                start_time: timing.start,
                end_time: timing.end,
                response_status,
                encoded_body_size,
                decoded_body_size: encoded_body_size,
                tao_passed,
            })
        });
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-initiatortype
    fn queue_classic_script_timing(
        &mut self,
        outcome: &crate::protocol::DialOutcome,
        timing: DialTiming,
    ) {
        let encoded = match &outcome.body {
            crate::protocol::ResponseBody::Bytes(body) => body.len() as u64,
            crate::protocol::ResponseBody::Undecodable
            | crate::protocol::ResponseBody::Streamed(_) => 0,
        };
        self.queue_resource_timing(outcome, "script", timing, encoded);
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-initiatortype
    fn subresource_initiator(destination: Option<crate::csp::Destination>) -> &'static str {
        match destination {
            Some(crate::csp::Destination::Img) => "img",
            Some(crate::csp::Destination::StyleSheet) => "link",
            Some(crate::csp::Destination::Font) => "css",
            Some(
                crate::csp::Destination::Connect
                | crate::csp::Destination::Script
                | crate::csp::Destination::Frame
                | crate::csp::Destination::Worker,
            )
            | None => "other",
        }
    }

    // https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer
    pub(crate) fn referrer_url(&self) -> Url {
        self.world.borrow().doc().referrer_url.clone()
    }

    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#document-base-url
    pub(crate) fn base_url(&self) -> Url {
        // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#fallback-base-url
        self.world.borrow().main_base_url()
    }

    // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#fallback-base-url
    fn fallback_base_url(&self) -> Url {
        let world = self.world.borrow();
        let base_url = world.doc().base_url.clone();
        base_url.unwrap_or_else(|| self.url.clone())
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    fn resolve_script_url(base: &Url, spec: &str) -> Result<Url, TabError> {
        let url = Url::parse(spec)
            .or_else(|_| base.join(spec))
            .map_err(|_| TabError::InvalidUrl { spec: spec.into() })?;
        if !matches!(url.scheme(), "http" | "https" | "data") {
            return Err(TabError::InvalidUrl { spec: spec.into() });
        }
        Ok(url)
    }

    fn finish_js_fetch_dial(
        &mut self,
        id: crate::js::JsFetchId,
        realm: crate::task_queue::RealmId,
        redirected: bool,
        request_url: &Url,
        outcome: DialOutcome,
    ) {
        self.record_event(RendererEvent::Fetch {
            status: outcome.status,
        });
        // https://w3c.github.io/webappsec-csp/#should-block-response
        let blocked = redirected
            && self.response_url_blocked(
                &outcome.final_url,
                request_url,
                crate::csp::Destination::Connect,
                None,
            );
        if blocked {
            // https://fetch.spec.whatwg.org/#concept-response-body
            if let crate::protocol::ResponseBody::Streamed(stream) = outcome.body {
                self.services.cancel_stream(stream);
            }
            self.settle_js_fetch(id, realm, None);
        } else {
            self.settle_js_fetch(id, realm, Some(outcome));
        }
    }

    pub(in crate::document) fn finish_dial(&mut self, done: CompletedDial) {
        let CompletedDial {
            context,
            outcome,
            req,
            started,
            ancestors,
            integrity,
        } = done;
        // https://w3c.github.io/resource-timing/#sec-resource-timing
        let timing = DialTiming::new(started, self.performance_now());
        let redirected = outcome.final_url != req.url;
        // https://cookiestore.spec.whatwg.org/#process-cookie-changes
        let cookies_stored = outcome.cookies_stored;
        match context {
            DialContext::JsFetch { id, realm } => {
                self.finish_js_fetch_dial(id, realm, redirected, &req.url, outcome);
            }
            DialContext::ModuleScript { job, .. } => {
                self.finish_module_fetch(job, &req.url, outcome, integrity.as_deref());
            }
            DialContext::ClassicScript { element, run } => {
                self.finish_classic_script_dial(
                    element,
                    run,
                    &req.url,
                    &outcome,
                    timing,
                    integrity.as_deref(),
                );
            }
            DialContext::FrameLoad { embedder, sandbox } => {
                // https://w3c.github.io/webappsec-csp/#should-block-response
                if redirected
                    && let Some(embedder) = embedder
                    && let Some(gate) = req.csp.as_deref()
                    && self.note_frame_redirect(embedder, gate, &outcome.final_url, &req.url)
                {
                } else {
                    let url = outcome.final_url.clone();
                    self.world.borrow_mut().install_sandbox(sandbox);
                    self.commit_frame_response(&outcome, &url, embedder, &ancestors);
                }
            }
            DialContext::BlitzResource { id, .. } => {
                let cors_clean = req.policy.cors().mode == net::cors::RequestMode::Cors;
                if let Some(request) = self.blitz_requests.remove(&id) {
                    self.deliver_blitz_resource(&outcome, request, redirected, cors_clean, timing);
                }
            }
            DialContext::CspReport => {}
        }
        if cookies_stored {
            self.world.borrow().notify_cookie_changes();
            self.fire_js(crate::js::JsRealm::process_cookie_changes);
        }
        self.adopt_js_work();
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#fetch-a-classic-script
    fn finish_classic_script_dial(
        &mut self,
        element: crate::dom::tree::NodeId,
        run: crate::js::world::ScriptRunMode,
        request_url: &Url,
        outcome: &DialOutcome,
        timing: DialTiming,
        integrity: Option<&str>,
    ) {
        self.record_event(RendererEvent::Fetch {
            status: outcome.status,
        });
        let unblocks_parser = self
            .world
            .borrow()
            .doc()
            .state
            .pending_blocking_script
            .is_none_or(|waiting| waiting == element);
        if unblocks_parser {
            self.world.borrow().doc_mut().state.pending_blocking_script = None;
        }
        // https://w3c.github.io/webappsec-csp/#should-block-response
        let blocked = outcome.final_url != *request_url
            && self.response_url_blocked(
                &outcome.final_url,
                request_url,
                crate::csp::Destination::Script,
                Some(element),
            );
        // https://www.w3.org/TR/SRI/#verify-integrity
        let body = match &outcome.body {
            crate::protocol::ResponseBody::Bytes(body) => Some(body.as_slice()),
            crate::protocol::ResponseBody::Undecodable
            | crate::protocol::ResponseBody::Streamed(_) => None,
        };
        let integrity_ok = integrity.is_none_or(|metadata| {
            body.is_some_and(|body| crate::csp::integrity_verifies(metadata, body))
        });
        // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
        let mime_ok = crate::js::classic_script_mime(outcome.content_type.as_deref());
        // https://w3c.github.io/resource-timing/#resources-included-in-the-performanceresourcetiming-interface
        if !blocked {
            self.queue_classic_script_timing(outcome, timing);
        }
        let ready = if !blocked
            && integrity_ok
            && mime_ok
            && let Some(body) = body
            && (200..300).contains(&outcome.status)
        {
            Some((
                String::from_utf8_lossy(body).into_owned(),
                outcome.final_url.to_string(),
            ))
        } else {
            None
        };
        match run {
            crate::js::world::ScriptRunMode::WhenDocumentFinishedParsing => {
                let state = match ready {
                    Some((source, filename)) => {
                        crate::js::world::ClassicScriptResult::Ready { source, filename }
                    }
                    None => crate::js::world::ClassicScriptResult::Failed,
                };
                self.world
                    .borrow()
                    .doc_mut()
                    .state
                    .classic_script_results
                    .insert(element, state);
                self.finish_deferred_document_end();
            }
            // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-in-order-as-soon-as-possible
            crate::js::world::ScriptRunMode::InOrder => {
                let state = match ready {
                    Some((source, filename)) => {
                        crate::js::world::ClassicScriptResult::Ready { source, filename }
                    }
                    None => crate::js::world::ClassicScriptResult::Failed,
                };
                self.world
                    .borrow()
                    .doc_mut()
                    .state
                    .classic_script_results
                    .insert(element, state);
                self.run_in_order_scripts();
            }
            crate::js::world::ScriptRunMode::WhenReady => {
                if let Some((source, filename)) = ready {
                    self.with_neutralized_document(element, |this| {
                        this.eval_classic(&source, Some(element), 1, &filename);
                    });
                    self.fire_js(|js| js.fire_node_load(element));
                } else {
                    self.fire_js(|js| js.fire_node_error(element));
                }
                if unblocks_parser {
                    self.resume_unblocked_parser();
                }
            }
        }
    }

    // https://w3c.github.io/webappsec-csp/#frame-ancestors-navigation-response
    fn commit_frame_response(
        &mut self,
        outcome: &DialOutcome,
        url: &Url,
        embedder: Option<FrameId>,
        ancestors: &[Url],
    ) {
        let head = ResponseHead::http(
            outcome.status,
            url.clone(),
            outcome.content_type.clone(),
            &outcome.headers,
        );
        let policy = &head.source.policy().csp;
        self.set_reporting_endpoints(head.source.reporting_endpoints());
        if embedder.is_some()
            && !ancestors.is_empty()
            && self.note_frame_ancestors_block(embedder, url, policy, ancestors)
        {
            return;
        }
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#event-frameNavigated
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#resetBCName
        let outgoing_name = {
            let shared = self.shared.lock();
            crate::protocol::ContextName::parse(shared.tree.name(self.frame))
        };
        self.record_event(RendererEvent::Browser(BrowserEvent::Navigated {
            url: url.to_string(),
            outgoing_name,
        }));
        let crate::protocol::ResponseBody::Bytes(body) = &outcome.body else {
            return;
        };
        // https://html.spec.whatwg.org/multipage/document-lifecycle.html#creating-and-initializing-a-document-object
        self.set_document_referrer(outcome.referrer.clone());
        self.install_frame_response(&head, body, None);
    }

    fn deliver_blitz_resource(
        &mut self,
        outcome: &DialOutcome,
        request: BlitzRequest,
        redirected: bool,
        cors_clean: bool,
        timing: DialTiming,
    ) {
        let destination = request.destination;
        let blocked = redirected
            && destination.is_some_and(|destination| {
                self.response_url_blocked(&outcome.final_url, &request.key.url, destination, None)
            });
        let body = match &outcome.body {
            crate::protocol::ResponseBody::Bytes(body) => Some(body.as_slice()),
            crate::protocol::ResponseBody::Undecodable
            | crate::protocol::ResponseBody::Streamed(_) => None,
        };
        // https://w3c.github.io/resource-timing/#resources-included-in-the-performanceresourcetiming-interface
        if !blocked {
            self.queue_resource_timing(
                outcome,
                Self::subresource_initiator(destination),
                timing,
                body.map_or(0, |body| body.len() as u64),
            );
        }
        let succeeded = !blocked && (200..300).contains(&outcome.status) && body.is_some();
        // https://fetch.spec.whatwg.org/#concept-request-response-tainting
        // https://html.spec.whatwg.org/multipage/canvas.html#the-image-argument
        let origin_clean = cors_clean || !outcome.crossed_origin;
        if succeeded
            && let Some(body) = body
            && !destination.is_some_and(crate::csp::Destination::is_image)
        {
            self.subresource_bytes.insert(
                (request.key.url.clone(), request.key.crossorigin),
                body.to_vec(),
            );
        }
        // https://w3c.github.io/webappsec-referrer-policy/#integration-with-css
        if destination == Some(crate::csp::Destination::StyleSheet)
            && !blocked
            && (200..300).contains(&outcome.status)
        {
            let inherited = self
                .world
                .borrow()
                .doc()
                .policy
                .referrer_policy
                .unwrap_or_default();
            let policy = net::ReferrerPolicy::from_header(
                outcome
                    .headers
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case("referrer-policy"))
                    .map(|(_, value)| value.as_str()),
            )
            .unwrap_or(inherited);
            let final_url = &outcome.final_url;
            self.style_policies.insert(final_url.to_string(), policy);
            if &request.key.url != final_url {
                self.style_policies
                    .insert(request.key.url.to_string(), policy);
            }
        }
        if !succeeded {
            self.fail_blitz_request(request);
            return;
        }
        self.blitz_response_pending = true;
        Box::new(request.handler).response(
            outcome.final_url.to_string(),
            blitz_traits::net::Bytes::from(body.unwrap_or_default().to_vec()),
            blitz_traits::net::ResponseInfo { origin_clean },
        );
    }

    pub(in crate::document) fn fail_dial(&mut self, fail: DialContext) {
        self.record_event(RendererEvent::FetchFailed);
        match fail {
            DialContext::JsFetch { id, realm } => {
                self.settle_js_fetch(id, realm, None);
            }
            DialContext::ModuleScript { job, .. } => {
                self.fail_module_job(job, crate::js::modules::DynamicImportError::Fetch);
            }
            DialContext::ClassicScript { element, run } => {
                let unblocks_parser = self
                    .world
                    .borrow()
                    .doc()
                    .state
                    .pending_blocking_script
                    .is_none_or(|waiting| waiting == element);
                if unblocks_parser {
                    self.world.borrow().doc_mut().state.pending_blocking_script = None;
                }
                match run {
                    crate::js::world::ScriptRunMode::WhenDocumentFinishedParsing => {
                        self.world
                            .borrow()
                            .doc_mut()
                            .state
                            .classic_script_results
                            .insert(element, crate::js::world::ClassicScriptResult::Failed);
                        self.finish_deferred_document_end();
                    }
                    crate::js::world::ScriptRunMode::InOrder => {
                        self.world
                            .borrow()
                            .doc_mut()
                            .state
                            .classic_script_results
                            .insert(element, crate::js::world::ClassicScriptResult::Failed);
                        self.run_in_order_scripts();
                    }
                    crate::js::world::ScriptRunMode::WhenReady => {
                        self.fire_js(|js| js.fire_node_error(element));
                        if unblocks_parser {
                            self.resume_unblocked_parser();
                        }
                    }
                }
            }
            DialContext::FrameLoad { .. } | DialContext::CspReport => {}
            DialContext::BlitzResource { id, .. } => {
                if let Some(request) = self.blitz_requests.remove(&id) {
                    self.fail_blitz_request(request);
                }
            }
        }
        // https://cookiestore.spec.whatwg.org/#process-cookie-changes
        self.world.borrow().notify_cookie_changes();
        self.fire_js(crate::js::JsRealm::process_cookie_changes);
        self.adopt_js_work();
    }

    fn scroll_animation_active(&self) -> bool {
        let world = self.world.borrow();
        world
            .main_document()
            .is_some_and(|parsed| parsed.document.base.has_scroll_animation())
    }

    // https://drafts.csswg.org/css-animations-1/#events
    fn css_animation_active(&self) -> bool {
        let world = self.world.borrow();
        world
            .main_document()
            .is_some_and(|parsed| parsed.document.base.has_finishing_css_animations())
    }

    // https://drafts.csswg.org/cssom-view/#run-the-scroll-steps
    fn adopt_scroll_events(&mut self) {
        let events = {
            let world = self.world.borrow();
            match world.main_document_mut() {
                Some(mut parsed) => parsed.document.base.take_pending_scroll_events(),
                None => Vec::new(),
            }
        };
        if self.ui_events.push_scroll(events) {
            self.tasks.push(
                crate::task_queue::TaskSource::UserInteraction,
                Task::ScrollEvents,
            );
        }
    }

    // https://drafts.csswg.org/css-animations-1/#events
    fn adopt_animation_events(&mut self) {
        let events = {
            let world = self.world.borrow();
            match world.main_document_mut() {
                Some(mut parsed) => parsed.document.base.take_pending_animation_events(),
                None => Vec::new(),
            }
        };
        if self.ui_events.push_animation(events) {
            self.tasks.push(
                crate::task_queue::TaskSource::DomManipulation,
                Task::AnimationEvents,
            );
        }
    }

    fn settle_layout(&mut self) -> Option<u32> {
        let passes = {
            let world = self.world.borrow();
            let mut parsed = world.main_document_mut()?;
            crate::render::resolve_until_settled(
                &mut parsed.document.base,
                world.runtime.animation_seconds(),
            )
        };
        if passes > 0 {
            self.bump_layout_epoch();
        }
        Some(passes)
    }

    fn settle_blitz_layout(&mut self) {
        let Some(passes) = self.settle_layout() else {
            return;
        };
        #[cfg(test)]
        {
            self.blitz_resolve_passes += u64::from(passes);
        }
        #[cfg(not(test))]
        let _ = passes;
        self.note_linked_stylesheets();
        self.drain_image_settlements();
        let settled: Vec<(u64, Vec<usize>, bool)> = {
            let world = self.world.borrow();
            let Some(mut parsed) = world.main_document_mut() else {
                return;
            };
            parsed
                .document
                .base
                .take_pending_font_face_events()
                .into_iter()
                .map(|event| {
                    let loaded = matches!(
                        event.status,
                        blitz_dom::font_face_events::FontFaceLoadStatus::Loaded
                    );
                    (event.sheet, event.path, loaded)
                })
                .collect()
        };
        if !settled.is_empty() {
            let apply = |js: &crate::js::JsRealm| {
                for (sheet, path, loaded) in &settled {
                    js.font_face_settled(*sheet, path.clone(), *loaded)?;
                }
                Ok(())
            };
            self.fire_js(apply);
            let failed = self
                .isolated_js
                .values()
                .map(|(_, realm)| apply(realm).is_err())
                .fold(false, |any, failed| any | failed);
            if failed {
                self.record_event(RendererEvent::ScriptFailed);
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element
    // https://drafts.csswg.org/cssom-view/#dom-window-innerwidth
    pub(crate) fn layout_epoch(&self) -> u64 {
        self.layout_epoch
    }

    pub(crate) fn bump_layout_epoch(&mut self) {
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
    }

    pub(crate) fn frame_viewport_epoch(&self) -> u64 {
        self.parent_layout_epoch
    }

    pub(crate) fn set_frame_viewport_epoch(&mut self, epoch: u64) {
        self.parent_layout_epoch = epoch;
    }

    #[cfg(test)]
    pub(crate) fn blitz_resolve_passes(&self) -> u64 {
        self.blitz_resolve_passes
    }

    #[cfg(test)]
    pub(crate) fn reset_blitz_resolve_passes(&mut self) {
        self.blitz_resolve_passes = 0;
    }

    // https://html.spec.whatwg.org/multipage/images.html#updating-the-image-data
    fn pump_blitz_messages(&mut self) {
        let arrived = self.blitz_response_pending;
        {
            let world = self.world.borrow();
            if let Some(mut parsed) = world.main_document_mut() {
                parsed.document.base.handle_messages();
            }
        }
        self.blitz_response_pending = false;
        if arrived {
            self.bump_layout_epoch();
        }
    }

    // https://html.spec.whatwg.org/multipage/links.html#link-type-modulepreload
    pub(super) fn note_modulepreloads(&mut self) {
        let (generation, arrivals) = {
            let world = self.world.borrow();
            let Some(parsed) = world.main_document() else {
                return;
            };
            let base = &parsed.document.base;
            let generation = parsed.document.tree_generation();
            if generation == self.modulepreload_generation {
                return;
            }
            let document = parsed.id;
            let root = base.root_node().id;
            let mut stack = vec![root];
            let mut arrivals = Vec::new();
            while let Some(id) = stack.pop() {
                let Some(node) = base.get_node(id) else {
                    continue;
                };
                stack.extend(node.children.iter().rev().copied());
                if !crate::dom::tree::is_html_element(base, id, "link")
                    || !crate::dom::tree::is_connected(base, id)
                {
                    continue;
                }
                let rel = crate::dom::tree::attr(base, id, "rel").unwrap_or("");
                if !rel
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("modulepreload"))
                {
                    continue;
                }
                let Some(url) = crate::dom::tree::attr(base, id, "href")
                    .and_then(|href| base.resolve_url(href))
                else {
                    continue;
                };
                arrivals.push((
                    crate::dom::tree::NodeId { document, node: id },
                    url.to_string(),
                ));
            }
            (generation, arrivals)
        };
        self.modulepreload_generation = generation;
        for (element, href) in arrivals {
            if self.modulepreload_links.get(&element) == Some(&href) {
                continue;
            }
            let Ok(url) = Url::parse(&href) else {
                continue;
            };
            self.modulepreload_links.insert(element, href);
            let realm = self.world.borrow().realm_id();
            let inputs = self.with_module_root(Some(element), |this| {
                crate::js::modules::module_fetch_inputs(&this.world.borrow(), url.as_str())
            });
            self.start_module_job(
                realm,
                inputs,
                crate::document::modules::ModuleContinuation::Preload { element },
                Some(element),
                crate::document::modules::ModuleRoot::External(url),
                false,
            );
        }
    }

    // https://html.spec.whatwg.org/multipage/semantics.html#the-link-element
    // https://html.spec.whatwg.org/multipage/links.html#link-type-stylesheet
    fn note_linked_stylesheets(&mut self) {
        let (generation, arrivals, stale) = {
            let world = self.world.borrow();
            let Some(parsed) = world.main_document() else {
                return;
            };
            let base = &parsed.document.base;
            let generation = base.stylesheet_generation();
            if generation == self.stylesheet_generation {
                return;
            }
            let document = parsed.id;
            let linked = |id: blitz_dom::NodeId| {
                crate::dom::tree::is_stylesheet_link(base, id)
                    && base.node_has_stylesheet(id)
                    && crate::dom::tree::is_connected(base, id)
            };
            let arrivals: Vec<(crate::dom::tree::NodeId, String)> = base
                .stylesheet_owner_nodes()
                .filter(|id| linked(*id))
                .filter_map(|id| {
                    crate::dom::tree::attr(base, id, "href")
                        .and_then(|href| base.resolve_url(href))
                        .map(|url| {
                            (
                                crate::dom::tree::NodeId { document, node: id },
                                url.as_str().to_owned(),
                            )
                        })
                })
                .collect();
            let stale: Vec<crate::dom::tree::NodeId> = self
                .linked_sheets
                .keys()
                .copied()
                .filter(|node| node.document != document || !linked(node.node))
                .collect();
            (generation, arrivals, stale)
        };
        self.stylesheet_generation = generation;
        for node in stale {
            self.linked_sheets.remove(&node);
        }
        for (element, url) in arrivals {
            if self.linked_sheets.get(&element) == Some(&url) {
                continue;
            }
            self.linked_sheets.insert(element, url);
            self.tasks.push(
                crate::task_queue::TaskSource::Networking,
                Task::NodeLoad(element),
            );
        }
    }

    pub(in crate::document) fn settle_js_fetch(
        &mut self,
        id: JsFetchId,
        realm: crate::task_queue::RealmId,
        outcome: Option<DialOutcome>,
    ) {
        self.fire_realm(realm, |js| js.finish_js_fetch(id, outcome));
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    fn fire_document_end(&mut self) {
        let ready_state = self.world.borrow().main_ready_state();
        if ready_state == ReadyState::Complete || self.dom_content_loaded_fired {
            return;
        }
        if ready_state == ReadyState::Loading {
            self.world
                .borrow_mut()
                .set_main_ready_state(ReadyState::Interactive);
            self.fire_js(crate::js::JsRealm::fire_ready_state_change);
            // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-document-write — a write during the "interactive" event opened a new document.
            if self.world.borrow().main_ready_state() != ReadyState::Interactive {
                return;
            }
        }
        // https://html.spec.whatwg.org/multipage/parsing.html#the-end
        self.advance_document_end();
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end — the deferred script list can still be fetching when the end steps start.
    fn advance_document_end(&mut self) {
        if self.dom_content_loaded_fired {
            return;
        }
        if !self.run_parser_deferred_scripts() {
            self.parser_end_waiting = true;
            return;
        }
        self.parser_end_waiting = false;
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#dom-document-write — a script in the deferred list opened a new document.
        if self.world.borrow().main_ready_state() != ReadyState::Interactive {
            return;
        }
        self.dom_content_loaded_fired = true;
        // https://html.spec.whatwg.org/multipage/parsing.html#the-end
        self.fire_js(crate::js::JsRealm::fire_dom_content_loaded);
        if self.world.borrow().main_ready_state() != ReadyState::Interactive {
            return;
        }
        self.adopt_js_work();
        self.record_event(RendererEvent::Browser(BrowserEvent::DomContentLoaded));
        // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
        self.adopt_pending_frames();
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end — a deferred script fetch settled while the list was waiting; the end steps run in their own task.
    fn finish_deferred_document_end(&mut self) {
        if !self.parser_end_waiting || self.pending_document_end {
            return;
        }
        self.pending_document_end = true;
        self.tasks.push(
            crate::task_queue::TaskSource::DomManipulation,
            Task::DocumentEnd,
        );
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
    fn run_parser_deferred_scripts(&mut self) -> bool {
        if self.running_deferred_scripts {
            return false;
        }
        self.running_deferred_scripts = true;
        let finished = self.run_parser_deferred_scripts_inner();
        self.running_deferred_scripts = false;
        finished
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
    fn run_parser_deferred_scripts_inner(&mut self) -> bool {
        loop {
            let Some(element) = self
                .world
                .borrow()
                .doc()
                .state
                .deferred_parser_scripts
                .first()
                .copied()
            else {
                return true;
            };
            let Some(finished) = self.run_deferred_classic_script(element) else {
                match self.deferred_module_step(element) {
                    DeferredScriptStep::Waiting => return false,
                    DeferredScriptStep::Skip => {
                        self.pop_deferred_parser_script();
                        continue;
                    }
                    DeferredScriptStep::Dynamic => {
                        self.pop_deferred_parser_script();
                        let run = crate::js::dynamic_script_run_mode(&self.world.borrow(), element);
                        self.queue_dynamic_script(element, run, None);
                        continue;
                    }
                    DeferredScriptStep::Ready(name) => {
                        self.deferred_modules
                            .retain(|module| module.element() != element);
                        self.pop_deferred_parser_script();
                        if self.element_in_document(element) {
                            self.eval_deferred_module(element, &name);
                        }
                        continue;
                    }
                    DeferredScriptStep::Failed => {
                        self.deferred_modules
                            .retain(|module| module.element() != element);
                        self.record_event(RendererEvent::ScriptFailed);
                        if self.element_in_document(element) {
                            self.tasks.push(
                                crate::task_queue::TaskSource::DomManipulation,
                                crate::document::Task::NodeError(element),
                            );
                        }
                        self.adopt_js_work();
                        self.pop_deferred_parser_script();
                        continue;
                    }
                }
            };
            if !finished {
                return false;
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
    fn run_deferred_classic_script(&mut self, element: crate::dom::tree::NodeId) -> Option<bool> {
        let result = {
            let world = self.world.borrow();
            match world.doc().state.classic_script_results.get(&element) {
                None => return None,
                Some(crate::js::world::ClassicScriptResult::Pending) => None,
                Some(crate::js::world::ClassicScriptResult::Failed) => Some(None),
                Some(crate::js::world::ClassicScriptResult::Ready { source, filename }) => {
                    Some(Some((source.clone(), filename.clone())))
                }
            }
        };
        let Some(result) = result else {
            return Some(false);
        };
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state.deferred_parser_scripts.remove(0);
            doc.state.classic_script_results.remove(&element);
        }
        if let Some((source, filename)) = result {
            self.with_neutralized_document(element, |this| {
                this.eval_classic(&source, Some(element), 1, &filename);
            });
            self.fire_js(|js| js.fire_node_load(element));
        } else {
            self.fire_js(|js| js.fire_node_error(element));
        }
        Some(true)
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
    fn deferred_module_step(&mut self, element: crate::dom::tree::NodeId) -> DeferredScriptStep {
        let Some(crate::js::Script::Module(source)) =
            crate::js::script_at(&self.world.borrow(), element)
        else {
            return DeferredScriptStep::Dynamic;
        };
        let started = self
            .world
            .borrow()
            .with_document(element, |parsed| {
                parsed.document.script_already_started(element.node)
            })
            .unwrap_or(true);
        if !started {
            if let Some(mut parsed) = self.world.borrow().document_mut(element) {
                parsed.document.mark_script_started(element.node);
            }
            self.prepare_deferred_module(element, &source);
        }
        match self
            .deferred_modules
            .iter()
            .find(|module| module.element() == element)
        {
            None => DeferredScriptStep::Skip,
            Some(DeferredModule::Waiting { .. }) => DeferredScriptStep::Waiting,
            Some(DeferredModule::Ready { name, .. }) => DeferredScriptStep::Ready(name.clone()),
            Some(DeferredModule::Blocked(_) | DeferredModule::Failed(_)) => {
                DeferredScriptStep::Failed
            }
        }
    }

    fn pop_deferred_parser_script(&mut self) {
        self.world
            .borrow_mut()
            .doc_mut()
            .state
            .deferred_parser_scripts
            .remove(0);
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-in-order-as-soon-as-possible
    pub(super) fn run_in_order_scripts(&mut self) {
        loop {
            let Some(element) = self
                .world
                .borrow()
                .doc()
                .state
                .in_order_scripts
                .first()
                .copied()
            else {
                return;
            };
            let result = {
                let world = self.world.borrow();
                match world.doc().state.classic_script_results.get(&element) {
                    Some(crate::js::world::ClassicScriptResult::Pending) | None => None,
                    Some(crate::js::world::ClassicScriptResult::Failed) => Some(None),
                    Some(crate::js::world::ClassicScriptResult::Ready { source, filename }) => {
                        Some(Some((source.clone(), filename.clone())))
                    }
                }
            };
            let Some(result) = result else {
                return;
            };
            {
                let world = self.world.borrow();
                let mut doc = world.doc_mut();
                doc.state.in_order_scripts.remove(0);
                doc.state.classic_script_results.remove(&element);
            }
            if let Some((source, filename)) = result {
                self.with_neutralized_document(element, |this| {
                    this.eval_classic(&source, Some(element), 1, &filename);
                });
                self.fire_js(|js| js.fire_node_load(element));
            } else {
                self.fire_js(|js| js.fire_node_error(element));
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
    // https://html.spec.whatwg.org/multipage/dom.html#dom-document-currentscript
    pub(super) fn element_in_document(&self, element: crate::dom::tree::NodeId) -> bool {
        let world = self.world.borrow();
        world.main_document_id() == Some(element.document)
            && world
                .with_document(element, |parsed| {
                    crate::dom::tree::is_connected(&parsed.document.base, element.node)
                })
                .unwrap_or(false)
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
    // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#ignore-destructive-writes-counter
    pub(super) fn with_neutralized_document<R>(
        &mut self,
        element: crate::dom::tree::NodeId,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            doc.state
                .ignore_destructive_writes
                .entry(element.document)
                .and_modify(|count| *count = count.saturating_add(1))
                .or_insert(std::num::NonZeroUsize::MIN);
        }
        let result = body(self);
        {
            let world = self.world.borrow();
            let mut doc = world.doc_mut();
            let counters = &mut doc.state.ignore_destructive_writes;
            if let Some(count) = counters.get(&element.document).copied() {
                match std::num::NonZeroUsize::new(count.get() - 1) {
                    Some(rest) => {
                        counters.insert(element.document, rest);
                    }
                    None => {
                        counters.remove(&element.document);
                    }
                }
            }
        }
        result
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
    fn module_script_from_external_file(&self, element: crate::dom::tree::NodeId) -> bool {
        matches!(
            crate::js::script_at(&self.world.borrow(), element),
            Some(crate::js::Script::Module(
                crate::js::ScriptElementSource::Src(_)
            ))
        )
    }

    pub(in crate::document) fn with_module_root<R>(
        &mut self,
        element: Option<crate::dom::tree::NodeId>,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let previous = self.world.borrow().doc().state.module_fetch_root;
        self.world.borrow().doc_mut().state.module_fetch_root = element;
        let result = body(self);
        self.world.borrow().doc_mut().state.module_fetch_root = previous;
        result
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-an-inline-module-script-graph
    // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-module-script-tree
    fn prepare_deferred_module(
        &mut self,
        element: crate::dom::tree::NodeId,
        source: &crate::js::ScriptElementSource,
    ) {
        // https://html.spec.whatwg.org/multipage/scripting.html#prepare-the-script-element
        if !self.element_in_document(element) {
            return;
        }
        if !self.ensure_js_ok() {
            self.deferred_modules.push(DeferredModule::Failed(element));
            return;
        }
        let realm = self.world.borrow().realm_id();
        match source {
            crate::js::ScriptElementSource::Inline { source: text, line } => {
                let violations = self.inline_script_violations(text, element);
                if !violations.is_empty() {
                    self.fire_csp_violations(element, &violations);
                }
                if crate::csp::blocks(&violations) {
                    self.deferred_modules.push(DeferredModule::Blocked(element));
                    return;
                }
                let Ok(name) = Url::parse(&format!("{}#inline-module-{element:?}", self.url))
                else {
                    self.deferred_modules.push(DeferredModule::Failed(element));
                    return;
                };
                let base_url = self
                    .world
                    .borrow()
                    .doc()
                    .base_url
                    .clone()
                    .unwrap_or_else(|| self.url.clone());
                self.deferred_modules
                    .push(DeferredModule::Waiting { element });
                let inputs = self.with_module_root(Some(element), |this| {
                    crate::js::modules::module_fetch_inputs(&this.world.borrow(), name.as_str())
                });
                self.start_module_job(
                    realm,
                    inputs,
                    ModuleContinuation::Deferred { element },
                    Some(element),
                    ModuleRoot::Inline {
                        name,
                        source: text.clone(),
                        base_url,
                        line: *line,
                    },
                    true,
                );
            }
            crate::js::ScriptElementSource::Src(src) => match self.resolve_dial_url(src) {
                Ok(url) => {
                    let violations = self.script_url_violations(&url, element);
                    if !violations.is_empty() {
                        self.fire_csp_violations(element, &violations);
                    }
                    if crate::csp::blocks(&violations) {
                        self.deferred_modules.push(DeferredModule::Blocked(element));
                        return;
                    }
                    self.deferred_modules
                        .push(DeferredModule::Waiting { element });
                    let inputs = self.with_module_root(Some(element), |this| {
                        crate::js::modules::module_fetch_inputs(&this.world.borrow(), url.as_str())
                    });
                    self.start_module_job(
                        realm,
                        inputs,
                        ModuleContinuation::Deferred { element },
                        Some(element),
                        ModuleRoot::External(url),
                        true,
                    );
                }
                Err(_) => self.deferred_modules.push(DeferredModule::Failed(element)),
            },
        }
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
    fn eval_deferred_module(&mut self, element: crate::dom::tree::NodeId, name: &Url) {
        let external = self.module_script_from_external_file(element);
        match self.with_neutralized_document(element, |this| this.eval_module_script(element, name))
        {
            // https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script
            Err(crate::js::ModuleEvalError::Link) => {
                self.record_event(RendererEvent::ScriptFailed);
                self.tasks.push(
                    crate::task_queue::TaskSource::DomManipulation,
                    crate::document::Task::NodeError(element),
                );
            }
            Err(crate::js::ModuleEvalError::Runtime) => {
                self.record_event(RendererEvent::ScriptFailed);
                // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
                if external {
                    self.fire_js(|js| js.fire_node_load(element));
                }
            }
            // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
            Ok(()) => {
                if external {
                    self.fire_js(|js| js.fire_node_load(element));
                }
            }
            Err(crate::js::ModuleEvalError::Pending) => {
                // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block
                if external {
                    self.fire_js(|js| js.fire_node_load(element));
                }
                self.pending_module_evals.push(PendingModuleEval {
                    element,
                    name: name.clone(),
                    load_fired: external,
                });
            }
        }
        self.adopt_js_work();
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
    pub(super) fn retry_pending_module_evals(&mut self) {
        if self.pending_module_evals.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_module_evals);
        for eval in pending {
            match self.eval_module_script(eval.element, &eval.name) {
                Err(crate::js::ModuleEvalError::Link) => {
                    self.record_event(RendererEvent::ScriptFailed);
                    if !eval.load_fired {
                        self.tasks.push(
                            crate::task_queue::TaskSource::DomManipulation,
                            crate::document::Task::NodeError(eval.element),
                        );
                    }
                }
                // https://html.spec.whatwg.org/multipage/scripting.html#execute-the-script-block — the load event already fired when evaluation started.
                Err(crate::js::ModuleEvalError::Runtime) => {
                    self.record_event(RendererEvent::ScriptFailed);
                }
                Ok(()) => {}
                Err(crate::js::ModuleEvalError::Pending) => {
                    self.pending_module_evals.push(eval);
                }
            }
        }
        self.adopt_js_work();
        self.maybe_finish_document_end();
    }

    // https://html.spec.whatwg.org/multipage/semantics.html#attr-meta-http-equiv-refresh
    fn start_declarative_refresh(&mut self, value: &str) {
        if self.refresh.is_scheduled()
            || self
                .world
                .borrow()
                .doc()
                .sandbox
                .contains(crate::protocol::SandboxFlag::AutomaticFeatures)
        {
            return;
        }
        let document_url = self.world.borrow().doc().document_url.clone();
        let Some((target, delay)) = parse_declarative_refresh(value, &document_url) else {
            return;
        };
        self.refresh.schedule(target, delay);
        self.arm_refresh();
    }

    // https://html.spec.whatwg.org/multipage/semantics.html#attr-meta-http-equiv-refresh
    fn arm_refresh(&mut self) {
        if !self.load_fired {
            return;
        }
        let mut refresh = std::mem::take(&mut self.refresh);
        refresh.arm(|delay| self.schedule_timer(delay));
        self.refresh = refresh;
    }

    fn fire_refresh(&mut self, target: &Url) {
        let navigation = FrameNavigation::get(
            crate::js::NavigationTarget::Target(crate::protocol::TargetName::Current),
            target.to_string(),
        );
        self.world.borrow_mut().queue_frame_navigation(navigation);
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    pub(crate) fn check_load(&mut self) -> bool {
        // https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#closing-the-input-stream — `document.close()` finished the tokenizer inside a script; the end steps still belong to the document.
        let pending_end = {
            let world = self.world.borrow();
            world
                .main_document_id()
                .filter(|document| world.doc().state.parser_end_pending.contains(document))
        };
        if let Some(document) = pending_end {
            self.finish_streaming_document(document);
        }
        self.check_load_inner(true)
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    fn check_load_after_task(&mut self) -> bool {
        self.check_load_inner(false)
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#the-end
    fn check_load_inner(&mut self, resolve_layout: bool) -> bool {
        self.pump_blitz_messages();
        if resolve_layout {
            // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
            self.settle_blitz_layout();
        } else {
            self.blitz_shell.take_redraw();
            self.drain_image_settlements();
        }
        self.drain_blitz_fetches();
        if !self.world.borrow().doc().parser_active {
            self.tasks.append(&mut self.deferred_image_events);
            self.tasks.append(&mut self.csp.pending_events);
        }
        if self.load_fired {
            return false;
        }
        if self.loading_stopped {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/webappapis.html#run-a-module-script
        if !self.dom_content_loaded_fired
            && self
                .world
                .borrow()
                .with_main_document(|parsed| !parsed.xml_document)
                .unwrap_or(false)
        {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/parsing.html#execute-the-deferred-scripts
        if self.parser_end_waiting {
            return false;
        }
        if !resolve_layout
            && self
                .world
                .borrow()
                .with_main_document(|parsed| parsed.document.base.has_changes())
                .unwrap_or(false)
        {
            return false;
        }
        if self.world.borrow().main_ready_state() == ReadyState::Loading {
            return false;
        }
        if self.load_delay.is_pending() {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — UA task-queue choice: timers already due run before the queued load event.
        if self.timers.has_due(self.world.borrow().runtime.now())
            || self.tasks.has_source(crate::task_queue::TaskSource::Timer)
        {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
        if self.awaits_proxy_replay() {
            return false;
        }
        self.complete_ready_state();
        self.load_fired = true;
        self.arm_refresh();
        self.record_event(RendererEvent::Browser(BrowserEvent::Load));
        self.fire_js(crate::js::JsRealm::fire_load);
        // https://w3c.github.io/navigation-timing/#marking-navigation-timing
        self.fire_js(crate::js::JsRealm::fire_navigation_timing_entry);
        self.adopt_js_work();
        true
    }

    fn set_ready_state(&mut self, state: ReadyState) {
        if self.world.borrow().main_ready_state() == state {
            return;
        }
        self.world.borrow_mut().set_main_ready_state(state);
        self.fire_js(crate::js::JsRealm::fire_ready_state_change);
    }

    fn complete_ready_state(&mut self) {
        self.set_ready_state(ReadyState::Complete);
    }

    fn drain_blitz_fetches(&mut self) {
        while let Ok((fetch, handler)) = self.blitz_fetch_rx.try_recv() {
            let incoming = fetch.request;
            let key = blitz_dom::ImageKey {
                url: incoming.url.clone(),
                crossorigin: incoming.crossorigin,
            };
            let element = self.subresource_element(incoming.node);
            let (policy, destination) = subresource_request(
                incoming.kind,
                crate::protocol::cross_origin(incoming.crossorigin),
            );
            if !destination.is_some_and(crate::csp::Destination::is_image)
                && let Some(cached) = self
                    .subresource_bytes
                    .get(&(incoming.url.clone(), incoming.crossorigin))
                    .map(<[u8]>::to_vec)
            {
                self.blitz_response_pending = true;
                Box::new(handler).bytes(
                    incoming.url.to_string(),
                    blitz_traits::net::Bytes::from(cached),
                );
                continue;
            }
            let request = BlitzRequest {
                handler,
                key,
                referrer_policy: incoming.referrer_policy,
                node: element,
                destination,
            };
            // https://w3c.github.io/webappsec-csp/#should-block-request
            if let Some(destination) = destination {
                let violations = self.subresource_violations(&incoming.url, destination);
                let target = element.or_else(|| self.document_node());
                if !violations.is_empty()
                    && let Some(target) = target
                {
                    self.fire_csp_violations(target, &violations);
                }
                if crate::csp::blocks(&violations) {
                    self.fail_blitz_request(request);
                    continue;
                }
            }
            // https://fetch.spec.whatwg.org/#concept-request-initiator
            let (referrer, referrer_policy) = if let Some(sheet) = incoming.style_sheet.clone() {
                // https://w3c.github.io/webappsec-referrer-policy/#integration-with-css
                let policy = self
                    .style_policies
                    .get(sheet.as_str())
                    .copied()
                    .or(self.world.borrow().doc().policy.referrer_policy)
                    .unwrap_or_default();
                (crate::protocol::ReferrerRequest::Url(sheet), policy)
            } else {
                // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#referrer-policy-attribute
                let policy = request
                    .referrer_policy
                    .map(crate::protocol::referrer_policy)
                    .or(self.world.borrow().doc().policy.referrer_policy)
                    .unwrap_or_default();
                (
                    crate::protocol::ReferrerRequest::Client {
                        url: self.referrer_url(),
                    },
                    policy,
                )
            };
            let mut dial = QueuedDial::new(
                DialContext::BlitzResource {
                    id: fetch.id,
                    destination,
                },
                policy,
                &incoming.url,
                &self.dial_initiator(),
            );
            self.blitz_requests.insert(fetch.id, request);
            dial.req.referrer = referrer;
            dial.req.referrer_policy = referrer_policy;
            dial.req.csp = destination.map(|destination| Box::new(self.redirect_gate(destination)));
            self.queue_dial(dial);
        }
    }

    fn fail_blitz_request(&mut self, request: BlitzRequest) {
        let BlitzRequest {
            handler,
            node,
            destination,
            ..
        } = request;
        self.blitz_response_pending = true;
        Box::new(handler).bytes(String::new(), blitz_traits::net::Bytes::new());
        if !destination.is_some_and(crate::csp::Destination::is_image)
            && let Some(node) = node
        {
            self.tasks.push(
                crate::task_queue::TaskSource::Networking,
                Task::NodeError(node),
            );
        }
    }

    pub(crate) fn redirect_gate(
        &self,
        destination: crate::csp::Destination,
    ) -> crate::RedirectGate {
        let world = self.world.borrow();
        let doc = world.doc();
        crate::RedirectGate::new(doc.policy.csp.clone(), &doc.origin, destination)
    }

    fn note_frame_redirect(
        &mut self,
        embedder: FrameId,
        gate: &crate::RedirectGate,
        final_url: &Url,
        request_url: &Url,
    ) -> bool {
        let violations = gate.redirected_violations(&self.url, final_url, request_url);
        let blocked = crate::csp::blocks(&violations);
        if !violations.is_empty() {
            self.csp.embedder_reports.push((embedder, violations));
        }
        blocked
    }

    // https://w3c.github.io/webappsec-csp/#should-navigation-response-to-navigation-request-of-type-in-target-be-blocked-by-content-security-policy
    fn note_frame_ancestors_block(
        &mut self,
        embedder: Option<FrameId>,
        child_url: &Url,
        policy: &crate::csp::List,
        ancestors: &[Url],
    ) -> bool {
        if embedder.is_none() {
            return false;
        }
        let violations = policy.check_frame_ancestors(child_url, ancestors);
        let blocked = crate::csp::blocks(&violations);
        if !violations.is_empty() {
            self.queue_csp_reports(&violations);
        }
        if blocked {
            self.load_about_blank(
                Some(&about_blank()),
                &about_blank(),
                Some(InheritedOrigin {
                    origin: url::Origin::new_opaque(),
                    domain: Rc::new(RefCell::new(None)),
                }),
            );
        }
        blocked
    }

    pub(crate) fn take_embedder_csp_reports(
        &mut self,
    ) -> Vec<(FrameId, Vec<crate::csp::Violation>)> {
        std::mem::take(&mut self.csp.embedder_reports)
    }

    // https://w3c.github.io/webappsec-csp/#should-block-response
    pub(in crate::document) fn response_url_blocked(
        &mut self,
        final_url: &Url,
        request_url: &Url,
        destination: crate::csp::Destination,
        target: Option<crate::dom::tree::NodeId>,
    ) -> bool {
        let violations = {
            let world = self.world.borrow();
            let doc = world.doc();
            doc.policy.csp.check_redirected_request(
                &doc.origin,
                &doc.document_url,
                final_url,
                request_url,
                destination,
            )
        };
        if !violations.is_empty()
            && let Some(target) = target.or_else(|| self.document_node())
        {
            self.fire_csp_violations(target, &violations);
        }
        crate::csp::blocks(&violations)
    }

    pub(in crate::document) fn subresource_violations(
        &self,
        url: &Url,
        destination: crate::csp::Destination,
    ) -> Vec<crate::csp::Violation> {
        let world = self.world.borrow();
        let doc = world.doc();
        doc.policy
            .csp
            .check_request(&doc.origin, &doc.document_url, url, destination, None)
    }

    fn subresource_element(
        &self,
        node: Option<blitz_traits::node_id::NodeId>,
    ) -> Option<crate::dom::tree::NodeId> {
        let document = self.world.borrow().main_document().map(|parsed| parsed.id);
        document
            .zip(node)
            .map(|(document, node)| crate::dom::tree::NodeId { document, node })
    }

    fn queue_image_event(&mut self, event: Task) {
        if self.world.borrow().doc().parser_active {
            self.deferred_image_events
                .push_back((crate::task_queue::TaskSource::DomManipulation, event));
        } else {
            self.tasks
                .push(crate::task_queue::TaskSource::DomManipulation, event);
        }
    }

    // https://html.spec.whatwg.org/multipage/images.html#update-the-image-data
    fn drain_image_settlements(&mut self) {
        let document = self.world.borrow().main_document().map(|parsed| parsed.id);
        let mut settled_image = false;
        while let Ok(settlement) = self.image_settle_rx.try_recv() {
            let Some(document) = document else {
                continue;
            };
            let element = crate::dom::tree::NodeId {
                document,
                node: settlement.node,
            };
            match settlement.outcome {
                blitz_dom::ImageOutcome::Started => {
                    let delay = self.load_delay.guard();
                    self.image_load_delays.insert(element, delay);
                }
                blitz_dom::ImageOutcome::Loaded => {
                    self.image_load_delays.remove(&element);
                    self.queue_image_event(Task::NodeLoad(element));
                    settled_image = true;
                }
                blitz_dom::ImageOutcome::Failed => {
                    self.image_load_delays.remove(&element);
                    self.queue_image_event(Task::NodeError(element));
                    settled_image = true;
                }
                blitz_dom::ImageOutcome::Aborted => {
                    self.image_load_delays.remove(&element);
                }
            }
        }
        if settled_image {
            self.bump_layout_epoch();
        }
    }

    pub(crate) fn mark_frame_load_pending(&mut self, container: crate::dom::tree::NodeId) {
        self.pending_frame_loads
            .insert(container, self.load_delay.guard());
    }

    pub(crate) fn pending_frame_loads(&self) -> Vec<crate::dom::tree::NodeId> {
        self.pending_frame_loads.keys().copied().collect()
    }

    pub(crate) fn finish_frame_load(&mut self, container: crate::dom::tree::NodeId) -> bool {
        if self.pending_frame_loads.remove(&container).is_none() {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element:html-element-insertion-steps
        let already_fired = self
            .world
            .borrow()
            .doc_mut()
            .insertion_load_fired
            .remove(&container);
        if !already_fired {
            self.fire_node_load(container);
        }
        true
    }

    pub(crate) fn cancel_frame_load(&mut self, container: crate::dom::tree::NodeId) {
        let _ = self
            .world
            .borrow()
            .doc_mut()
            .insertion_load_fired
            .remove(&container);
        self.pending_frame_loads.remove(&container);
    }

    pub(in crate::document) fn record_event(&mut self, event: RendererEvent) {
        if self.events.len() >= MAX_PENDING_EVENTS && !evict_oldest_diagnostic(&mut self.events) {
            if !event.is_diagnostic() {
                self.events_overflowed = true;
            }
            return;
        }
        let seq = self.event_seq.get();
        self.event_seq.set(seq.wrapping_add(1));
        self.events.push((seq, event));
    }
}

fn evict_oldest_diagnostic(events: &mut Vec<(u64, RendererEvent)>) -> bool {
    let Some(index) = events.iter().position(|(_, event)| event.is_diagnostic()) else {
        return false;
    };
    events.remove(index);
    true
}

fn html_needs_realm(parsed: &crate::Parsed) -> bool {
    let base = &parsed.document.base;
    let mut stack = vec![base.root_node().id];
    while let Some(id) = stack.pop() {
        let Some(node) = base.get_node(id) else {
            continue;
        };
        if crate::dom::tree::is_html_element(base, id, "script") {
            return true;
        }
        if let Some(element) = node.data.downcast_element()
            && element.attrs.iter().any(|attribute| {
                attribute.name.prefix.as_ref().is_none()
                    && attribute.name.ns.as_str().is_empty()
                    && crate::dom::tree::is_handler_attribute_name(attribute.name.local.as_str())
            })
        {
            return true;
        }
        stack.extend(node.children.iter().rev().copied());
    }
    false
}

impl From<crate::js::JsError> for TabError {
    fn from(err: crate::js::JsError) -> Self {
        match err {
            crate::js::JsError::Engine(message) => Self::Script(ScriptFailure::Engine { message }),
            crate::js::JsError::Interrupted => Self::Script(ScriptFailure::Interrupted),
            crate::js::JsError::BadTimerId => Self::Script(ScriptFailure::BadTimerId),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BrowserEvent, MAX_PENDING_EVENTS, RendererEvent};
    use crate::engine::Engine;
    use crate::protocol::{FrameId, Mount, ResponseHead, TabState};
    use crate::test_services::NullServices;
    use std::sync::Arc;

    #[test]
    fn a_console_flood_past_the_event_cap_keeps_the_load_event() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let body = format!(
            "<!doctype html><title>flood</title>\
             <script>for (let i = 0; i < {}; i++) {{ console.log(i); }}</script>",
            MAX_PENDING_EVENTS + 1
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/flood".parse().expect("URL"),
                        Some("text/html".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: body.into_bytes(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let events = engine
            .take_browser_events()
            .expect("a console flood must not trip events_overflowed");
        assert!(
            events.iter().any(|(_, event)| *event == BrowserEvent::Load),
            "the load event must survive a console flood that fills the retained event queue: {events:?}"
        );
    }

    #[test]
    fn a_diagnostic_event_is_evicted_instead_of_tripping_overflow() {
        let mut events = vec![
            (0, RendererEvent::Browser(BrowserEvent::Load)),
            (
                1,
                RendererEvent::Browser(BrowserEvent::ExceptionThrown {
                    text: "boom".into(),
                    filename: "page".into(),
                    line: 1,
                    column: 1,
                }),
            ),
        ];
        assert!(super::evict_oldest_diagnostic(&mut events));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, RendererEvent::Browser(BrowserEvent::Load));
    }

    #[test]
    fn a_state_event_is_never_evicted() {
        let mut events = vec![(
            0,
            RendererEvent::Browser(BrowserEvent::Navigated {
                url: "https://example.test/".into(),
                outgoing_name: None,
            }),
        )];
        assert!(!super::evict_oldest_diagnostic(&mut events));
        assert_eq!(events.len(), 1);
    }

    fn eval(engine: &mut Engine, source: &str) -> String {
        engine.eval_in(FrameId::MAIN, source).expect("evaluate")
    }

    // https://w3c.github.io/hr-time/#dfn-time-origin
    #[test]
    fn a_navigation_starts_a_new_time_origin() {
        let clock = Arc::new(crate::test_services::ManualClock::new());
        let services = Arc::new(NullServices::with_clock(net::Clock::new(Arc::clone(
            &clock,
        ))));
        let mut engine = Engine::new(
            services,
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let mount = |body: &str| Mount {
            head: ResponseHead::local(
                "https://example.test/page".parse().expect("URL"),
                Some("text/html".into()),
                None,
            ),
            tab: TabState::default(),
            body: body.as_bytes().to_vec(),
        };
        engine
            .mount_frame(FrameId::MAIN, &mount("<!doctype html><p>one</p>"))
            .expect("first mount");
        let _ = engine.drain_ready();
        let first: f64 = eval(&mut engine, "performance.timeOrigin")
            .parse()
            .expect("first time origin");
        clock.advance_ms(1500);
        engine
            .mount_frame(FrameId::MAIN, &mount("<!doctype html><p>two</p>"))
            .expect("second mount");
        let _ = engine.drain_ready();
        let second: f64 = eval(&mut engine, "performance.timeOrigin")
            .parse()
            .expect("second time origin");
        assert!(
            second - first >= 1499.0,
            "a navigation starts a new time origin: {first} -> {second}"
        );
        let young: f64 = eval(&mut engine, "new Event('young').timeStamp")
            .parse()
            .expect("young event timestamp");
        assert!(
            (0.0..50.0).contains(&young),
            "a new document's events are measured from its own time origin, not the previous one: {young}"
        );
    }

    // https://w3c.github.io/hr-time/#dfn-time-origin
    #[test]
    fn a_documents_timestamps_are_relative_to_its_time_origin() {
        let clock = Arc::new(crate::test_services::ManualClock::new());
        let services = Arc::new(NullServices::with_clock(net::Clock::new(Arc::clone(
            &clock,
        ))));
        let mut engine = Engine::new(
            services,
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let mount = |body: &str| Mount {
            head: ResponseHead::local(
                "https://example.test/page".parse().expect("URL"),
                Some("text/html".into()),
                None,
            ),
            tab: TabState::default(),
            body: body.as_bytes().to_vec(),
        };
        engine
            .mount_frame(FrameId::MAIN, &mount("<!doctype html><p></p>"))
            .expect("mount");
        let _ = engine.drain_ready();
        let early: f64 = eval(&mut engine, "new Event('early').timeStamp")
            .parse()
            .expect("early event timestamp");
        assert!(
            early >= 0.0,
            "an event cannot be timestamped before its document's time origin: {early}"
        );
        let origin_before: f64 = eval(&mut engine, "performance.timeOrigin")
            .parse()
            .expect("time origin");
        clock.advance_ms(1500);
        let event: f64 = eval(&mut engine, "new Event('later').timeStamp")
            .parse()
            .expect("event timestamp");
        assert!(
            (event - 1500.0).abs() <= 1.0,
            "an event timestamp advances with the virtual clock: {event}"
        );
        let mark: f64 = eval(
            &mut engine,
            "performance.mark('m'); performance.getEntriesByName('m')[0].startTime",
        )
        .parse()
        .expect("mark start time");
        assert!(
            (mark - 1500.0).abs() <= 1.0,
            "a performance entry is measured from the time origin, never negative: {mark}"
        );
        let origin_after: f64 = eval(&mut engine, "performance.timeOrigin")
            .parse()
            .expect("time origin");
        assert!(
            (origin_after - origin_before).abs() < 1.0,
            "the time origin does not move as the clock advances: {origin_before} -> {origin_after}"
        );
    }

    // https://html.spec.whatwg.org/multipage/rendering.html#the-noscript-element
    #[test]
    fn noscript_is_not_rendered_when_scripting_is_enabled() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let head = ResponseHead::local(
            "https://example.test/page".parse().expect("URL"),
            Some("text/html; charset=utf-8".to_owned()),
            None,
        );
        engine
            .open_body(FrameId::MAIN, &head, &TabState::default())
            .expect("open body");
        engine
            .write_body(
                FrameId::MAIN,
                b"<!doctype html><noscript><p id=\"inside\">shown</p></noscript>",
            )
            .expect("body");
        engine.end_body(FrameId::MAIN).expect("end body");
        let _ = engine.drain_ready();
        assert_eq!(
            eval(
                &mut engine,
                "getComputedStyle(document.querySelector('noscript')).display"
            ),
            "none"
        );
        assert_eq!(
            eval(&mut engine, "document.getElementById('inside') === null"),
            "true",
            "scripting is enabled, so the contents are raw text and the element must not paint"
        );
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#the-noscript-element
    #[test]
    fn noscript_contents_are_markup_when_scripting_is_disabled() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let tab = TabState {
            popup_sandbox: crate::protocol::SandboxFlags::parse(Some("")),
            ..TabState::default()
        };
        let head = ResponseHead::local(
            "https://example.test/page".parse().expect("URL"),
            Some("text/html; charset=utf-8".to_owned()),
            None,
        );
        engine
            .open_body(FrameId::MAIN, &head, &tab)
            .expect("open body");
        engine
            .write_body(
                FrameId::MAIN,
                b"<!doctype html><noscript><p id=\"inside\">shown</p></noscript>\
                  <script>window.__ran = true;</script>",
            )
            .expect("body");
        engine.end_body(FrameId::MAIN).expect("end body");
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "document.getElementById('inside') !== null"),
            "true",
            "scripting is disabled, so the contents are ordinary markup"
        );
        assert_eq!(
            eval(
                &mut engine,
                "getComputedStyle(document.querySelector('noscript')).display !== 'none'"
            ),
            "true"
        );
        assert_eq!(eval(&mut engine, "window.__ran ?? 'no'"), "no");
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#list-of-scripts-that-will-execute-when-the-document-has-finished-parsing
    #[test]
    fn deferred_scripts_wait_for_the_end_and_run_in_document_order() {
        use crate::test_services::HeldScripts;
        let scripts = Arc::new(HeldScripts::new(&[
            (
                "https://example.test/defer1.js",
                "window.__order.push('defer1'); window.__defer1Saw = window.__inline;",
            ),
            (
                "https://example.test/defer2.js",
                "window.__order.push('defer2'); window.__defer2Saw = window.__inline;",
            ),
        ]));
        let mut engine = Engine::new(
            Arc::new(NullServices::holding_scripts(Arc::clone(&scripts))),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let head = ResponseHead::local(
            "https://example.test/page".parse().expect("URL"),
            Some("text/html; charset=utf-8".to_owned()),
            None,
        );
        engine
            .open_body(FrameId::MAIN, &head, &TabState::default())
            .expect("open body");
        engine
            .write_body(
                FrameId::MAIN,
                b"<!doctype html><script>window.__order = [];</script>\
                  <script defer src=\"defer1.js\"></script>",
            )
            .expect("first chunk");
        let _ = engine.drain_ready();
        assert_eq!(
            scripts.request_urls(),
            vec!["https://example.test/defer1.js".to_owned()]
        );
        scripts.release();
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__order.join(',')"),
            "",
            "a deferred script fetched before the parser ended must not run yet"
        );
        engine
            .write_body(
                FrameId::MAIN,
                b"<script>window.__order.push('inline'); window.__inline = 'yes';\
                  addEventListener('DOMContentLoaded', () => {\
                    window.__dcl = window.__order.join(',');\
                  });\
                  addEventListener('load', () => { window.__load = 'yes'; });\
                  </script><script defer src=\"defer2.js\"></script>",
            )
            .expect("second chunk");
        let _ = engine.drain_ready();
        assert_eq!(eval(&mut engine, "window.__order.join(',')"), "inline");
        engine.end_body(FrameId::MAIN).expect("end body");
        assert_eq!(
            eval(&mut engine, "window.__order.join(',')"),
            "inline,defer1",
            "the ready deferred script runs at the end; the pending one holds DOMContentLoaded"
        );
        assert_eq!(
            eval(&mut engine, "window.__defer1Saw"),
            "yes",
            "the deferred script must see the later inline script's global"
        );
        assert_eq!(eval(&mut engine, "document.readyState"), "interactive");
        assert_eq!(
            eval(&mut engine, "window.__dcl ?? ''"),
            "",
            "DOMContentLoaded must wait for every deferred script"
        );
        assert_eq!(
            eval(&mut engine, "window.__load ?? ''"),
            "",
            "the load event must wait for every deferred script"
        );
        scripts.release();
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__order.join(',')"),
            "inline,defer1,defer2"
        );
        assert_eq!(eval(&mut engine, "window.__defer2Saw"), "yes");
        assert_eq!(
            eval(&mut engine, "window.__dcl"),
            "inline,defer1,defer2",
            "DOMContentLoaded fires after the deferred list drains"
        );
        assert_eq!(eval(&mut engine, "window.__load"), "yes");
    }

    #[test]
    fn a_module_that_settles_during_the_deferred_list_does_not_drain_it_twice() {
        use crate::test_services::HeldScripts;
        let scripts = Arc::new(HeldScripts::new(&[(
            "https://example.test/first.js",
            "window.__order.push('first');",
        )]));
        let mut engine = Engine::new(
            Arc::new(NullServices::holding_scripts(Arc::clone(&scripts))),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        let head = ResponseHead::local(
            "https://example.test/page".parse().expect("URL"),
            Some("text/html; charset=utf-8".to_owned()),
            None,
        );
        engine
            .open_body(FrameId::MAIN, &head, &TabState::default())
            .expect("open body");
        engine
            .write_body(
                FrameId::MAIN,
                b"<!doctype html><script>window.__order = [];\
                  addEventListener('DOMContentLoaded', () => {\
                    window.__dcl = window.__order.join(',');\
                  });</script>\
                  <script type=\"module\" src=\"first.js\"></script>\
                  <script type=\"module\" src=\"data:text/javascript,window.__order.push('second')\"></script>",
            )
            .expect("body");
        engine.end_body(FrameId::MAIN).expect("end body");
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__order.join(',')"),
            "",
            "the held external module holds the whole deferred list"
        );
        scripts.release();
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__order.join(',')"),
            "first,second",
            "a data module that settles inside the list must run once, in order"
        );
        assert_eq!(
            eval(&mut engine, "window.__dcl"),
            "first,second",
            "DOMContentLoaded fires once after the list drains"
        );
    }

    #[test]
    fn a_parser_inserted_external_import_map_fires_an_error_event() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/import-map".parse().expect("URL"),
                        Some("text/html".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: b"<!doctype html>\
                            <script type=\"importmap\" src=\"data:text/javascript,{}\" \
                                    onerror=\"window.__importMapError = true\"></script>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__importMapError ?? false"),
            "true",
            "a parser-inserted external import map is never fetched and fires an error event"
        );
    }

    #[test]
    fn a_module_script_in_an_xml_document_is_evaluated_at_the_end() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/module.xhtml".parse().expect("URL"),
                        Some("application/xhtml+xml".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: b"<!DOCTYPE html>\
                            <html xmlns=\"http://www.w3.org/1999/xhtml\"><body>\
                            <script type=\"module\">window.__xmlModule = true;</script>\
                            </body></html>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "window.__xmlModule ?? false"),
            "true",
            "an XML document's module script joins the deferred list and runs at the end"
        );
    }

    #[test]
    fn streaming_inline_script_sees_decoded_character_set() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/sjis".parse().expect("URL"),
                        Some("text/html; charset=Shift_JIS".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: b"<!doctype html><script>window.__cs = document.characterSet;</script>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let header_charset = engine
            .eval_in(FrameId::MAIN, "window.__cs")
            .expect("eval header charset");
        assert_eq!(header_charset, "Shift_JIS");

        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/eucjp".parse().expect("URL"),
                        Some("text/html".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: b"<!doctype html><meta charset=\"EUC-JP\"><script>window.__cs = document.characterSet;</script>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let meta_charset = engine
            .eval_in(FrameId::MAIN, "window.__cs")
            .expect("eval meta charset");
        assert_eq!(meta_charset, "EUC-JP");
    }

    #[test]
    fn a_module_script_parse_error_does_not_poison_later_module_declarations() {
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        "https://example.test/modules".parse().expect("URL"),
                        Some("text/html".into()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: b"<!doctype html>\
                            <script type=\"module\" src=\"data:text/javascript,(\"></script>\
                            <script type=\"module\" src=\"data:text/javascript,window.__ok = 1\"></script>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let ok = engine
            .eval_in(FrameId::MAIN, "window.__ok")
            .expect("eval later module");
        assert_eq!(ok, "1");
    }
}
