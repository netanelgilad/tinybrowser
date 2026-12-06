mod history;
mod rendering;

use self::history::{FrameHistoryEntry, SameDocumentEntry, StandaloneHistory};

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use url::Url;

use crate::RemoteValue;
use crate::document::{CreatedFrame, Document, WindowMessage, about_blank};
use crate::js::FrameRuntime;
use crate::js::Stop;
use crate::js::world::same_document_url;

pub const DEFAULT_VIEWPORT: Viewport = Viewport::DEFAULT;

const MAX_DRAIN_STEPS: usize = 10_000;

use crate::documents::DocumentStore;
use crate::js::{
    FrameNavigation, NavigationReferrer, NavigationTarget, PolicyContainer, RealmRegistry,
    SharedJsRuntime,
};
use crate::messaging::{Delivery, SharedHandle};
use crate::protocol::{
    BrowserEvent, BrowserServices, EntryId, FrameId, Mount, RendererEvent, ResponseHead, TabError,
    Viewport,
};
use crate::storage::PendingStorageEvent;
use crate::worker::{
    CreatedWorker, SharedWorkerKey, SharedWorkerOptions, WorkerCommand, WorkerDirectory,
    WorkerError, WorkerHandle, WorkerId, WorkerRequest,
};

struct SharedRealm {
    id: WorkerId,
    // https://html.spec.whatwg.org/multipage/workers.html#shared-worker-creation-steps
    options: SharedWorkerOptions,
    // https://html.spec.whatwg.org/multipage/workers.html#worker-processing-model
    owners: Vec<(FrameId, WorkerId)>,
}

#[derive(Default)]
struct PendingWork {
    removed_containers: Vec<crate::dom::tree::NodeId>,
    navigations: Vec<(FrameId, FrameNavigation)>,
    traversals: Vec<(FrameId, i32)>,
    history_updates: Vec<(FrameId, crate::document::HistoryUpdate)>,
    streams: Vec<(FrameId, bool)>,
    ran_scripts: bool,
}

pub struct EngineGroup {
    js_runtime: Rc<SharedJsRuntime>,
    documents: Rc<RefCell<DocumentStore>>,
    registry: Rc<RefCell<RealmRegistry>>,
    pending_windows: Rc<RefCell<Vec<(u64, Engine)>>>,
    fonts: crate::Fonts,
}

impl EngineGroup {
    #[must_use]
    pub fn new(fonts: &crate::Fonts) -> Self {
        Self {
            js_runtime: Rc::new(SharedJsRuntime::default()),
            documents: Rc::new(RefCell::new(DocumentStore::default())),
            registry: Rc::new(RefCell::new(RealmRegistry::default())),
            pending_windows: Rc::new(RefCell::new(Vec::new())),
            fonts: fonts.clone(),
        }
    }

    #[must_use]
    pub fn take_pending_windows(&self) -> Vec<(u64, Engine)> {
        std::mem::take(&mut *self.pending_windows.borrow_mut())
    }
}

impl Drop for EngineGroup {
    fn drop(&mut self) {
        if Rc::strong_count(&self.registry) == 1 {
            self.registry.borrow_mut().clear();
            self.js_runtime.collect();
        }
    }
}

pub struct Engine {
    runtime: FrameRuntime,
    frames: BTreeMap<FrameId, Document>,
    js_runtime: Rc<SharedJsRuntime>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-addScriptToEvaluateOnNewDocument
    init_scripts: Rc<RefCell<Vec<(u64, String)>>>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-addBinding
    bindings: Rc<RefCell<Vec<String>>>,
    entry_cache: HashMap<EntryId, FrameHistoryEntry>,
    pending_entries: HashMap<FrameId, (EntryId, FrameHistoryEntry)>,
    next_history_entry: u64,
    pending_events: Vec<(FrameId, BrowserEvent)>,
    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-history-back
    deferred_events: Vec<(FrameId, BrowserEvent)>,
    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#joint-session-history
    joint_history: Option<StandaloneHistory>,
    js_waiters: Vec<JsWaiter>,
    // https://html.spec.whatwg.org/multipage/workers.html#shared-worker-creation-steps
    shared_workers: HashMap<SharedWorkerKey, SharedRealm>,
    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-captureScreenshot
    scene: crate::render::ScenePainter,
    // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity
    last_rendering: Instant,
}

struct JsWaiter {
    id: u64,
    frame: FrameId,
    source: crate::protocol::ScriptSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavOutcome {
    Loaded,
    KeptDocument,
    Fragment,
}

impl Engine {
    #[must_use]
    pub fn new(
        services: Arc<dyn BrowserServices>,
        stop: Arc<Stop>,
        wake: Arc<Notify>,
        identity: net::ValidIdentity,
    ) -> Self {
        Self::with_fonts(services, stop, wake, identity, &crate::Fonts::default())
    }

    #[must_use]
    pub fn with_fonts(
        services: Arc<dyn BrowserServices>,
        stop: Arc<Stop>,
        wake: Arc<Notify>,
        identity: net::ValidIdentity,
        fonts: &crate::Fonts,
    ) -> Self {
        let group = EngineGroup::new(fonts);
        Self::in_group(&group, services, stop, wake, identity)
    }

    #[must_use]
    pub fn in_group(
        group: &EngineGroup,
        services: Arc<dyn BrowserServices>,
        stop: Arc<Stop>,
        wake: Arc<Notify>,
        identity: net::ValidIdentity,
    ) -> Self {
        let init_scripts: Rc<RefCell<Vec<(u64, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let bindings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let common = Arc::new(crate::js::SharedRuntime::new(
            services,
            identity.clone(),
            wake,
            stop,
            group.fonts.font_context(),
        ));
        let worker_dir = Arc::new(WorkerDirectory::new(
            Arc::clone(&common),
            group.js_runtime.time_zone(),
        ));
        let engine_id = group.registry.borrow_mut().allocate_engine();
        let runtime = FrameRuntime {
            common,
            engine_id,
            identity: Rc::new(RefCell::new(identity)),
            js_runtime: group.js_runtime.handle(),
            documents: Rc::clone(&group.documents),
            registry: Rc::clone(&group.registry),
            pending_windows: Rc::downgrade(&group.pending_windows),
            pending_storage: Rc::new(RefCell::new(Vec::new())),
            turn_deadline: Rc::new(std::cell::Cell::new(None)),
            event_seq: Rc::new(std::cell::Cell::new(0)),
            worker_dir,
            font_ctx: group.fonts.font_context(),
        };
        let last_rendering = runtime.now();
        let main = Document::with_shared(FrameId::MAIN, &runtime, &init_scripts, &bindings);
        let mut frames = BTreeMap::new();
        frames.insert(FrameId::MAIN, main);
        Self {
            runtime,
            frames,
            js_runtime: Rc::clone(&group.js_runtime),
            init_scripts,
            bindings,
            entry_cache: HashMap::new(),
            pending_entries: HashMap::new(),
            next_history_entry: 1,
            pending_events: Vec::new(),
            deferred_events: Vec::new(),
            joint_history: None,
            js_waiters: Vec::new(),
            shared_workers: HashMap::new(),
            scene: crate::render::ScenePainter::new(),
            last_rendering,
        }
    }

    // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
    pub(crate) fn for_local_popup(
        opener_world: &Rc<RefCell<crate::js::World>>,
        services: Arc<dyn BrowserServices>,
        init: &crate::protocol::LocalWindowInit,
        opener: crate::protocol::OpenerPolicy,
    ) -> Self {
        let (
            identity,
            wake,
            stop,
            js_runtime,
            shared_js,
            documents,
            registry,
            pending_windows,
            font_ctx,
        ) = {
            let world = opener_world.borrow();
            let rt = &world.runtime;
            let js_runtime = rt.js_runtime.clone();
            let shared_js = js_runtime
                .shared()
                .expect("a live opener keeps its JavaScript runtime");
            (
                rt.identity.borrow().clone(),
                Arc::clone(&rt.wake),
                Arc::clone(&rt.stop),
                js_runtime,
                shared_js,
                Rc::clone(&rt.documents),
                Rc::clone(&rt.registry),
                rt.pending_windows.clone(),
                rt.font_ctx.clone(),
            )
        };
        let init_scripts: Rc<RefCell<Vec<(u64, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let bindings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let common = Arc::new(crate::js::SharedRuntime::new(
            services,
            identity.clone(),
            wake,
            stop,
            font_ctx.clone(),
        ));
        let worker_dir = Arc::new(WorkerDirectory::new(
            Arc::clone(&common),
            js_runtime.time_zone(),
        ));
        let engine_id = registry.borrow_mut().allocate_engine();
        let runtime = FrameRuntime {
            common,
            engine_id,
            identity: Rc::new(RefCell::new(identity)),
            js_runtime,
            documents,
            registry,
            pending_windows,
            pending_storage: Rc::new(RefCell::new(Vec::new())),
            turn_deadline: Rc::new(std::cell::Cell::new(None)),
            event_seq: Rc::new(std::cell::Cell::new(0)),
            worker_dir,
            font_ctx,
        };
        let last_rendering = runtime.now();
        let mut main = Document::with_shared(FrameId::MAIN, &runtime, &init_scripts, &bindings);
        main.install_local_popup(opener_world, &init.tab, opener);
        if init.navigates {
            // https://html.spec.whatwg.org/multipage/browsers.html#creating-a-new-browsing-context
            let _ = main.take_events();
        }
        let mut frames = BTreeMap::new();
        frames.insert(FrameId::MAIN, main);
        Self {
            runtime,
            frames,
            js_runtime: Rc::new(shared_js),
            init_scripts,
            bindings,
            entry_cache: HashMap::new(),
            pending_entries: HashMap::new(),
            next_history_entry: 1,
            pending_events: Vec::new(),
            deferred_events: Vec::new(),
            joint_history: None,
            js_waiters: Vec::new(),
            shared_workers: HashMap::new(),
            scene: crate::render::ScenePainter::new(),
            last_rendering,
        }
    }

    #[must_use]
    pub fn now(&self) -> Instant {
        self.runtime.now()
    }

    pub fn use_standalone_history(&mut self) {
        self.joint_history = Some(StandaloneHistory::seed());
    }

    fn adopt_worker_requests(&mut self) -> bool {
        let requests = self.runtime.take_worker_requests();
        let mut applied = false;
        for request in requests {
            applied = true;
            match request {
                WorkerRequest::CreateShared { created, endpoint } => {
                    self.adopt_shared_create(*created, endpoint);
                }
                WorkerRequest::BroadcastPost {
                    origin,
                    name,
                    message,
                    channel,
                } => {
                    self.broadcast_local(&origin, &name, &message, channel);
                }
                WorkerRequest::Error(error) => {
                    self.push_worker_error(*error);
                }
                WorkerRequest::LoadFailed { worker, parent } => {
                    self.push_worker_load_failed(parent, worker);
                }
                WorkerRequest::SharedLoadFailed { worker } => {
                    self.fail_shared_realm(worker);
                }
                WorkerRequest::CspViolation { parent, violations } => {
                    self.push_csp_violations(parent, violations);
                }
                WorkerRequest::PostToParent {
                    parent,
                    worker,
                    message,
                } => {
                    self.push_worker_message(parent, worker, message);
                }
            }
        }
        self.prune_shared_workers();
        applied
    }

    // https://html.spec.whatwg.org/multipage/workers.html#dom-sharedworker
    fn adopt_shared_create(&mut self, created: CreatedWorker, endpoint: u64) {
        let key = SharedWorkerKey::new(
            created.origin.clone(),
            created.partition_key.clone(),
            created.url.clone(),
            created.name.clone(),
            created.same_site_cookies,
        );
        let options = SharedWorkerOptions {
            module: created.module,
            credentials: created.credentials,
            extended_lifetime: created.extended_lifetime,
            same_site_cookies: created.same_site_cookies,
        };
        let existing = self
            .shared_workers
            .get(&key)
            .map(|realm| (realm.id, realm.options));
        match existing {
            Some((id, existing)) if self.runtime.worker_dir.is_live(id) => {
                if existing != options {
                    self.runtime.shared.lock().forget_endpoints(&[endpoint]);
                    self.push_worker_load_failed(created.parent, created.id);
                    return;
                }
                if let Some(realm) = self.shared_workers.get_mut(&key) {
                    realm.owners.push((created.parent, created.id));
                }
                // https://html.spec.whatwg.org/multipage/web-messaging.html#transfer-receiving-steps
                Self::route_endpoints(&self.runtime.shared, &[endpoint], FrameId::worker(id.get()));
                if !self
                    .runtime
                    .worker_dir
                    .send(id, WorkerCommand::Connect { endpoint })
                {
                    self.runtime.shared.lock().forget_endpoints(&[endpoint]);
                }
            }
            Some(_) | None => {
                self.shared_workers.remove(&key);
                let id = created.id;
                let parent = created.parent;
                Self::route_endpoints(&self.runtime.shared, &[endpoint], FrameId::worker(id.get()));
                self.shared_workers.insert(
                    key,
                    SharedRealm {
                        id,
                        options,
                        owners: vec![(parent, id)],
                    },
                );
                self.runtime.worker_dir.spawn_worker(created);
                if !self
                    .runtime
                    .worker_dir
                    .send(id, WorkerCommand::Connect { endpoint })
                {
                    self.runtime.shared.lock().forget_endpoints(&[endpoint]);
                }
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/workers.html#worker-processing-model
    fn fail_shared_realm(&mut self, id: WorkerId) {
        let Some(key) = self
            .shared_workers
            .iter()
            .find_map(|(key, realm)| (realm.id == id).then(|| key.clone()))
        else {
            return;
        };
        let Some(realm) = self.shared_workers.remove(&key) else {
            return;
        };
        self.runtime
            .shared
            .lock()
            .close_frame_ports(FrameId::worker(id.get()));
        for (owner, worker) in realm.owners {
            self.push_worker_load_failed(owner, worker);
        }
    }

    fn prune_shared_workers(&mut self) {
        let dead: Vec<WorkerId> = self
            .shared_workers
            .values()
            .filter(|realm| !self.runtime.worker_dir.is_live(realm.id))
            .map(|realm| realm.id)
            .collect();
        for id in dead {
            self.shared_workers.retain(|_, realm| realm.id != id);
            // https://html.spec.whatwg.org/multipage/workers.html#dom-sharedworkerglobalscope-close
            self.runtime
                .shared
                .lock()
                .close_frame_ports(FrameId::worker(id.get()));
        }
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        for realm in self.shared_workers.values_mut() {
            realm
                .owners
                .retain(|(frame, _)| frames.contains(frame) || frame.as_worker().is_some());
        }
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#message-port-post-message-steps
    fn queue_worker_port_message(
        &mut self,
        frame: FrameId,
        endpoint: u64,
        message: crate::messaging::SerializedMessage,
    ) -> bool {
        let Some(raw) = frame.as_worker() else {
            return false;
        };
        let id = WorkerId::new(raw);
        let ports = message.ports.clone();
        let sent = self
            .runtime
            .worker_dir
            .send(id, WorkerCommand::PortMessage { endpoint, message });
        if !sent {
            self.runtime.shared.lock().forget_endpoints(&ports);
        }
        sent
    }

    fn queue_worker_port_closed(&mut self, frame: FrameId, endpoint: u64) -> bool {
        let Some(raw) = frame.as_worker() else {
            return false;
        };
        self.runtime
            .worker_dir
            .send(WorkerId::new(raw), WorkerCommand::PortClosed { endpoint })
    }

    // https://html.spec.whatwg.org/multipage/workers.html#the-worker
    fn push_worker_message(
        &mut self,
        owner: FrameId,
        worker: WorkerId,
        message: crate::messaging::SerializedMessage,
    ) {
        if self.frames.contains_key(&owner) {
            Self::route_endpoints(&self.runtime.shared, &message.ports, owner);
            if let Some(document) = self.frames.get_mut(&owner) {
                document.push_worker_message(worker, message);
            }
            return;
        }
        if let Some(raw) = owner.as_worker() {
            Self::route_endpoints(&self.runtime.shared, &message.ports, owner);
            let ports = message.ports.clone();
            if self.runtime.worker_dir.send(
                WorkerId::new(raw),
                WorkerCommand::NestedMessage {
                    worker: worker.get(),
                    message,
                },
            ) {
                return;
            }
            self.runtime.shared.lock().forget_endpoints(&ports);
            return;
        }
        self.runtime.shared.lock().forget_endpoints(&message.ports);
    }

    fn push_worker_error(&mut self, error: WorkerError) {
        if let Some(document) = self.frames.get_mut(&error.parent) {
            document.push_worker_error(error);
            return;
        }
        if let Some(raw) = error.parent.as_worker() {
            self.runtime.worker_dir.send(
                WorkerId::new(raw),
                WorkerCommand::NestedError(Box::new(error)),
            );
        }
    }

    // https://w3c.github.io/webappsec-csp/#report-violation
    fn push_csp_violations(&mut self, owner: FrameId, violations: Vec<crate::csp::Violation>) {
        if let Some(document) = self.frames.get_mut(&owner) {
            document.push_csp_violations(violations);
            return;
        }
        if let Some(raw) = owner.as_worker() {
            self.runtime.worker_dir.send(
                WorkerId::new(raw),
                WorkerCommand::CspViolation { violations },
            );
        }
    }

    fn push_worker_load_failed(&mut self, owner: FrameId, worker: WorkerId) {
        if let Some(document) = self.frames.get_mut(&owner) {
            document.push_worker_load_failed(worker);
            return;
        }
        if let Some(raw) = owner.as_worker() {
            self.runtime.worker_dir.send(
                WorkerId::new(raw),
                WorkerCommand::NestedLoadFailure {
                    worker: worker.get(),
                },
            );
        }
    }

    fn adopt_pending_frames(&mut self) -> bool {
        let mut adopted = false;
        let mut batch = Vec::new();
        loop {
            for (&parent, document) in &mut self.frames {
                for created in document.take_new_frames() {
                    batch.push((parent, created));
                }
            }
            if batch.is_empty() {
                return adopted;
            }
            adopted = true;
            for (parent, created) in batch.drain(..) {
                let (frame, container, document) = match created {
                    CreatedFrame::Child {
                        frame,
                        container,
                        document,
                    } => (frame, container, document),
                    CreatedFrame::Auxiliary { frame, document } => {
                        // https://html.spec.whatwg.org/multipage/browsers.html#popup-sandboxing-flag-set
                        self.runtime.services.frame_created(
                            frame,
                            parent,
                            crate::FrameKind::Auxiliary,
                            document.world().borrow().doc().sandbox,
                        );
                        self.frames.insert(frame, document);
                        if let Some(document) = self.frames.get_mut(&frame) {
                            document.ensure_js_ok();
                        }
                        self.seed_frame_history(frame);
                        continue;
                    }
                };
                // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-creation-sandboxing-flags
                let sandbox = self
                    .frames
                    .get(&parent)
                    .map_or_else(crate::protocol::SandboxFlags::default, |document| {
                        crate::document::sandboxing_flags(&document.world(), container)
                    });
                self.runtime.services.frame_created(
                    frame,
                    parent,
                    crate::FrameKind::Child,
                    sandbox,
                );
                self.frames.insert(frame, document);
                self.seed_frame_history(frame);
                // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-srcdoc
                let srcdoc = self
                    .frames
                    .get(&parent)
                    .and_then(|document| document.frame_srcdoc(container));
                if let Some(markup) = srcdoc {
                    let navigation =
                        FrameNavigation::srcdoc(NavigationTarget::Container(container), markup)
                            .with_sandbox(sandbox);
                    self.navigate_frame(frame, parent, &navigation);
                    self.record_navigation(frame, parent, &navigation, true);
                } else {
                    let src = self
                        .frames
                        .get(&parent)
                        .and_then(|document| document.frame_src(container));
                    if let Some(src) = src {
                        let navigation =
                            FrameNavigation::get(NavigationTarget::Container(container), src)
                                .with_referrer_policy(self.frames.get(&parent).map_or_default(
                                    |document| document.frame_referrer_policy(container),
                                ))
                                .with_sandbox(sandbox);
                        self.navigate_frame(frame, parent, &navigation);
                        self.record_navigation(frame, parent, &navigation, true);
                    }
                }
                if let Some(document) = self.frames.get_mut(&parent) {
                    document.mark_frame_load_pending(container);
                    document.flush_frame_proxy_sets(frame);
                }
                self.publish_frame_document(container, frame);
            }
        }
    }

    // https://drafts.csswg.org/cssom-view/#dom-window-innerwidth
    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#the-iframe-element
    fn sync_child_frame_viewports(&mut self) {
        if self.frames.len() <= 1 {
            return;
        }
        let pairs: Vec<(FrameId, FrameId, crate::dom::tree::NodeId)> = {
            let shared = self.runtime.shared.lock();
            self.frames
                .keys()
                .flat_map(|parent| {
                    shared.tree.children(*parent).iter().filter_map(|child| {
                        shared
                            .tree
                            .container(*child)
                            .map(|container| (*parent, *child, container))
                    })
                })
                .collect()
        };
        for (parent, child, container) in pairs {
            let parent_changed = self.frames.get(&parent).is_some_and(|document| {
                document
                    .world()
                    .borrow()
                    .with_main_document(|parsed| {
                        parsed.document.base.has_changes() || parsed.document.base.is_animating()
                    })
                    .unwrap_or(false)
            });
            let Some(size) = self.frame_container_size(parent, container) else {
                continue;
            };
            let parent_epoch = self
                .frames
                .get(&parent)
                .map_or(0, crate::document::Document::layout_epoch);
            let Some(document) = self.frames.get_mut(&child) else {
                continue;
            };
            let viewport = document.viewport.with_size(size.0, size.1);
            if !parent_changed
                && document.frame_viewport_epoch() == parent_epoch
                && document.viewport == viewport
            {
                continue;
            }
            if document.viewport != viewport {
                document.set_viewport(viewport);
            }
            document.set_frame_viewport_epoch(parent_epoch);
        }
    }

    fn frame_container_size(
        &mut self,
        parent: FrameId,
        container: crate::dom::tree::NodeId,
    ) -> Option<(u32, u32)> {
        let document = self.frames.get(&parent)?;
        let world = document.world();
        let world = world.borrow();
        let mut parsed = world.document_mut(container)?;
        crate::render::resolve_until_settled(
            &mut parsed.document.base,
            world.runtime.animation_seconds(),
        );
        let node = parsed.document.base.get_node(container.node)?;
        let layout = node.final_layout();
        let width = layout.size.width
            - layout.border.left
            - layout.border.right
            - layout.padding.left
            - layout.padding.right;
        let height = layout.size.height
            - layout.border.top
            - layout.border.bottom
            - layout.padding.top
            - layout.padding.bottom;
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "a laid-out iframe box is a small non-negative length"
        )]
        Some((
            width.max(0.0).round() as u32,
            height.max(0.0).round() as u32,
        ))
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
    fn seed_frame_history(&mut self, frame: FrameId) {
        self.record_frame_history(frame, None, false, false, None);
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
    fn record_navigation(
        &mut self,
        frame: FrameId,
        initiator: FrameId,
        navigation: &FrameNavigation,
        replace: bool,
    ) {
        if navigation.srcdoc.is_none()
            && navigation.spec.is_empty()
            && matches!(&navigation.target, NavigationTarget::Container(_))
        {
            return;
        }
        let url = if navigation.srcdoc.is_some() {
            Url::parse("about:srcdoc").ok()
        } else {
            self.frames
                .get(&initiator)
                .and_then(|document| document.resolve_frame_url(&navigation.spec))
        };
        // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#parse-a-url
        let Some(url) = url else {
            return;
        };
        let snapshot = url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc");
        self.record_frame_history(
            frame,
            Some(navigation.clone()),
            snapshot,
            replace,
            Some(url),
        );
    }

    fn next_history_entry_id(&mut self) -> EntryId {
        let raw = self.next_history_entry;
        self.next_history_entry = self.next_history_entry.saturating_add(1);
        EntryId::new((1u64 << 63) | raw)
    }

    pub fn evict_history_entries(&mut self, entries: &[EntryId]) {
        for id in entries {
            self.entry_cache.remove(id);
        }
    }

    fn record_frame_history(
        &mut self,
        frame: FrameId,
        navigation: Option<FrameNavigation>,
        snapshot: bool,
        replace: bool,
        url: Option<Url>,
    ) {
        if frame == FrameId::MAIN {
            return;
        }
        let state = snapshot
            .then(|| self.frames.get(&frame).map(Document::local_document_state))
            .flatten();
        let initial = navigation.is_none();
        let entry = FrameHistoryEntry {
            navigation,
            state,
            same_document: None,
        };
        let standalone = self.joint_history.is_some();
        let pending = !standalone
            && url
                .as_ref()
                .is_some_and(|url| matches!(url.scheme(), "http" | "https"));
        let entry_id = self.next_history_entry_id();
        if pending {
            self.pending_entries.insert(frame, (entry_id, entry));
        } else {
            self.pending_entries.remove(&frame);
            self.entry_cache.insert(entry_id, entry);
        }
        let event = match url {
            Some(url) => BrowserEvent::NavigationStarted {
                url: url.to_string(),
                replace,
                entry: entry_id,
                pending,
            },
            None => BrowserEvent::FrameAdded {
                url: self.frames.get(&frame).map_or_else(
                    || about_blank().to_string(),
                    |document| document.url().to_string(),
                ),
                entry: entry_id,
            },
        };
        if standalone {
            let evicted = if let Some(joint) = self.joint_history.as_mut() {
                if initial {
                    joint.join(frame, entry_id);
                    Vec::new()
                } else if replace {
                    joint.replace(frame, entry_id)
                } else {
                    joint.push(frame, entry_id)
                }
            } else {
                Vec::new()
            };
            self.evict_history_entries(&evicted);
            self.standalone_navigated(frame);
        } else {
            self.pending_events.push((frame, event));
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#getting-the-history-object-length-and-index
    fn standalone_navigated(&mut self, frame: FrameId) {
        let Some(snapshot) = self.standalone_snapshot(None) else {
            return;
        };
        if let Some(document) = self.frames.get_mut(&frame) {
            document.update_history_mirror(&snapshot);
        }
        self.sync_standalone_histories();
    }

    fn sync_standalone_histories(&mut self) {
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        for frame in frames {
            let Some(current) = self
                .frames
                .get(&frame)
                .map(|document| document.world().borrow().doc().history.clone())
            else {
                continue;
            };
            let Some(joint) = self.joint_history.as_ref() else {
                return;
            };
            if current.length == joint.steps.len() && current.index == joint.index {
                continue;
            }
            let Some(snapshot) = self.standalone_snapshot(current.state) else {
                continue;
            };
            if let Some(document) = self.frames.get_mut(&frame) {
                document.update_history_mirror(&snapshot);
            }
        }
    }

    fn standalone_snapshot(
        &self,
        state: Option<String>,
    ) -> Option<crate::protocol::HistorySnapshot> {
        let joint = self.joint_history.as_ref()?;
        Some(crate::protocol::HistorySnapshot {
            length: joint.steps.len(),
            index: joint.index,
            state,
        })
    }

    fn set_frame_history(&mut self, frame: FrameId, history: &crate::protocol::HistorySnapshot) {
        if let Some(document) = self.frames.get_mut(&frame) {
            document.update_history_mirror(history);
        }
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#apply-the-history-step
    fn install_frame_history(
        &mut self,
        frame: FrameId,
        entry: EntryId,
        url: &str,
        history: &crate::protocol::HistorySnapshot,
        same_document: bool,
        reload: bool,
    ) {
        if frame == FrameId::MAIN {
            return;
        }
        self.pending_entries.remove(&frame);
        if let Some(document) = self.frames.get_mut(&frame) {
            document.cancel_frame_navigation();
        }
        if same_document && !reload {
            let Some(document) = self.frames.get_mut(&frame) else {
                return;
            };
            let _ = document.traverse_history(url, history);
            return;
        }
        let cached = self
            .entry_cache
            .get(&entry)
            .map(|entry| (entry.navigation.clone(), entry.state.clone()));
        let (embedder, container) = {
            let shared = self.runtime.shared.lock();
            (shared.tree.parent(frame), shared.tree.container(frame))
        };
        let Some((navigation, state)) = cached else {
            if !url.is_empty()
                && let Ok(parsed) = Url::parse(url)
                && matches!(parsed.scheme(), "http" | "https" | "about")
            {
                let navigation = FrameNavigation::get(NavigationTarget::Frame(frame), url.into());
                self.navigate_frame(frame, embedder.unwrap_or(frame), &navigation);
                return;
            }
            if let Some(document) = self.frames.get_mut(&frame) {
                let _ = document.traverse_history(url, history);
            }
            return;
        };
        if let Some(state) = state {
            let Some(document) = self.frames.get_mut(&frame) else {
                return;
            };
            let srcdoc = navigation
                .as_ref()
                .and_then(|navigation| navigation.srcdoc.as_deref());
            document.restore_local_document(&state, srcdoc);
            document.set_history(history);
            if let (Some(embedder), Some(container)) = (embedder, container) {
                self.mark_frame_load_pending(container, embedder);
            }
            if let Some(container) = container {
                self.publish_frame_document(container, frame);
            }
        } else if let Some(mut navigation) = navigation {
            // https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer
            if let NavigationReferrer::Client { policy } = &mut navigation.referrer {
                *policy = None;
            }
            self.navigate_frame(frame, embedder.unwrap_or(frame), &navigation);
        } else if let Some(document) = self.frames.get_mut(&frame) {
            document.set_history(history);
        }
    }

    fn frame_mut(&mut self, frame: FrameId) -> Result<&mut Document, TabError> {
        self.frames
            .get_mut(&frame)
            .ok_or(TabError::UnknownFrame { frame: frame.get() })
    }

    pub fn mount_frame(&mut self, frame: FrameId, mount: &Mount) -> Result<(), TabError> {
        if frame == FrameId::MAIN {
            self.init_scripts
                .borrow_mut()
                .clone_from(&mount.head.init_scripts);
            self.bindings.borrow_mut().clone_from(&mount.head.bindings);
            self.set_time_zone(mount.tab.time_zone.clone());
        }
        let mut mounted = None;
        if frame == FrameId::MAIN && self.joint_history.is_some() {
            self.entry_cache.clear();
            self.pending_entries.clear();
            self.joint_history = Some(StandaloneHistory::seed());
            let mut copy = mount.clone();
            copy.head.history = self.standalone_snapshot(None).unwrap_or_default();
            mounted = Some(copy);
        }
        let mount = mounted.as_ref().unwrap_or(mount);
        self.remove_descendants(frame);
        self.frame_mut(frame)?.mount(mount);
        self.reconcile_frames();
        Ok(())
    }

    pub fn open_body(
        &mut self,
        frame: FrameId,
        head: &ResponseHead,
        tab: &crate::protocol::TabState,
    ) -> Result<(), TabError> {
        if frame == FrameId::MAIN {
            self.init_scripts
                .borrow_mut()
                .clone_from(&head.init_scripts);
            self.set_time_zone(tab.time_zone.clone());
        }
        self.remove_descendants(frame);
        let document = self.frame_mut(frame)?;
        // https://w3c.github.io/hr-time/#dfn-time-origin
        if frame == FrameId::MAIN {
            document.begin_navigation();
        }
        document.set_history(&head.history);
        // https://html.spec.whatwg.org/multipage/document-lifecycle.html#creating-and-initializing-a-document-object
        document.set_document_referrer(None);
        document.install_tab_state(tab);
        document.install_head(head, None);
        Ok(())
    }

    pub fn write_body(&mut self, frame: FrameId, bytes: &[u8]) -> Result<(), TabError> {
        self.frame_mut(frame)?.write_body(bytes);
        self.reconcile_frames();
        Ok(())
    }

    pub fn end_body(&mut self, frame: FrameId) -> Result<(), TabError> {
        self.frame_mut(frame)?.end_body();
        self.reconcile_frames();
        Ok(())
    }

    pub fn abort_body(&mut self, frame: FrameId) -> Result<(), TabError> {
        self.frame_mut(frame)?.abort_body();
        self.reconcile_frames();
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#stop-document-loading
    pub fn stop_loading(&mut self, frame: FrameId) -> Result<(), TabError> {
        self.frame_mut(frame)?.stop_loading();
        self.reconcile_frames();
        Ok(())
    }

    #[must_use]
    pub fn frame_ids(&self) -> Vec<FrameId> {
        self.frames.keys().copied().collect()
    }

    pub fn eval_in(&mut self, frame: FrameId, source: &str) -> Result<String, TabError> {
        let result = self.frame_mut(frame)?.eval(source);
        self.reconcile_frames();
        result
    }

    pub fn execute_remote_in(
        &mut self,
        frame: FrameId,
        source: crate::ScriptSource<&str>,
        timeout: Option<Duration>,
    ) -> Result<RemoteValue, TabError> {
        let result = self.frame_mut(frame)?.execute_remote(source, timeout);
        self.reconcile_frames();
        result
    }

    pub fn set_viewport(&mut self, frame: FrameId, viewport: Viewport) -> Result<(), TabError> {
        if frame == FrameId::MAIN {
            let frames: Vec<FrameId> = self.frames.keys().copied().collect();
            for id in frames {
                if let Some(document) = self.frames.get_mut(&id) {
                    document.set_viewport(viewport);
                }
            }
            return Ok(());
        }
        self.frame_mut(frame)?.set_viewport(viewport);
        Ok(())
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Emulation/#method-setUserAgentOverride
    pub fn set_identity(&mut self, identity: net::ValidIdentity) {
        *self.runtime.identity.borrow_mut() = identity;
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Emulation/#method-setTimezoneOverride
    // https://tc39.es/ecma262/#sec-systemtimezoneidentifier
    pub fn set_time_zone(&mut self, zone: Option<crate::protocol::TimeZone>) {
        self.runtime
            .js_runtime
            .set_time_zone(zone.unwrap_or_else(crate::protocol::TimeZone::host));
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-addScriptToEvaluateOnNewDocument
    pub fn add_init_script(&mut self, id: u64, source: &str, run_immediately: bool) {
        self.init_scripts.borrow_mut().push((id, source.to_owned()));
        if !run_immediately {
            return;
        }
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        for frame in frames {
            if let Some(document) = self.frames.get_mut(&frame) {
                document.run_init_script(source);
            }
        }
    }

    pub fn remove_init_script(&mut self, id: u64) {
        self.init_scripts
            .borrow_mut()
            .retain(|(script_id, _)| *script_id != id);
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-addBinding
    pub fn add_binding(&mut self, name: &str, run_immediately: bool) {
        if !self.bindings.borrow().iter().any(|binding| binding == name) {
            self.bindings.borrow_mut().push(name.to_owned());
        }
        if !run_immediately {
            return;
        }
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        for frame in frames {
            if let Some(document) = self.frames.get_mut(&frame) {
                document.run_binding(name);
            }
        }
    }

    pub fn content_size(&mut self, frame: FrameId) -> Result<(f32, f32), TabError> {
        Ok(self.frame_mut(frame)?.content_size())
    }

    pub fn document_state(&self, frame: FrameId) -> Result<crate::DocumentLoadState, TabError> {
        let document = self
            .frames
            .get(&frame)
            .ok_or(TabError::UnknownFrame { frame: frame.get() })?;
        let world = document.world();
        let world = world.borrow();
        Ok(crate::DocumentLoadState {
            ready_state: world.main_ready_state(),
            url: world.doc().document_url.as_str().to_owned(),
        })
    }

    pub fn document_generation(&self, frame: FrameId) -> Result<u64, TabError> {
        let document = self
            .frames
            .get(&frame)
            .ok_or(TabError::UnknownFrame { frame: frame.get() })?;
        let world = document.world();
        let world = world.borrow();
        let generation = world
            .main_document_id()
            .ok_or(TabError::RendererUnavailable {
                message: "no document loaded".into(),
            })?;
        Ok(u64::from(generation))
    }

    pub fn dom(
        &mut self,
        frame: FrameId,
        request: &crate::DomRequest,
    ) -> Result<crate::DomReply, TabError> {
        self.frame_mut(frame)?.dom(request)
    }

    pub fn screenshot_frame(
        &mut self,
        frame: FrameId,
        request: &crate::ScreenshotRequest,
    ) -> Result<Vec<u8>, TabError> {
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-captureScreenshot
        let image = self.render_frame(frame, request)?;
        crate::render::encode_screenshot(&image, request.format).map_err(|error| TabError::Render {
            message: error.to_string(),
        })
    }

    pub fn render_frame(
        &mut self,
        frame: FrameId,
        request: &crate::ScreenshotRequest,
    ) -> Result<crate::RgbaImage, TabError> {
        // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-captureScreenshot
        // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity — a requested paint is a rendering opportunity, so it consumes one rendering update and then paints what that update produced.
        self.update_rendering();
        let (css_width, css_height) =
            capture_sides(request.viewport_width, request.viewport_height)?;
        let document = self
            .frames
            .get(&frame)
            .ok_or(TabError::UnknownFrame { frame: frame.get() })?;
        let viewport = Viewport::new(css_width, css_height, document.viewport.device_scale_factor);
        let previous = document.viewport;
        let (width, height) = viewport.physical_size();
        let world = document.world();
        let (image, passes) = {
            let world = world.borrow();
            let Some(mut parsed) = world.main_document_mut() else {
                return Err(TabError::RendererUnavailable {
                    message: "no document to render".into(),
                });
            };
            let resized = previous != viewport;
            if resized {
                parsed
                    .document
                    .base
                    .set_viewport(crate::document::blitz_viewport(viewport));
            }
            sync_canvas_images(&world, &mut parsed);
            let mut passes = crate::render::resolve_until_settled(
                &mut parsed.document.base,
                world.runtime.animation_seconds(),
            );
            let painted = self.scene.paint(
                &mut parsed.document.base,
                width,
                height,
                viewport.device_scale_factor.get(),
                request.omit_background,
            );
            if resized {
                parsed
                    .document
                    .base
                    .set_viewport(crate::document::blitz_viewport(previous));
                passes += crate::render::resolve_until_settled(
                    &mut parsed.document.base,
                    world.runtime.animation_seconds(),
                );
            }
            let image = painted.map_err(|error| TabError::Render {
                message: error.to_string(),
            })?;
            (image, passes)
        };
        if passes > 0
            && let Some(document) = self.frames.get_mut(&frame)
        {
            document.bump_layout_epoch();
        }
        crop(image, request, viewport.device_scale_factor.get())
    }

    pub fn take_events(&mut self) -> Result<Vec<(FrameId, RendererEvent)>, TabError> {
        let mut events = Vec::new();
        for (&frame, document) in &mut self.frames {
            let pending = document
                .take_events()
                .map_err(|()| TabError::RendererUnavailable {
                    message: "the retained event limit was exceeded".into(),
                })?;
            events.extend(pending.into_iter().map(|(seq, event)| (seq, frame, event)));
        }
        events.sort_by_key(|(seq, _, _)| *seq);
        Ok(events
            .into_iter()
            .map(|(_, frame, event)| (frame, event))
            .collect())
    }

    pub fn take_renderer_events(&mut self) -> Result<Vec<(FrameId, RendererEvent)>, TabError> {
        let mut out: Vec<(FrameId, RendererEvent)> = std::mem::take(&mut self.pending_events)
            .into_iter()
            .map(|(frame, event)| (frame, RendererEvent::Browser(event)))
            .collect();
        for (frame, event) in self.take_events()? {
            if frame != FrameId::MAIN
                && matches!(
                    &event,
                    RendererEvent::Browser(BrowserEvent::Navigated { .. })
                )
                && let Some((entry_id, entry)) = self.pending_entries.remove(&frame)
            {
                self.entry_cache.insert(entry_id, entry);
            }
            out.push((frame, event));
        }
        out.extend(
            std::mem::take(&mut self.deferred_events)
                .into_iter()
                .map(|(frame, event)| (frame, RendererEvent::Browser(event))),
        );
        Ok(out)
    }

    pub fn take_browser_events(&mut self) -> Result<Vec<(FrameId, BrowserEvent)>, TabError> {
        Ok(self
            .take_renderer_events()?
            .into_iter()
            .filter_map(|(frame, event)| event.into_browser().map(|event| (frame, event)))
            .collect())
    }

    pub fn add_js_waiter(
        &mut self,
        id: u64,
        frame: FrameId,
        source: crate::protocol::ScriptSource,
    ) {
        self.js_waiters.push(JsWaiter { id, frame, source });
    }

    pub fn cancel_js_waiter(&mut self, id: u64) {
        self.js_waiters.retain(|waiter| waiter.id != id);
    }

    pub fn settle_js_waiters(&mut self) -> Vec<u64> {
        if self.js_waiters.is_empty() {
            return Vec::new();
        }
        let waiters = std::mem::take(&mut self.js_waiters);
        let mut settled = Vec::new();
        let mut pending = Vec::with_capacity(waiters.len());
        for waiter in waiters {
            let hit = matches!(
                self.execute_remote_in(waiter.frame, waiter.source.as_ref(), None),
                Ok(RemoteValue::Bool(true))
            );
            if hit {
                settled.push(waiter.id);
            } else {
                pending.push(waiter);
            }
        }
        self.js_waiters = pending;
        settled
    }

    #[must_use]
    pub fn drain_ready(&mut self) -> bool {
        self.drain_ready_until(std::time::Instant::now() + crate::TURN_SCRIPT_BUDGET)
    }

    #[must_use]
    pub fn drain_ready_until(&mut self, deadline: std::time::Instant) -> bool {
        self.drain_ready_slice(deadline, deadline)
    }

    #[must_use]
    pub fn drain_ready_slice(
        &mut self,
        yield_deadline: std::time::Instant,
        script_deadline: std::time::Instant,
    ) -> bool {
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#dom-iframe-contentdocument
        // https://html.spec.whatwg.org/multipage/webappapis.html#task-queue
        let _turn = self.runtime.open_turn(script_deadline);
        self.reconcile_frames();
        let mut steps = 0_usize;
        loop {
            if self.runtime.stop.is_set() {
                return false;
            }
            if steps >= MAX_DRAIN_STEPS || std::time::Instant::now() >= yield_deadline {
                return self.has_ready_work();
            }
            steps += 1;
            self.drain_storage_events();
            let mut ran = false;
            let frames: Vec<FrameId> = self.frames.keys().copied().collect();
            for frame in frames {
                if std::time::Instant::now() >= yield_deadline {
                    return self.has_ready_work();
                }
                let more = self
                    .frames
                    .get_mut(&frame)
                    .is_some_and(Document::drain_step);
                if more {
                    ran = true;
                    self.reconcile_frames();
                }
            }
            // https://html.spec.whatwg.org/multipage/workers.html#worker-processing-model
            let now = self.runtime.now();
            let epoch = self.runtime.animation_epoch;
            // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering
            if self.rendering_due(now) {
                self.update_rendering();
                ran = true;
            }
            let mut workers_ran = false;
            self.runtime.worker_dir.with_workers(|workers| {
                for worker in workers.values_mut() {
                    if std::time::Instant::now() >= yield_deadline {
                        break;
                    }
                    if worker.wake_due_timer(now, epoch) {
                        workers_ran = true;
                    }
                }
            });
            if workers_ran {
                ran = true;
                self.reconcile_frames();
            }
            self.runtime.worker_dir.remove_closed();
            if !ran {
                if self.reconcile_frames() {
                    continue;
                }
                break;
            }
        }
        false
    }

    #[must_use]
    pub fn has_ready_work(&self) -> bool {
        let now = self.runtime.now();
        let epoch = self.runtime.animation_epoch;
        // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity
        self.rendering_due(now)
            || self.frames.values().any(Document::has_ready_work)
            || self.runtime.worker_dir.with_workers(|workers| {
                workers
                    .values()
                    .any(|worker| worker.has_due_timer(now, epoch))
            })
            || self.runtime.has_worker_requests()
            || !self.runtime.shared.lock().deliveries.is_empty()
    }

    #[must_use]
    pub fn has_active_workers(&self) -> bool {
        self.runtime
            .worker_dir
            .with_workers(|workers| workers.values().any(WorkerHandle::is_active))
    }

    #[must_use]
    pub fn has_pending_dials(&self) -> bool {
        self.frames.values().any(Document::has_pending_dials)
            || self.runtime.shared.has_keepalive_fetches()
            || self
                .runtime
                .worker_dir
                .with_workers(|workers| workers.values().any(WorkerHandle::has_pending_dials))
    }

    pub fn receive_remote_window_message(&mut self, message: crate::protocol::PostedMessage) {
        if let Some(document) = self.frames.get_mut(&FrameId::MAIN) {
            document.push_remote_message(message);
        }
    }

    pub fn traverse_history(
        &mut self,
        url: &str,
        history: &crate::protocol::HistorySnapshot,
    ) -> Result<(), TabError> {
        let document = self
            .frames
            .get_mut(&FrameId::MAIN)
            .ok_or(TabError::UnknownFrame {
                frame: FrameId::MAIN.get(),
            })?;
        document.traverse_history(url, history)
    }

    pub fn set_history(&mut self, frame: FrameId, history: &crate::protocol::HistorySnapshot) {
        self.set_frame_history(frame, history);
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#traverse-the-history-by-a-delta
    pub fn traverse_embedded_history(&mut self, frame: FrameId, delta: i32) {
        let Some(joint) = self.joint_history.as_ref() else {
            return;
        };
        // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-history-go
        if delta == 0 {
            let Some(entry_id) = joint.entry_at(joint.index, frame) else {
                return;
            };
            let Some((url, same_document, state)) = self.embedded_entry(entry_id) else {
                return;
            };
            let snapshot = self.standalone_snapshot(state).unwrap_or_default();
            self.install_frame_history(frame, entry_id, &url, &snapshot, same_document, true);
            return;
        }
        let Some(target) = joint.target(delta) else {
            return;
        };
        let length = joint.steps.len();
        let current_step = joint.index;
        let target_entries = joint.steps[target].clone();
        let current_entries = joint.steps[current_step].clone();
        let moves: Vec<(FrameId, EntryId)> = self
            .frames
            .keys()
            .copied()
            .filter_map(|id| {
                let current = current_entries.get(&id).copied();
                let target_entry = target_entries.get(&id).copied()?;
                (Some(target_entry) != current).then_some((id, target_entry))
            })
            .collect();
        if moves.iter().any(|(frame, _)| *frame == FrameId::MAIN) {
            return;
        }
        for (frame, entry_id) in moves {
            let Some((url, same_document, state)) = self.embedded_entry(entry_id) else {
                continue;
            };
            let snapshot = crate::protocol::HistorySnapshot {
                length,
                index: target,
                state,
            };
            self.install_frame_history(frame, entry_id, &url, &snapshot, same_document, false);
        }
        if let Some(joint) = self.joint_history.as_mut() {
            joint.index = target;
        }
        self.sync_standalone_histories();
    }

    fn embedded_entry(&self, entry_id: EntryId) -> Option<(String, bool, Option<String>)> {
        let entry = self.entry_cache.get(&entry_id)?;
        if let Some(entry) = &entry.same_document {
            return Some((entry.url.clone(), true, Some(entry.state.clone())));
        }
        let url = entry
            .navigation
            .as_ref()
            .map_or_else(String::new, |navigation| navigation.spec.clone());
        Some((url, false, None))
    }

    fn apply_standalone_history_update(
        &mut self,
        frame: FrameId,
        update: crate::document::HistoryUpdate,
    ) {
        use crate::protocol::HistoryHandling;
        if self.joint_history.is_none() {
            return;
        }
        let entry_id = self.next_history_entry_id();
        let same_doc = SameDocumentEntry {
            url: update.url,
            state: update.state,
        };
        let evicted = match update.handling {
            HistoryHandling::Push => {
                if frame != FrameId::MAIN {
                    self.entry_cache.insert(
                        entry_id,
                        FrameHistoryEntry {
                            same_document: Some(same_doc),
                            ..FrameHistoryEntry::default()
                        },
                    );
                }
                self.joint_history
                    .as_mut()
                    .map_or_default(|joint| joint.push(frame, entry_id))
            }
            HistoryHandling::Replace => {
                if frame != FrameId::MAIN
                    && let Some(active) = self
                        .joint_history
                        .as_ref()
                        .and_then(|joint| joint.entry_at(joint.index, frame))
                    && let Some(slot) = self.entry_cache.get_mut(&active)
                {
                    slot.same_document = Some(same_doc);
                }
                Vec::new()
            }
        };
        self.evict_history_entries(&evicted);
        self.sync_standalone_histories();
    }

    pub fn traverse_frame_history(
        &mut self,
        frame: FrameId,
        entry: EntryId,
        url: &str,
        history: &crate::protocol::HistorySnapshot,
        same_document: bool,
        reload: bool,
    ) -> Result<(), TabError> {
        if !self.frames.contains_key(&frame) {
            return Err(TabError::UnknownFrame { frame: frame.get() });
        }
        self.install_frame_history(frame, entry, url, history, same_document, reload);
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts
    pub fn receive_broadcast_message(
        &mut self,
        origin: &crate::protocol::StorageKey,
        name: &str,
        payload: &str,
        source: Option<u64>,
    ) {
        let message = crate::messaging::SerializedMessage::new(payload.to_owned(), Vec::new());
        for document in self.frames.values_mut() {
            // https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts
            if document.storage_key().as_ref() != Some(origin) {
                continue;
            }
            if !document.world().borrow().is_attached() {
                continue;
            }
            document.push_broadcast_message(
                origin.to_string(),
                name.to_owned(),
                message.clone(),
                source,
            );
        }
        let origin_string = origin.to_string();
        self.runtime.worker_dir.with_workers(|workers| {
            for worker in workers.values_mut() {
                if !worker.has_origin(origin.origin()) {
                    continue;
                }
                worker.queue_broadcast(
                    origin_string.clone(),
                    name.to_owned(),
                    message.clone(),
                    source,
                );
            }
        });
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts
    fn broadcast_local(
        &mut self,
        origin: &url::Origin,
        name: &str,
        message: &crate::messaging::SerializedMessage,
        channel: u64,
    ) {
        let origin_string = origin.unicode_serialization();
        for document in self.frames.values_mut() {
            let world = document.world();
            if world.borrow().doc().origin != *origin || !world.borrow().is_attached() {
                continue;
            }
            document.push_broadcast_message(
                origin_string.clone(),
                name.to_owned(),
                message.clone(),
                Some(channel),
            );
        }
        self.runtime.worker_dir.with_workers(|workers| {
            for worker in workers.values_mut() {
                if !worker.has_origin(origin) {
                    continue;
                }
                worker.queue_broadcast(
                    origin_string.clone(),
                    name.to_owned(),
                    message.clone(),
                    Some(channel),
                );
            }
        });
    }

    pub fn receive_storage_event(&mut self, event: PendingStorageEvent) {
        self.runtime.pending_storage.borrow_mut().push(event);
    }

    fn drain_storage_events(&mut self) {
        let pending: Vec<PendingStorageEvent> =
            std::mem::take(&mut *self.runtime.pending_storage.borrow_mut());
        for event in pending {
            self.queue_storage_event(&event);
        }
    }

    // https://html.spec.whatwg.org/multipage/webstorage.html#concept-storage-broadcast
    fn queue_storage_event(&mut self, event: &PendingStorageEvent) {
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        for frame in frames {
            if event.source == Some(frame) {
                continue;
            }
            let Some(document) = self.frames.get_mut(&frame) else {
                continue;
            };
            if document.storage_key().as_ref() != Some(&event.origin) {
                continue;
            }
            document.push_storage_event(event.clone());
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        let epoch = self.runtime.animation_epoch;
        self.frames
            .values()
            .filter_map(Document::next_deadline)
            .chain(self.runtime.worker_dir.with_workers(|workers| {
                workers
                    .values()
                    .filter_map(|worker| worker.next_deadline(epoch))
                    .min()
            }))
            .chain(self.frame_deadline())
            .min()
    }

    fn reconcile_frames(&mut self) -> bool {
        let mut applied = false;
        loop {
            let workers = self.adopt_worker_requests();
            let adopted = self.adopt_pending_frames();
            self.sync_child_frame_viewports();
            let standalone = self.joint_history.is_some();
            let removed = self.runtime.shared.lock().take_removed_frames();
            for (frame, container) in &removed {
                if let Some(container) = container {
                    self.runtime.registry.borrow_mut().forget_frame(*container);
                }
                self.runtime
                    .registry
                    .borrow_mut()
                    .forget_frame_world(self.runtime.engine_id, *frame);
                self.drop_frame_document(*frame);
                self.pending_entries.remove(frame);
                if let Some(joint) = self.joint_history.as_mut() {
                    let evicted = joint.leave(*frame);
                    self.evict_history_entries(&evicted);
                }
                if !standalone {
                    self.pending_events
                        .push((*frame, BrowserEvent::FrameRemoved));
                }
                self.runtime.services.frame_destroyed(*frame);
            }
            let PendingWork {
                removed_containers,
                navigations,
                traversals,
                history_updates,
                streams,
                ran_scripts,
            } = self.take_pending_work();
            let deliveries = self.runtime.shared.lock().take_deliveries();
            let had_work = workers
                || adopted
                || ran_scripts
                || !removed_containers.is_empty()
                || !navigations.is_empty()
                || !traversals.is_empty()
                || !history_updates.is_empty()
                || !streams.is_empty()
                || !deliveries.is_empty();
            for container in removed_containers {
                self.remove_subtree(container);
            }
            // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-history-back
            if standalone {
                for (frame, update) in history_updates {
                    self.apply_standalone_history_update(frame, update);
                }
            }
            self.apply_navigations(navigations);
            // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
            let replayed = self.flush_pending_proxy_sets();
            if standalone {
                for (frame, delta) in traversals {
                    self.traverse_embedded_history(frame, delta);
                }
            } else {
                self.deferred_events.extend(
                    traversals
                        .into_iter()
                        .map(|(frame, delta)| (frame, BrowserEvent::HistoryTraversal { delta })),
                );
            }
            self.publish_streams(streams);
            self.apply_deliveries(deliveries);
            self.flush_embedder_csp();
            let fired_load = self.fire_ready_frame_loads();
            if !had_work && !fired_load && !replayed {
                break;
            }
            applied = true;
        }
        applied
    }

    fn take_pending_work(&mut self) -> PendingWork {
        let mut work = PendingWork::default();
        let frame_ids: Vec<FrameId> = self.frames.keys().copied().collect();
        for frame in frame_ids {
            let Some(document) = self.frames.get_mut(&frame) else {
                continue;
            };
            work.ran_scripts |= document.run_deferred_scripts();
            work.removed_containers
                .extend(document.take_removed_containers());
            work.navigations.extend(
                document
                    .take_frame_navigations()
                    .into_iter()
                    .map(|navigation| (frame, navigation)),
            );
            work.traversals.extend(
                document
                    .take_frame_traversals()
                    .into_iter()
                    .map(|delta| (frame, delta)),
            );
            work.history_updates.extend(
                document
                    .take_history_updates()
                    .into_iter()
                    .map(|update| (frame, update)),
            );
            if let Some(closed) = document.take_stream_publish() {
                work.streams.push((frame, closed));
            }
        }
        work
    }

    // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
    fn flush_pending_proxy_sets(&mut self) -> bool {
        let pending: Vec<FrameId> = self
            .frames
            .iter()
            .filter(|(_, document)| document.needs_proxy_sets_replay())
            .map(|(&frame, _)| frame)
            .collect();
        let mut replayed = false;
        for frame in pending {
            if !self.frames.get(&frame).is_some_and(Document::has_realm) {
                continue;
            }
            // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate
            if self
                .frames
                .get(&frame)
                .is_some_and(Document::has_pending_frame_load)
            {
                continue;
            }
            let writers: Vec<FrameId> = self.frames.keys().copied().collect();
            for writer in writers {
                if let Some(document) = self.frames.get_mut(&writer) {
                    document.flush_frame_proxy_sets(frame);
                }
            }
            if let Some(document) = self.frames.get_mut(&frame) {
                document.mark_proxy_sets_replayed();
            }
            replayed = true;
        }
        replayed
    }

    // https://fetch.spec.whatwg.org/#keepalive-flag
    fn drop_frame_document(&mut self, frame: FrameId) {
        if let Some(mut document) = self.frames.remove(&frame) {
            document.flush_keepalive_fetches();
        }
    }

    fn remove_subtree(&mut self, container: crate::dom::tree::NodeId) {
        let Some(child) = self
            .runtime
            .shared
            .lock()
            .tree
            .frame_for_container(container)
        else {
            return;
        };
        let descendants: Vec<crate::dom::tree::NodeId> = {
            let shared = self.runtime.shared.lock();
            shared
                .tree
                .children(child)
                .iter()
                .filter_map(|&nested| shared.tree.container(nested))
                .collect()
        };
        for nested in descendants {
            self.remove_subtree(nested);
        }
        if let Some(parent) = self.runtime.shared.lock().tree.parent(child)
            && let Some(document) = self.frames.get_mut(&parent)
        {
            document.cancel_frame_load(container);
        }
        self.runtime.registry.borrow_mut().forget_frame(container);
        self.runtime
            .registry
            .borrow_mut()
            .forget_frame_world(self.runtime.engine_id, child);
        {
            let mut shared = self.runtime.shared.lock();
            shared.tree.remove(child);
            shared.forget_document(child);
        }
        self.drop_frame_document(child);
        self.pending_entries.remove(&child);
        if let Some(joint) = self.joint_history.as_mut() {
            let evicted = joint.leave(child);
            self.evict_history_entries(&evicted);
        }
        if self.joint_history.is_none() {
            self.pending_events
                .push((child, BrowserEvent::FrameRemoved));
        }
        self.runtime.services.frame_destroyed(child);
    }

    fn remove_descendants(&mut self, parent: FrameId) {
        let containers: Vec<crate::dom::tree::NodeId> = {
            let shared = self.runtime.shared.lock();
            shared
                .tree
                .children(parent)
                .iter()
                .filter_map(|&child| shared.tree.container(child))
                .collect()
        };
        for container in containers {
            self.remove_subtree(container);
        }
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    fn navigate_frame(
        &mut self,
        child: FrameId,
        initiator: FrameId,
        navigation: &FrameNavigation,
    ) -> NavOutcome {
        let (embedder, container) = {
            let shared = self.runtime.shared.lock();
            (shared.tree.parent(child), shared.tree.container(child))
        };
        // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
        if let Some(markup) = &navigation.srcdoc {
            self.install_sandbox(child, navigation);
            self.load_frame_srcdoc(child, initiator, markup);
            if let (Some(embedder), Some(container)) = (embedder, container) {
                self.mark_frame_load_pending(container, embedder);
            }
            return NavOutcome::Loaded;
        }
        // https://html.spec.whatwg.org/multipage/urls-and-fetching.html#parse-a-url
        let blank = navigation.spec.is_empty()
            && matches!(navigation.target, NavigationTarget::Container(_));
        let resolved = (!blank)
            .then(|| {
                self.frames
                    .get(&initiator)
                    .and_then(|document| document.resolve_frame_url(&navigation.spec))
            })
            .flatten();
        let Some(url) = resolved else {
            if blank {
                // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-origin
                self.install_sandbox(child, navigation);
                self.keep_initial_blank(child, initiator);
            }
            if let (Some(embedder), Some(container)) = (embedder, container) {
                self.mark_frame_load_pending(container, embedder);
            }
            return NavOutcome::KeptDocument;
        };
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-fragment
        if url.fragment().is_some()
            && let Some(document) = self.frames.get(&child)
            && same_document_url(&document.world().borrow().doc().document_url, &url)
        {
            document.queue_fragment_navigation(url);
            return NavOutcome::Fragment;
        }
        if !self.load_frame_url(child, &url, initiator, navigation) {
            return NavOutcome::KeptDocument;
        }
        if let (Some(embedder), Some(container)) = (embedder, container) {
            self.mark_frame_load_pending(container, embedder);
        }
        NavOutcome::Loaded
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#sandboxed-navigation-browsing-context-flag
    fn sandbox_allows_navigation(&self, initiator: FrameId, chosen: FrameId) -> bool {
        if initiator == chosen {
            return true;
        }
        let Some(source) = self.frames.get(&initiator) else {
            return true;
        };
        let (flags, activated) = {
            let world = source.world();
            let world = world.borrow();
            (world.doc().sandbox, world.user_activation_active())
        };
        let shared = self.runtime.shared.lock();
        let tree = &shared.tree;
        if tree.is_inclusive_descendant(initiator, chosen)
            || tree.auxiliary_opener(chosen) == Some(initiator)
        {
            return true;
        }
        if tree.top_level(initiator) == chosen {
            let flag = if activated {
                crate::protocol::SandboxFlag::TopLevelNavigationWithUserActivation
            } else {
                crate::protocol::SandboxFlag::TopLevelNavigationWithoutUserActivation
            };
            return !flags.contains(flag);
        }
        !flags.contains(crate::protocol::SandboxFlag::Navigation)
    }

    fn install_sandbox(&mut self, child: FrameId, navigation: &FrameNavigation) {
        if let Some(document) = self.frames.get(&child) {
            document
                .world()
                .borrow_mut()
                .install_sandbox(navigation.sandbox);
        }
    }

    // https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer
    // https://html.spec.whatwg.org/multipage/links.html#hyperlink-referrer-policy
    fn navigation_referrer(
        &self,
        initiator: FrameId,
        navigation: &FrameNavigation,
    ) -> (crate::protocol::ReferrerRequest, net::ReferrerPolicy) {
        let policy = match navigation.referrer {
            NavigationReferrer::NoReferrer => {
                return (
                    crate::protocol::ReferrerRequest::NoReferrer,
                    net::ReferrerPolicy::NoReferrer,
                );
            }
            NavigationReferrer::Client { policy } => policy,
        };
        match self.frames.get(&initiator) {
            Some(document) => {
                let world = document.world();
                let world = world.borrow();
                let doc = world.doc();
                (
                    crate::protocol::ReferrerRequest::Client {
                        url: doc.referrer_url.clone(),
                    },
                    policy.or(doc.policy.referrer_policy).unwrap_or_default(),
                )
            }
            None => (
                crate::protocol::ReferrerRequest::NoReferrer,
                policy.unwrap_or_default(),
            ),
        }
    }

    // https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer
    fn local_frame_referrer(
        &self,
        initiator: FrameId,
        navigation: &FrameNavigation,
        target: &Url,
    ) -> Option<Url> {
        let (referrer, policy) = self.navigation_referrer(initiator, navigation);
        let referrer = match referrer {
            crate::protocol::ReferrerRequest::NoReferrer => net::Referrer::NoReferrer,
            crate::protocol::ReferrerRequest::Url(url) => net::Referrer::Url(url),
            crate::protocol::ReferrerRequest::Client { url } => match self.frames.get(&initiator) {
                Some(document) => {
                    let world = document.world();
                    let world = world.borrow();
                    net::Referrer::Client(net::ReferrerClient {
                        origin: world.doc().origin.clone(),
                        url,
                    })
                }
                None => net::Referrer::NoReferrer,
            },
        };
        net::determine_referrer(policy, &referrer, target)
    }

    // https://html.spec.whatwg.org/multipage/browsers.html#determining-navigation-params-policy-container
    fn inherited_policy(&self, parent: FrameId) -> PolicyContainer {
        self.frames
            .get(&parent)
            .map_or_default(|document| document.world().borrow().doc().policy.clone())
    }

    fn inherit_policy(&self, child: FrameId, parent: FrameId) {
        let policy = self.inherited_policy(parent);
        if let Some(document) = self.frames.get(&child) {
            document.world().borrow().doc_mut().policy = policy;
        }
    }

    fn keep_initial_blank(&mut self, child: FrameId, parent: FrameId) {
        let inherited = self.frames.get(&parent).map(|document| {
            let world = document.world();
            let world = world.borrow();
            let doc = world.doc();
            (
                document.inherited_url(),
                world.cookie_url(),
                document.referrer_url(),
                crate::document::InheritedOrigin {
                    origin: doc.origin.clone(),
                    domain: Rc::clone(&doc.domain),
                },
            )
        });
        if self
            .frames
            .get(&child)
            .is_some_and(Document::is_initial_blank)
        {
            self.inherit_policy(child, parent);
            return;
        }
        let Some(document) = self.frames.get_mut(&child) else {
            return;
        };
        match inherited {
            Some((url, cookie_url, referrer, inherited)) => {
                document.load_about_blank(Some(&url), &cookie_url, Some(inherited));
                document.set_document_referrer(Some(referrer));
            }
            None => {
                document.load_about_blank(Some(&about_blank()), &about_blank(), None);
            }
        }
        self.inherit_policy(child, parent);
    }

    fn frame_src_applies(&self, child: FrameId, url: &Url) -> bool {
        if self.runtime.shared.lock().tree.parent(child).is_none() {
            return false;
        }
        if !matches!(url.scheme(), "http" | "https" | "data" | "blob") {
            return false;
        }
        let Some(document) = self.frames.get(&child) else {
            return false;
        };
        let mut current = document.url().clone();
        let mut next = url.clone();
        current.set_fragment(None);
        next.set_fragment(None);
        current != next
    }

    // https://w3c.github.io/webappsec-csp/#frame-ancestors-navigation-response
    fn ancestor_urls(&self, embedder: Option<FrameId>) -> Vec<Url> {
        let mut ancestors = Vec::new();
        let mut cursor = embedder;
        while let Some(frame) = cursor {
            let Some(document) = self.frames.get(&frame) else {
                break;
            };
            ancestors.push(document.url().clone());
            cursor = self.runtime.shared.lock().tree.parent(frame);
        }
        ancestors
    }

    // https://w3c.github.io/webappsec-csp/#should-request-be-blocked-by-content-security-policy
    fn frame_src_blocked(&mut self, embedder: FrameId, child: FrameId, url: &Url) -> bool {
        let violations = {
            let Some(document) = self.frames.get(&embedder) else {
                return false;
            };
            let world = document.world();
            let world = world.borrow();
            let doc = world.doc();
            doc.policy.csp.check_request(
                &doc.origin,
                &doc.document_url,
                url,
                crate::csp::Destination::Frame,
                None,
            )
        };
        if violations.is_empty() {
            return false;
        }
        let container = self.runtime.shared.lock().tree.container(child);
        if let Some(document) = self.frames.get_mut(&embedder) {
            let target = container.or_else(|| document.document_node());
            if let Some(target) = target {
                document.fire_csp_violations(target, &violations);
            }
        }
        crate::csp::blocks(&violations)
    }

    fn flush_embedder_csp(&mut self) {
        let frames: Vec<FrameId> = self.frames.keys().copied().collect();
        let mut reports = Vec::new();
        for frame in frames {
            if let Some(document) = self.frames.get_mut(&frame) {
                reports.extend(document.take_embedder_csp_reports());
            }
        }
        for (embedder, violations) in reports {
            let Some(document) = self.frames.get_mut(&embedder) else {
                continue;
            };
            let Some(target) = document.document_node() else {
                continue;
            };
            document.fire_csp_violations(target, &violations);
        }
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#process-the-iframe-attributes
    fn load_frame_url(
        &mut self,
        child: FrameId,
        url: &Url,
        initiator: FrameId,
        navigation: &FrameNavigation,
    ) -> bool {
        // https://w3c.github.io/webappsec-csp/#effective-directive-for-a-request
        let embedder = self.runtime.shared.lock().tree.parent(child);
        let check_frame_src = self.frame_src_applies(child, url);
        if check_frame_src
            && let Some(embedder) = embedder
            && self.frame_src_blocked(embedder, child, url)
        {
            return false;
        }
        let frame_gate = (check_frame_src && matches!(url.scheme(), "http" | "https"))
            .then(|| {
                embedder.and_then(|embedder| {
                    self.frames
                        .get(&embedder)
                        .map(|document| document.redirect_gate(crate::csp::Destination::Frame))
                })
            })
            .flatten();
        match url.scheme() {
            "about" => {
                self.install_sandbox(child, navigation);
                self.keep_initial_blank(child, initiator);
            }
            "data" => {
                self.install_sandbox(child, navigation);
                self.load_data_frame(child, initiator, url, navigation);
            }
            "javascript" => self.load_javascript_frame_url(child, initiator, url),
            "blob" => {
                self.install_sandbox(child, navigation);
                self.load_blob_frame(child, initiator, url, navigation);
            }
            "http" | "https" => {
                // https://github.com/privacycg/CHIPS#computing-the-cookie-partition-key
                let top_level_navigation = {
                    let shared = self.runtime.shared.lock();
                    shared.tree.top_level(child) == child
                };
                if top_level_navigation
                    && self.delegate_cross_site_navigation(child, initiator, url, navigation)
                {
                    return false;
                }
                // https://html.spec.whatwg.org/multipage/browsers.html#concept-origin
                let origin = self
                    .frames
                    .get(&initiator)
                    .map_or_else(|| url.origin(), Document::dial_initiator);
                // https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer
                let (referrer, referrer_policy) = self.navigation_referrer(initiator, navigation);
                // https://w3c.github.io/webappsec-csp/#frame-ancestors-navigation-response
                let (embedder, gate, ancestors) =
                    if let (Some(embedder), Some(gate)) = (embedder, frame_gate) {
                        (
                            Some(embedder),
                            Some(gate),
                            self.ancestor_urls(Some(embedder)),
                        )
                    } else {
                        (None, None, Vec::new())
                    };
                // https://html.spec.whatwg.org/multipage/webappapis.html#secure-contexts
                let creator_secure = self
                    .frames
                    .get(&initiator)
                    .map(|document| document.world().borrow().doc().policy.secure_context);
                // https://html.spec.whatwg.org/multipage/webappapis.html#concept-settings-object-cross-origin-isolated-capability
                let creator_isolated = self
                    .frames
                    .get(&initiator)
                    .map(|document| document.world().borrow().doc().policy.cross_origin_isolated);
                let partition_key = if top_level_navigation {
                    net::site_for_origin(&url.origin())
                } else {
                    self.frames
                        .get(&initiator)
                        .and_then(|document| document.world().borrow().partition_key())
                };
                if let Some(document) = self.frames.get_mut(&child) {
                    document.set_creator_secure_context(creator_secure);
                    document.set_creator_cross_origin_isolated(creator_isolated);
                    let mut request = crate::protocol::DialRequest::new(
                        crate::protocol::RequestPolicy::FrameLoad,
                        url,
                        &origin,
                    );
                    request.frame = Some(child);
                    request.partition_key = partition_key;
                    request.referrer = referrer;
                    request.method.clone_from(&navigation.method);
                    request.body.clone_from(&navigation.body);
                    request.content_type.clone_from(&navigation.content_type);
                    request.csp = gate.map(Box::new);
                    request.referrer_policy = referrer_policy;
                    document.navigate(embedder, request, ancestors, navigation.sandbox);
                }
            }
            _ => {
                if let Some(document) = self.frames.get_mut(&child) {
                    document.load_about_blank(None, &about_blank(), None);
                }
                self.inherit_policy(child, initiator);
            }
        }
        true
    }

    fn delegate_cross_site_navigation(
        &self,
        child: FrameId,
        initiator: FrameId,
        url: &Url,
        navigation: &FrameNavigation,
    ) -> bool {
        if navigation.method != net::Method::GET || !navigation.body.is_empty() {
            return false;
        }
        if self
            .frames
            .get(&child)
            .and_then(|document| net::site(document.url()))
            == net::site(url)
        {
            return false;
        }
        let (_, referrer_policy) = self.navigation_referrer(initiator, navigation);
        let Some(document) = self.frames.get(&initiator) else {
            return false;
        };
        let world = document.world();
        let world = world.borrow();
        let doc = world.doc();
        let source = crate::protocol::NavigationSource {
            origin: crate::protocol::SerializedOrigin::from(&doc.origin),
            referrer: doc.referrer_url.clone(),
            referrer_policy,
            frame: initiator,
            secure_context: doc.policy.secure_context,
        };
        self.runtime.services.navigate_top_level(url, &source)
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-javascript:-url
    fn load_javascript_frame_url(&mut self, child: FrameId, initiator: FrameId, url: &Url) {
        let same_origin = match (self.frames.get(&initiator), self.frames.get(&child)) {
            (Some(source), Some(target)) => {
                source.world().borrow().doc().origin == target.world().borrow().doc().origin
            }
            _ => false,
        };
        if !same_origin {
            return;
        }
        let script = percent_decode(url.as_str());
        let script = script
            .strip_prefix("javascript:")
            .unwrap_or(&script)
            .to_owned();
        let source = url.as_str().to_owned();
        let initial = self
            .frames
            .get(&child)
            .is_some_and(Document::is_initial_blank);
        // https://w3c.github.io/webappsec-csp/#should-block-navigation-request
        // https://w3c.github.io/webappsec-csp/#report-violation
        let container = self.runtime.shared.lock().tree.container(child);
        let violations = self
            .frames
            .get(&initiator)
            .map_or_default(|document| document.javascript_url_violations(&source));
        let blocked = crate::csp::blocks(&violations);
        if !violations.is_empty()
            && let Some(document) = self.frames.get_mut(&initiator)
            && let Some(target) = container.or_else(|| document.document_node())
        {
            let mut violations = violations;
            for violation in &mut violations {
                violation.element = container.map(crate::dom::tree::NodeId::to_raw);
            }
            document.fire_csp_violations(target, &violations);
        }
        if let Some(document) = self.frames.get_mut(&child) {
            if initial {
                document.eval_frame_script(&script, blocked);
            } else {
                document.load_javascript_frame(&script, blocked);
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#attr-iframe-srcdoc
    fn load_frame_srcdoc(&mut self, child: FrameId, parent: FrameId, markup: &str) {
        let inherited = self.frames.get(&parent).map(|document| {
            let world = document.world();
            let world = world.borrow();
            let doc = world.doc();
            (
                document.base_url(),
                world.cookie_url(),
                doc.referrer_url.clone(),
                crate::document::InheritedOrigin {
                    origin: doc.origin.clone(),
                    domain: Rc::clone(&doc.domain),
                },
                doc.policy.clone(),
            )
        });
        let Some(document) = self.frames.get_mut(&child) else {
            return;
        };
        if let Some((base, cookie_url, referrer_url, inherited, policy)) = inherited {
            document.load_frame_srcdoc(
                &base,
                &cookie_url,
                &referrer_url,
                inherited,
                &policy,
                markup,
            );
        } else {
            let blank = about_blank();
            document.load_frame_srcdoc(
                &blank,
                &blank,
                &blank,
                crate::document::InheritedOrigin {
                    origin: url::Origin::new_opaque(),
                    domain: Rc::new(std::cell::RefCell::new(None)),
                },
                &PolicyContainer::default(),
                markup,
            );
        }
    }

    // https://fetch.spec.whatwg.org/#data-url-processor
    fn load_data_frame(
        &mut self,
        child: FrameId,
        parent: FrameId,
        url: &Url,
        navigation: &FrameNavigation,
    ) {
        let policy = self.inherited_policy(parent);
        let referrer = self.local_frame_referrer(parent, navigation, url);
        let Some((content_type, body)) = decode_data_url(url.as_str()) else {
            if let Some(document) = self.frames.get_mut(&child) {
                document.load_about_blank(None, &about_blank(), None);
                document.set_document_referrer(referrer);
            }
            self.inherit_policy(child, parent);
            return;
        };
        if let Some(document) = self.frames.get_mut(&child) {
            // https://html.spec.whatwg.org/multipage/browsers.html#determining-navigation-params-policy-container
            let head = ResponseHead::local(url.clone(), Some(content_type), Some(policy));
            document.set_document_referrer(referrer);
            document.install_frame_response(&head, &body, None);
        }
    }

    // https://w3c.github.io/FileAPI/#blob-url-entry
    fn load_blob_frame(
        &mut self,
        child: FrameId,
        parent: FrameId,
        url: &Url,
        navigation: &FrameNavigation,
    ) {
        let mut key = url.clone();
        key.set_fragment(None);
        let loaded = self.frames.get(&parent).and_then(|document| {
            let key = key.as_str();
            Some((
                document.object_url_contents(key)?,
                document.object_url_type(key),
                document.object_url_origin(key)?,
            ))
        });
        let Some((contents, content_type, origin)) = loaded else {
            return;
        };
        let policy = self.inherited_policy(parent);
        let referrer = self.local_frame_referrer(parent, navigation, url);
        if let Some(document) = self.frames.get_mut(&child) {
            // https://html.spec.whatwg.org/multipage/browsers.html#determining-navigation-params-policy-container
            let head = ResponseHead::local(
                url.clone(),
                content_type.as_deref().map(String::from),
                Some(policy),
            );
            document.set_document_referrer(referrer);
            document.install_frame_response(&head, contents.as_bytes(), Some(origin));
        }
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#delay-the-load-event
    fn mark_frame_load_pending(&mut self, container: crate::dom::tree::NodeId, parent: FrameId) {
        if let Some(document) = self.frames.get_mut(&parent) {
            document.mark_frame_load_pending(container);
            let _ = document
                .world()
                .borrow()
                .doc_mut()
                .insertion_load_fired
                .remove(&container);
        }
    }

    fn apply_navigations(&mut self, navigations: Vec<(FrameId, FrameNavigation)>) {
        for (queued_on, mut navigation) in navigations {
            // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-location-href
            let initiator = navigation.source.unwrap_or(queued_on);
            let chosen = {
                let shared = self.runtime.shared.lock();
                let tree = &shared.tree;
                match &navigation.target {
                    NavigationTarget::Container(container) => tree
                        .frame_for_container(*container)
                        .map(|frame| (frame, Some(*container))),
                    NavigationTarget::Frame(frame) => tree
                        .contains(*frame)
                        .then(|| (*frame, tree.container(*frame))),
                    NavigationTarget::Target(target) => tree
                        .choose_navigable(target, queued_on)
                        .map(|frame| (frame, tree.container(frame))),
                }
            };
            let Some((chosen, container)) = chosen else {
                continue;
            };
            if !self.sandbox_allows_navigation(initiator, chosen) {
                continue;
            }
            // https://html.spec.whatwg.org/multipage/browsers.html#determining-the-creation-sandboxing-flags
            if let Some(container) = container
                && let Some(embedder) = self.runtime.shared.lock().tree.parent(chosen)
                && let Some(embedder) = self.frames.get(&embedder)
            {
                navigation.sandbox =
                    crate::document::sandboxing_flags(&embedder.world(), container);
            }
            // https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate
            let replace = self
                .frames
                .get(&chosen)
                .is_some_and(Document::is_initial_blank);
            if self.navigate_frame(chosen, initiator, &navigation) == NavOutcome::Loaded {
                self.record_navigation(chosen, initiator, &navigation, replace);
            }
            if let Some(container) = container {
                self.publish_frame_document(container, chosen);
            }
        }
    }

    fn publish_streams(&mut self, streams: Vec<(FrameId, bool)>) {
        for (frame, closed) in streams {
            let container = self.runtime.shared.lock().tree.container(frame);
            if let Some(container) = container {
                self.publish_frame_document(container, frame);
                if closed {
                    let parent = self.runtime.shared.lock().tree.parent(frame);
                    if let Some(parent) = parent {
                        self.mark_frame_load_pending(container, parent);
                    }
                }
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#window-post-message-steps
    fn apply_deliveries(&mut self, deliveries: Vec<Delivery>) {
        for delivery in deliveries {
            match delivery {
                Delivery::WindowMessage {
                    target,
                    document,
                    source,
                    origin,
                    target_origin,
                    message,
                } => {
                    // https://html.spec.whatwg.org/multipage/webappapis.html#concept-task-runnable
                    match self.frames.get_mut(&target) {
                        Some(document_now) if document_now.matches_document(document) => {
                            Self::route_endpoints(&self.runtime.shared, &message.ports, target);
                            document_now.push_window_message(WindowMessage {
                                source,
                                origin,
                                target_origin,
                                message,
                            });
                        }
                        _ => self.runtime.shared.lock().forget_endpoints(&message.ports),
                    }
                }
                Delivery::PortMessage { endpoint, message } => {
                    let owner = self.runtime.shared.lock().ports.owner(endpoint);
                    match owner {
                        Some(frame) if self.frames.contains_key(&frame) => {
                            Self::route_endpoints(&self.runtime.shared, &message.ports, frame);
                            if let Some(document) = self.frames.get_mut(&frame) {
                                document.push_port_message(endpoint, message);
                            }
                        }
                        // https://html.spec.whatwg.org/multipage/web-messaging.html#message-port-post-message-steps
                        Some(frame) if frame.as_worker().is_some() => {
                            Self::route_endpoints(&self.runtime.shared, &message.ports, frame);
                            self.queue_worker_port_message(frame, endpoint, message);
                        }
                        Some(_) => {
                            self.runtime.shared.lock().forget_endpoints(&message.ports);
                        }
                        None => {
                            // https://html.spec.whatwg.org/multipage/web-messaging.html#transfer-receiving-steps
                            self.runtime
                                .shared
                                .lock()
                                .requeue_port_message(endpoint, message);
                        }
                    }
                }
                Delivery::PortClosed { endpoint } => {
                    let owner = self.runtime.shared.lock().ports.owner(endpoint);
                    match owner {
                        Some(frame) if self.frames.contains_key(&frame) => {
                            if let Some(document) = self.frames.get_mut(&frame) {
                                document.push_port_closed(endpoint);
                            }
                        }
                        Some(frame) if frame.as_worker().is_some() => {
                            self.queue_worker_port_closed(frame, endpoint);
                        }
                        Some(_) => {}
                        None => self.runtime.shared.lock().requeue_port_close(endpoint),
                    }
                }
            }
        }
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#transfer-receiving-steps
    fn route_endpoints(shared: &SharedHandle, endpoints: &[u64], target: FrameId) {
        let mut shared = shared.lock();
        for endpoint in endpoints {
            shared.ports.route(*endpoint, target);
        }
    }

    // https://html.spec.whatwg.org/multipage/iframe-embed-object.html#dom-iframe-contentdocument
    fn publish_frame_document(&mut self, container: crate::dom::tree::NodeId, frame: FrameId) {
        let document = self.frames.get(&frame).and_then(Document::document_root);
        if let Some(document) = document {
            self.runtime
                .registry
                .borrow_mut()
                .set_frame_document(container, document);
        }
    }

    fn fire_ready_frame_loads(&mut self) -> bool {
        // https://html.spec.whatwg.org/multipage/window-object.html#the-window-object
        const EAGER_FRAME_REALM_CAP: usize = 8;
        let mut frame_ids: Vec<FrameId> = self.frames.keys().copied().collect();
        frame_ids.sort();
        let total_pending: usize = frame_ids
            .iter()
            .filter_map(|parent| self.frames.get(parent))
            .map(|document| document.pending_frame_loads().len())
            .sum();
        let eager_realm = total_pending <= EAGER_FRAME_REALM_CAP;
        let mut fired = false;
        for parent in frame_ids {
            let Some(document) = self.frames.get(&parent) else {
                continue;
            };
            let pending = document.pending_frame_loads();
            for container in pending {
                let Some(child) = self
                    .runtime
                    .shared
                    .lock()
                    .tree
                    .frame_for_container(container)
                else {
                    if let Some(document) = self.frames.get_mut(&parent) {
                        document.cancel_frame_load(container);
                    }
                    continue;
                };
                let waiting = self
                    .frames
                    .get(&child)
                    .is_none_or(Document::waiting_for_load);
                if waiting {
                    // https://html.spec.whatwg.org/multipage/window-object.html#windowproxy-set
                    let awaiting_replay = self
                        .frames
                        .get(&child)
                        .is_some_and(Document::awaits_proxy_replay);
                    if awaiting_replay && let Some(document) = self.frames.get_mut(&child) {
                        document.ensure_js_ok();
                    }
                    continue;
                }
                let navigated = self
                    .frames
                    .get(&child)
                    .is_some_and(|document| !document.is_initial_blank());
                if (eager_realm || navigated)
                    && let Some(document) = self.frames.get_mut(&child)
                {
                    document.ensure_js_ok();
                }
                self.publish_frame_document(container, child);
                if let Some(document) = self.frames.get_mut(&parent) {
                    fired |= document.finish_frame_load(container);
                }
            }
        }
        fired
    }

    fn forget_window_registration(&self) {
        let own_window = self
            .frames
            .get(&FrameId::MAIN)
            .and_then(|document| document.world().borrow().win().own_window);
        let mut registry = self.runtime.registry.borrow_mut();
        if let Some(window_id) = own_window {
            registry.forget_window(window_id);
        }
        registry.forget_engine_frames(self.runtime.engine_id);
    }

    pub fn shutdown(&mut self) {
        self.runtime.worker_dir.terminate_all();
        self.shared_workers.clear();
        self.forget_window_registration();
        for document in self.frames.values_mut() {
            document.shutdown();
        }
    }

    pub fn release(&mut self) {
        self.runtime.worker_dir.terminate_all();
        self.shared_workers.clear();
        self.forget_window_registration();
        for document in self.frames.values_mut() {
            document.release();
        }
    }
}

// https://fetch.spec.whatwg.org/#data-url-processor
#[must_use]
pub fn decode_data_url(raw: &str) -> Option<(String, Vec<u8>)> {
    let url = data_url::DataUrl::process(raw).ok()?;
    let (body, _fragment) = url.decode_to_vec().ok()?;
    Some((url.mime_type().to_string(), body))
}

const DATA_URL_PREFIX_ALLOWANCE: usize = 1024;

// https://fetch.spec.whatwg.org/#data-url-processor
#[must_use]
pub fn decode_data_url_bounded(raw: &str) -> Option<(String, Vec<u8>)> {
    let raw_ceiling = crate::protocol::MAX_RESPONSE_BODY_BYTES
        .saturating_mul(3)
        .saturating_add(DATA_URL_PREFIX_ALLOWANCE);
    if raw.len() > raw_ceiling {
        return None;
    }
    let (content_type, body) = decode_data_url(raw)?;
    if body.len() > crate::protocol::MAX_RESPONSE_BODY_BYTES {
        return None;
    }
    Some((content_type, body))
}

fn percent_decode(source: &str) -> String {
    percent_encoding::percent_decode_str(source)
        .decode_utf8_lossy()
        .into_owned()
}

// https://html.spec.whatwg.org/multipage/canvas.html#the-canvas-element
fn sync_canvas_images(world: &crate::js::World, parsed: &mut crate::Parsed) {
    let snapshots = world
        .runtime
        .registry
        .borrow()
        .document_canvas_snapshots(parsed.id);
    for (blitz_id, width, height, pixels) in snapshots {
        if let Some(element) = parsed
            .document
            .base
            .get_node_mut(blitz_id)
            .and_then(blitz_dom::Node::element_data_mut)
        {
            element.special_data = blitz_dom::node::SpecialElementData::Image(Box::new(
                blitz_dom::node::ImageData::Raster(blitz_dom::node::RasterImageData::new(
                    width,
                    height,
                    Arc::new(pixels),
                )),
            ));
        }
    }
}

fn crop(
    image: crate::RgbaImage,
    request: &crate::ScreenshotRequest,
    scale: f64,
) -> Result<crate::RgbaImage, TabError> {
    match request.clip {
        Some(clip) => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a screenshot clip is capped to the image bounds, well below f32"
            )]
            let scaled = |value: f32| (f64::from(value) * scale) as f32;
            image
                .crop(
                    scaled(clip.x),
                    scaled(clip.y),
                    scaled(clip.width),
                    scaled(clip.height),
                )
                .map_err(|error| TabError::Render {
                    message: error.to_string(),
                })
        }
        None => Ok(image),
    }
}

fn capture_sides(width: u32, height: u32) -> Result<(u32, u32), TabError> {
    if width == 0 || height == 0 {
        return Err(TabError::Render {
            message: crate::render::RenderError::InvalidViewport.to_string(),
        });
    }
    Ok((
        width.min(crate::render::MAX_VIEWPORT_SIDE),
        height.min(crate::render::MAX_VIEWPORT_SIDE),
    ))
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.runtime.worker_dir.terminate_all();
        self.shared_workers.clear();
        self.forget_window_registration();
        self.frames.clear();
        self.js_runtime.collect();
    }
}

#[cfg(test)]
mod navigator_tests {
    use super::{Engine, FrameId, Mount, ResponseHead};
    use crate::test_services::NullServices;
    use std::sync::Arc;
    use url::Url;

    // https://wicg.github.io/ua-client-hints/#http-ua-hints
    #[test]
    fn navigator_reports_the_identity_the_engine_was_built_with() {
        let identity = net::ValidIdentity::try_from(net::Identity {
            user_agent: net::UserAgent::parse("probe/1").expect("user agent"),
            brands: vec![net::Brand {
                brand: "Probe".to_owned(),
                version: "7".to_owned(),
            }],
            full_version_list: vec![net::Brand {
                brand: "Chromium".to_owned(),
                version: "7.0.0.0".to_owned(),
            }],
            platform: "ProbeOS".to_owned(),
            mobile: true,
            form_factors: vec!["Mobile".to_owned()],
            navigator_platform: "ProbeOS 1.0".to_owned(),
            languages: vec!["fr-FR".to_owned(), "fr".to_owned()],
            ..net::Identity::default()
        })
        .expect("identity");
        let mut engine = Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            identity,
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        Url::parse("https://example.test/").expect("URL"),
                        Some("text/html".to_owned()),
                        None,
                    ),
                    tab: crate::protocol::TabState::default(),
                    body: b"<!doctype html><title>identity</title>".to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let mut evaluate = |source: &str| engine.eval_in(FrameId::MAIN, source).expect("evaluate");
        assert_eq!(evaluate("navigator.userAgent"), "probe/1");
        assert_eq!(
            evaluate("JSON.stringify(navigator.userAgentData.brands)"),
            r#"[{"brand":"Probe","version":"7"}]"#
        );
        assert_eq!(evaluate("navigator.userAgentData.mobile"), "true");
        assert_eq!(evaluate("navigator.userAgentData.platform"), "ProbeOS");
        assert_eq!(evaluate("navigator.platform"), "ProbeOS 1.0");
        assert_eq!(evaluate("navigator.language"), "fr-FR");
        assert_eq!(evaluate("navigator.languages.join(',')"), "fr-FR,fr");
        assert_eq!(evaluate("Object.isFrozen(navigator.languages)"), "true");
        assert_eq!(evaluate("navigator.vendor"), "");
        assert_eq!(evaluate("navigator.productSub"), "20100101");
        assert_eq!(evaluate("navigator.oscpu"), "ProbeOS 1.0");
        assert_eq!(evaluate("navigator.taintEnabled()"), "false");
    }
}

#[cfg(test)]
mod time_zone_tests {
    use super::{Engine, FrameId, Mount, ResponseHead};
    use crate::TimeZone;
    use crate::test_services::NullServices;
    use std::sync::Arc;
    use url::Url;

    fn zone(identifier: &str) -> TimeZone {
        TimeZone::parse(identifier).expect("time zone")
    }

    fn engine(identifier: &str) -> Engine {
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
                        Url::parse("https://example.test/").expect("URL"),
                        Some("text/html".to_owned()),
                        None,
                    ),
                    tab: crate::protocol::TabState {
                        time_zone: Some(zone(identifier)),
                        ..crate::protocol::TabState::default()
                    },
                    body: b"<!doctype html><title>zone</title>".to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        engine
    }

    fn evaluate(engine: &mut Engine, source: &str) -> String {
        engine.eval_in(FrameId::MAIN, source).expect("evaluate")
    }

    #[test]
    fn date_local_time_and_intl_follow_the_configured_zone() {
        let mut engine = engine("Asia/Jakarta");
        assert_eq!(
            evaluate(&mut engine, "new Date(0).getTimezoneOffset()"),
            "-420"
        );
        assert_eq!(
            evaluate(&mut engine, "new Date(0).toString()"),
            "Thu Jan 01 1970 07:00:00 GMT+0700"
        );
        assert_eq!(
            evaluate(&mut engine, "new Date(2026, 11, 5).toISOString()"),
            "2026-12-04T17:00:00.000Z"
        );
        assert_eq!(
            evaluate(
                &mut engine,
                "Intl.DateTimeFormat().resolvedOptions().timeZone"
            ),
            "Asia/Jakarta"
        );
        assert_eq!(
            evaluate(
                &mut engine,
                "Intl.DateTimeFormat('en-US', {year: 'numeric', month: '2-digit', day: '2-digit'}) \
                 .format(new Date(Date.UTC(2026, 11, 4, 17, 14)))"
            ),
            "12/5/2026"
        );
    }

    #[test]
    fn date_time_format_keeps_the_zone_resolved_at_construction() {
        let mut engine = engine("Asia/Jakarta");
        evaluate(
            &mut engine,
            "globalThis.f = Intl.DateTimeFormat('en-US', \
             {year: 'numeric', month: '2-digit', day: '2-digit'}); ''",
        );
        engine.set_time_zone(Some(zone("America/New_York")));
        assert_eq!(
            evaluate(
                &mut engine,
                "f.format(new Date(Date.UTC(2026, 11, 4, 17, 14)))"
            ),
            "12/5/2026",
            "format read the live default zone instead of [[TimeZone]]"
        );
        assert_eq!(
            evaluate(&mut engine, "f.resolvedOptions().timeZone"),
            "Asia/Jakarta"
        );
        assert_eq!(
            evaluate(&mut engine, "new Date(0).getTimezoneOffset()"),
            "300"
        );
    }

    #[test]
    fn offset_time_zone_identifiers_format_with_their_offset() {
        let mut engine = engine("Asia/Jakarta");
        assert_eq!(
            evaluate(
                &mut engine,
                "const f = Intl.DateTimeFormat('en-US', {timeZone: '-0300', \
                 year: 'numeric', month: '2-digit', day: '2-digit'}); \
                 f.resolvedOptions().timeZone + ' ' + \
                 f.format(new Date(Date.UTC(2024, 0, 1, 2, 30)))"
            ),
            "-03:00 12/31/2023"
        );
    }

    #[test]
    fn offsets_follow_daylight_saving_rules_per_instant() {
        let mut engine = engine("America/New_York");
        assert_eq!(
            evaluate(
                &mut engine,
                "new Date(Date.UTC(2024, 0, 15)).getTimezoneOffset()"
            ),
            "300"
        );
        assert_eq!(
            evaluate(
                &mut engine,
                "new Date(Date.UTC(2024, 6, 15)).getTimezoneOffset()"
            ),
            "240"
        );
        assert_eq!(
            evaluate(
                &mut engine,
                "Intl.DateTimeFormat('en-US', {timeZone: 'America/New_York', \
                 year: 'numeric', month: '2-digit', day: '2-digit'}) \
                 .format(new Date(Date.UTC(2024, 0, 1, 3, 30)))"
            ),
            "12/31/2023"
        );
        assert_eq!(
            evaluate(
                &mut engine,
                "Intl.DateTimeFormat('en-US', {timeZone: 'Asia/Jakarta', \
                 year: 'numeric', month: '2-digit', day: '2-digit'}) \
                 .format(new Date(Date.UTC(2024, 0, 1, 3, 30)))"
            ),
            "1/1/2024"
        );
    }
}

#[cfg(test)]
mod data_url_tests {
    use super::decode_data_url_bounded;
    use crate::protocol::MAX_RESPONSE_BODY_BYTES;

    #[test]
    fn accepts_a_small_data_url() {
        let (content_type, body) = decode_data_url_bounded("data:text/plain,hi").expect("decode");
        assert_eq!(content_type, "text/plain");
        assert_eq!(body, b"hi");
    }

    #[test]
    fn rejects_a_malformed_data_url() {
        assert!(decode_data_url_bounded("data:text/plain;base64,!!!!").is_none());
    }

    #[test]
    fn rejects_a_raw_url_past_the_ceiling() {
        let raw_ceiling = MAX_RESPONSE_BODY_BYTES
            .saturating_mul(3)
            .saturating_add(super::DATA_URL_PREFIX_ALLOWANCE);
        let raw = format!("data:text/plain,{}", "x".repeat(raw_ceiling));
        assert!(raw.len() > raw_ceiling);
        assert!(decode_data_url_bounded(&raw).is_none());
    }

    #[test]
    fn rejects_a_decoded_body_past_the_cap() {
        let raw = format!(
            "data:text/plain,{}",
            "x".repeat(MAX_RESPONSE_BODY_BYTES.saturating_add(1))
        );
        assert!(decode_data_url_bounded(&raw).is_none());
    }

    fn percent_encoded(bytes: usize) -> String {
        let mut raw = String::with_capacity("data:text/plain,".len() + bytes.saturating_mul(3));
        raw.push_str("data:text/plain,");
        raw.push_str(&"%00".repeat(bytes));
        raw
    }

    #[test]
    fn accepts_a_percent_encoded_body_just_under_the_cap() {
        let raw = percent_encoded(MAX_RESPONSE_BODY_BYTES - 1);
        let (_content_type, body) = decode_data_url_bounded(&raw).expect("under the cap");
        assert_eq!(body.len(), MAX_RESPONSE_BODY_BYTES - 1);
    }

    #[test]
    fn rejects_a_percent_encoded_body_just_over_the_cap() {
        let raw = percent_encoded(MAX_RESPONSE_BODY_BYTES + 1);
        assert!(decode_data_url_bounded(&raw).is_none());
    }
}

#[cfg(test)]
mod messaging_tests {
    use super::{Engine, FrameId, Mount, ResponseHead};
    use crate::test_services::{ManualClock, NullServices};
    use std::sync::Arc;
    use url::Url;

    fn engine() -> Engine {
        Engine::new(
            Arc::new(NullServices::default()),
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        )
    }

    fn clocked_engine() -> (Engine, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let services: Arc<dyn crate::BrowserServices> = Arc::new(NullServices::with_clock(
            net::Clock::new(Arc::clone(&clock)),
        ));
        let engine = Engine::new(
            services,
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        (engine, clock)
    }

    fn mount(url: &str, body: &str) -> Mount {
        Mount {
            head: ResponseHead::local(
                Url::parse(url).expect("mount URL"),
                Some("text/html".to_owned()),
                None,
            ),
            tab: crate::protocol::TabState::default(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn mount_http(url: &str, body: &str, headers: &[(&str, &str)]) -> Mount {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        Mount {
            head: ResponseHead::http(
                200,
                Url::parse(url).expect("mount URL"),
                Some("text/html".to_owned()),
                &headers,
            ),
            tab: crate::protocol::TabState::default(),
            body: body.as_bytes().to_vec(),
        }
    }

    // https://drafts.csswg.org/web-animations-1/#timeline-current-time
    #[test]
    fn a_transition_sampled_in_the_task_that_started_it_has_not_advanced() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/",
                    "<!doctype html><div id=box style=\"width:0px\"></div>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let sampled = engine
            .eval_in(
                FrameId::MAIN,
                "const box = document.getElementById('box');\
                 getComputedStyle(box).width;\
                 box.style.transition = 'width 1s linear -0.5s';\
                 box.style.width = '100px';\
                 getComputedStyle(box).width;\
                 const start = performance.now();\
                 while (performance.now() - start < 30) {}\
                 box.style.color = 'red';\
                 getComputedStyle(box).width",
            )
            .expect("sample");
        assert_eq!(sampled, "50px");
    }

    // https://w3c.github.io/IndexedDB/#dom-windoworworkerglobalscope-indexeddb
    // https://w3c.github.io/IndexedDB/#compare-two-keys
    #[test]
    fn indexed_db_opens_upgrades_and_reads_a_record() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/indexeddb", "<!doctype html><p>idb"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  window.__idb = null;
                  const open = (name, version, upgrade) => new Promise((resolve, reject) => {
                    const request = indexedDB.open(name, version);
                    request.onupgradeneeded = event => {
                      if (upgrade) upgrade(event.target.result);
                    };
                    request.onsuccess = () => resolve(request.result);
                    request.onerror = () => reject(request.error);
                  });
                  (async function () {
                    try {
                      const db = await open('records', 1, database => {
                        const store = database.createObjectStore('books', { keyPath: 'isbn' });
                        store.put({ isbn: 1, title: 'one' });
                        store.put({ isbn: 2, title: 'two' });
                      });
                      const value = await new Promise((resolve, reject) => {
                        const transaction = db.transaction('books');
                        const request = transaction.objectStore('books').get(1);
                        request.onsuccess = () => resolve(request.result);
                        request.onerror = () => reject(request.error);
                      });
                      db.close();
                      const again = await open('records', 1);
                      const count = await new Promise((resolve, reject) => {
                        const transaction = again.transaction('books');
                        const request = transaction.objectStore('books').count();
                        request.onsuccess = () => resolve(request.result);
                        request.onerror = () => reject(request.error);
                      });
                      const names = Array.from(again.objectStoreNames);
                      again.close();
                      window.__idb = JSON.stringify({
                        title: value.title,
                        count,
                        names,
                        cmp: indexedDB.cmp(1, 'a'),
                        same: indexedDB === self.indexedDB,
                      });
                    } catch (error) {
                      window.__idb = JSON.stringify({ error: error.name + ': ' + error.message });
                    }
                  })();
                })()
                ",
            )
            .expect("start");
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            let _ready = engine.drain_ready();
            let done = engine
                .eval_in(FrameId::MAIN, "window.__idb !== null")
                .expect("probe");
            if done == "true" {
                break;
            }
        }
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__idb)")
                .expect("result"),
            r#"{"title":"one","count":2,"names":["books"],"cmp":-1,"same":true}"#
        );
    }

    // https://w3c.github.io/IndexedDB/#add-or-put-operation
    // https://w3c.github.io/IndexedDB/#dom-idbfactory-databases
    #[test]
    fn indexed_db_enforces_object_store_guards() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/indexeddb-guards",
                    "<!doctype html><p>idb",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  window.__guards = null;
                  const open = (name, version, upgrade) => new Promise((resolve, reject) => {
                    const request = indexedDB.open(name, version);
                    request.onupgradeneeded = event => {
                      if (upgrade) upgrade(event.target.result);
                    };
                    request.onsuccess = () => resolve(request.result);
                    request.onerror = () => reject(request.error);
                  });
                  (async function () {
                    const errors = { __proto__: null };
                    try {
                      let snapshot;
                      const db = await open('guards', 1, database => {
                        database.createObjectStore('books', { keyPath: 'isbn' });
                        snapshot = indexedDB.databases();
                      });
                      const empty = (await snapshot).length;
                      try {
                        db.transaction('books').objectStore('books').put({ isbn: 1 });
                      } catch (error) {
                        errors.readonly = error.name;
                      }
                      try {
                        db.transaction('books', 'readwrite').objectStore('books')
                          .put({ isbn: 1 }, 1);
                      } catch (error) {
                        errors.inline = error.name;
                      }
                      db.close();
                      const db2 = await open('guards', 2, database => {
                        database.createObjectStore('auto', { autoIncrement: true })
                          .put({ value: 'first' });
                        const gone = database.createObjectStore('gone');
                        database.deleteObjectStore('gone');
                        try {
                          gone.put({ value: 'x' });
                        } catch (error) {
                          errors.deleted = error.name;
                        }
                      });
                      const key = await new Promise((resolve, reject) => {
                        const request = db2.transaction('auto', 'readwrite')
                          .objectStore('auto').put({ value: 'second' });
                        request.onsuccess = () => resolve(request.result);
                        request.onerror = () => reject(request.error);
                      });
                      try {
                        indexedDB.cmp();
                      } catch (error) {
                        errors.cmp = error.name;
                      }
                      const names = Array.from(db2.objectStoreNames);
                      db2.close();
                      window.__guards = JSON.stringify({ empty, key, names, errors });
                    } catch (error) {
                      window.__guards = JSON.stringify({
                        error: error.name + ': ' + error.message,
                      });
                    }
                  })();
                })()
                ",
            )
            .expect("start");
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            let _ready = engine.drain_ready();
            let done = engine
                .eval_in(FrameId::MAIN, "window.__guards !== null")
                .expect("probe");
            if done == "true" {
                break;
            }
        }
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__guards)")
                .expect("result"),
            r#"{"empty":0,"key":2,"names":["auto","books"],"errors":{"readonly":"ReadOnlyError","inline":"DataError","deleted":"InvalidStateError","cmp":"TypeError"}}"#
        );
    }

    // https://tc39.es/ecma262/#sec-object-environment-records-hasbinding
    #[test]
    fn an_undeclared_global_name_throws_a_reference_error() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/reference", "<!doctype html><p>probe"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const read = () => {
                    try { return String(noExistingVariable); }
                    catch (error) { return error.name; }
                  };
                  return JSON.stringify({
                    typeofName: typeof noExistingVariable,
                    contains: 'noExistingVariable' in globalThis,
                    read: read(),
                    evalRead: (() => {
                      try { return String(eval('noExistingVariable')); }
                      catch (error) { return error.name; }
                    })(),
                    functionRead: (() => {
                      try { return String(Function('return noExistingVariable')()); }
                      catch (error) { return error.name; }
                    })(),
                    strictRead: (() => {
                      try { return String((function () {
                        'use strict';
                        return noExistingVariable;
                      })()); }
                      catch (error) { return error.name; }
                    })(),
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            probe,
            r#"{"typeofName":"undefined","contains":false,"read":"ReferenceError","evalRead":"ReferenceError","functionRead":"ReferenceError","strictRead":"ReferenceError"}"#
        );
    }

    // https://w3c.github.io/IndexedDB/#dom-idbfactory-open
    #[test]
    fn indexed_db_rejects_an_opaque_origin() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("data:text/html,<p>opaque", "<!doctype html><p>opaque"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const factory = indexedDB;
                  let openError;
                  let deleteError;
                  try { factory.open('db'); } catch (error) { openError = error.name; }
                  try { factory.deleteDatabase('db'); } catch (error) { deleteError = error.name; }
                  const databases = factory.databases();
                  databases.catch(() => {});
                  return JSON.stringify({
                    factory: Object.prototype.toString.call(factory),
                    openError,
                    deleteError,
                    rejected: databases instanceof Promise,
                    cmp: factory.cmp(1, 2),
                    same: indexedDB === self.indexedDB,
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            probe,
            r#"{"factory":"[object IDBFactory]","openError":"SecurityError","deleteError":"SecurityError","rejected":true,"cmp":-1,"same":true}"#
        );
    }

    // https://streams.spec.whatwg.org/#readable-stream-transfer
    #[test]
    fn a_transferred_stream_delivers_its_chunks() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/stream", "<!doctype html><p>stream"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  let notTransferred;
                  try { structuredClone(new ReadableStream()); }
                  catch (error) { notTransferred = error.name; }
                  const source = new ReadableStream({
                    start(controller) {
                      controller.enqueue('one');
                      controller.enqueue('two');
                      controller.close();
                    },
                  });
                  let copy;
                  let cloneError = null;
                  try { copy = structuredClone(source, { transfer: [source] }); }
                  catch (error) { cloneError = error.name + ': ' + error.message; }
                  window.__chunks = [];
                  window.__done = false;
                  window.__error = null;
                  if (copy !== undefined) {
                    (async function () {
                      const reader = copy.getReader();
                      for (;;) {
                        const step = await reader.read();
                        if (step.done) break;
                        window.__chunks.push(step.value);
                      }
                      window.__done = true;
                    })().catch(error => {
                      window.__error = error.name + ': ' + error.message;
                      window.__done = true;
                    });
                  }
                  return JSON.stringify({
                    notTransferred,
                    cloneError,
                    locked: source.locked,
                    prototype: copy !== undefined
                      && Object.getPrototypeOf(copy) === ReadableStream.prototype,
                  });
                })()
                ",
            )
            .expect("transfer");
        assert_eq!(
            probe,
            r#"{"notTransferred":"DataCloneError","cloneError":null,"locked":true,"prototype":true}"#
        );
        for _ in 0..20 {
            let _ready = engine.drain_ready();
            if engine
                .eval_in(FrameId::MAIN, "String(window.__done)")
                .expect("done")
                == "true"
            {
                break;
            }
        }
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__done)")
                .expect("done"),
            "true",
            "the transferred stream must close after its two chunks"
        );
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__error)")
                .expect("error"),
            "null",
            "the transferred stream must not error"
        );
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "JSON.stringify(window.__chunks)")
                .expect("chunks"),
            r#"["one","two"]"#
        );
    }

    // https://html.spec.whatwg.org/multipage/structured-data.html#structuredserializeinternal
    #[test]
    fn cross_origin_isolation_gates_shared_array_buffer_cloning() {
        let mut isolated = engine();
        isolated
            .mount_frame(
                FrameId::MAIN,
                &mount_http(
                    "https://example.test/isolated",
                    "<!doctype html><p>isolated",
                    &[
                        ("Cross-Origin-Opener-Policy", "same-origin"),
                        ("Cross-Origin-Embedder-Policy", "require-corp"),
                    ],
                ),
            )
            .expect("mount");
        let _ready = isolated.drain_ready();
        let probe = isolated
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const copy = structuredClone(new SharedArrayBuffer(8));
                  return JSON.stringify({
                    crossOriginIsolated: self.crossOriginIsolated,
                    secure: self.isSecureContext,
                    bytes: copy.byteLength,
                    shared: copy instanceof SharedArrayBuffer,
                  });
                })()
                ",
            )
            .expect("clone");
        assert_eq!(
            probe,
            r#"{"crossOriginIsolated":true,"secure":true,"bytes":8,"shared":true}"#
        );

        let mut open = engine();
        open.mount_frame(
            FrameId::MAIN,
            &mount_http(
                "https://example.test/open",
                "<!doctype html><p>open",
                &[("Cross-Origin-Embedder-Policy", "require-corp")],
            ),
        )
        .expect("mount");
        let _ready = open.drain_ready();
        let probe = open
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  let error;
                  try { structuredClone(new SharedArrayBuffer(8)); }
                  catch (caught) { error = caught.name + ':' + caught.code; }
                  return JSON.stringify({
                    crossOriginIsolated: self.crossOriginIsolated,
                    error,
                  });
                })()
                ",
            )
            .expect("clone");
        assert_eq!(
            probe,
            r#"{"crossOriginIsolated":false,"error":"DataCloneError:25"}"#
        );

        let mut insecure = engine();
        insecure
            .mount_frame(
                FrameId::MAIN,
                &mount_http(
                    "http://example.test/insecure",
                    "<!doctype html><p>insecure",
                    &[
                        ("Cross-Origin-Opener-Policy", "same-origin"),
                        ("Cross-Origin-Embedder-Policy", "require-corp"),
                    ],
                ),
            )
            .expect("mount");
        let _ready = insecure.drain_ready();
        let probe = insecure
            .eval_in(
                FrameId::MAIN,
                "JSON.stringify({ crossOriginIsolated: self.crossOriginIsolated, secure: self.isSecureContext })",
            )
            .expect("probe");
        assert_eq!(
            probe, r#"{"crossOriginIsolated":false,"secure":false}"#,
            "a policy header cannot isolate an insecure origin"
        );
    }

    // https://html.spec.whatwg.org/multipage/structured-data.html#structuredserializeinternal
    #[test]
    fn a_posted_shared_array_buffer_keeps_sharing_memory() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount_http(
                    "https://example.test/shared",
                    "<!doctype html><p>shared",
                    &[
                        ("Cross-Origin-Opener-Policy", "same-origin"),
                        ("Cross-Origin-Embedder-Policy", "require-corp"),
                    ],
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  window.__portData = null;
                  window.__windowData = null;
                  window.__buffer = new SharedArrayBuffer(4);
                  new Uint8Array(window.__buffer)[0] = 7;
                  const channel = new MessageChannel();
                  channel.port1.onmessage = event => { window.__portData = event.data; };
                  channel.port2.postMessage(window.__buffer);
                  addEventListener('message', event => { window.__windowData = event.data; });
                  postMessage(window.__buffer, '*');
                  return 'started';
                })()
                ",
            )
            .expect("post");
        assert_eq!(probe, "started");
        for _ in 0..20 {
            let _ready = engine.drain_ready();
            let received = engine
                .eval_in(
                    FrameId::MAIN,
                    "String(window.__portData !== null && window.__windowData !== null)",
                )
                .expect("received");
            if received == "true" {
                break;
            }
        }
        let result = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const portView = new Uint8Array(window.__portData);
                  const windowView = new Uint8Array(window.__windowData);
                  portView[0] = 9;
                  const portShares = new Uint8Array(window.__buffer)[0] === 9;
                  windowView[0] = 11;
                  return JSON.stringify({
                    portShared: window.__portData instanceof SharedArrayBuffer,
                    windowShared: window.__windowData instanceof SharedArrayBuffer,
                    portShares,
                    windowShares: new Uint8Array(window.__buffer)[0] === 11,
                    length: window.__portData.byteLength,
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            result,
            r#"{"portShared":true,"windowShared":true,"portShares":true,"windowShares":true,"length":4}"#
        );
    }

    #[test]
    fn message_posted_before_navigation_never_fires_in_the_replacement_document() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/one", "<!doctype html><p>one"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        // https://html.spec.whatwg.org/multipage/webappapis.html#queue-a-global-task
        engine
            .eval_in(FrameId::MAIN, "postMessage('queued', '*')")
            .expect("post");
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/two",
                    "<!doctype html><script>window.__ready = true; window.__hits = 0; window.onmessage = function () { window.__hits++; };</script>",
                ),
            )
            .expect("replace");
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__hits)")
                .expect("hits"),
            "0",
            "the replacement document must not receive the old document's message"
        );
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__ready)")
                .expect("ready"),
            "true",
            "the new document must have run its script"
        );
    }

    #[test]
    fn remote_message_checks_the_target_origin_and_reports_the_sender_origin() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/",
                    "<!doctype html><script>window.__hits = 0; window.__origin = ''; window.onmessage = function (event) { window.__hits++; window.__origin = event.origin; };</script>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let payload = r#"tb1:{"root":0,"nodes":[["string","cross-tab"]]}"#.to_owned();
        engine.receive_remote_window_message(crate::protocol::PostedMessage {
            origin: crate::protocol::SerializedOrigin::parse("https://other.test").expect("origin"),
            target_origin: crate::protocol::TargetOrigin::parse("https://different.test", None)
                .expect("target"),
            payload: payload.clone(),
        });
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__hits)")
                .expect("hits"),
            "0",
            "a mismatched target origin must not deliver"
        );
        engine.receive_remote_window_message(crate::protocol::PostedMessage {
            origin: crate::protocol::SerializedOrigin::parse("https://other.test").expect("origin"),
            target_origin: crate::protocol::TargetOrigin::parse("https://example.test", None)
                .expect("target"),
            payload,
        });
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__hits)")
                .expect("hits"),
            "1",
            "the matching target origin must deliver"
        );
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "window.__origin")
                .expect("origin"),
            "https://other.test",
            "the delivered event carries the sender's origin"
        );
    }

    #[test]
    fn slash_target_origin_resolves_to_the_sender_origin_with_its_identity() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "data:text/html,opaque",
                    "<!doctype html><script>window.__hits = 0; window.onmessage = function () { window.__hits++; };</script>",
                ),
            )
            .expect("mount");
        engine
            .eval_in(FrameId::MAIN, "window.postMessage('self', '/');")
            .expect("post");
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(window.__hits)")
                .expect("hits"),
            "1",
            "`/` must resolve to the sender's origin, and a document is same origin with itself"
        );
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#traverse-the-history-by-a-delta
    #[test]
    fn a_standalone_main_step_restores_a_child_entry() {
        let mut engine = engine();
        engine.use_standalone_history();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/",
                    "<!doctype html><iframe srcdoc=\"<p>one</p>\"></iframe>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        engine
            .eval_in(
                FrameId::MAIN,
                "document.querySelector('iframe').srcdoc = '<p>two</p>'",
            )
            .expect("second load");
        let _ready = engine.drain_ready();
        let body = |engine: &mut Engine| {
            engine
                .eval_in(
                    FrameId::MAIN,
                    "document.querySelector('iframe').contentDocument.body.innerHTML",
                )
                .expect("child body")
        };
        assert_eq!(body(&mut engine), "<p>two</p>");
        engine.traverse_embedded_history(FrameId::MAIN, -1);
        let _ready = engine.drain_ready();
        assert_eq!(body(&mut engine), "<p>one</p>");
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, "String(history.length)")
                .expect("length"),
            "2",
            "the mirror counts joint steps, not one frame's entries"
        );
    }

    #[test]
    fn an_about_blank_navigation_keeps_its_own_history_entry() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "http://a.test/",
                    "<!doctype html><iframe name=f srcdoc=\"<p>one</p>\"></iframe>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#session-history-entry
        engine
            .eval_in(FrameId::MAIN, "window.open('about:blank', 'f')")
            .expect("blank navigation");
        let _ready = engine.drain_ready();
        engine
            .eval_in(
                FrameId::MAIN,
                "document.querySelector('iframe').srcdoc = '<p>two</p>'",
            )
            .expect("srcdoc navigation");
        let _ready = engine.drain_ready();
        let child = engine
            .frames
            .keys()
            .copied()
            .find(|frame| *frame != FrameId::MAIN)
            .expect("child frame");
        let events = engine.take_browser_events().expect("events");
        let child_entries: Vec<crate::protocol::EntryId> = events
            .iter()
            .filter(|(frame, _)| *frame == child)
            .filter_map(|(_, event)| match event {
                crate::protocol::BrowserEvent::FrameAdded { entry, .. }
                | crate::protocol::BrowserEvent::NavigationStarted { entry, .. } => Some(*entry),
                _ => None,
            })
            .collect();
        assert_eq!(
            child_entries.len(),
            4,
            "initial about:blank, first srcdoc, blank navigation, and second srcdoc each allocate a distinct EntryId"
        );
        assert_eq!(engine.entry_cache.len(), 4);
        let active = crate::protocol::HistorySnapshot {
            length: 4,
            index: 2,
            state: None,
        };
        engine.set_history(child, &active);
        let iframe = "document.querySelector('iframe').contentWindow";
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, &format!("String({iframe}.history.length)"))
                .expect("length"),
            "4",
            "the mirror reports the joint length the browser sent"
        );
        let blank = crate::protocol::HistorySnapshot {
            length: 4,
            index: 1,
            state: None,
        };
        engine
            .traverse_frame_history(child, child_entries[2], "about:blank", &blank, false, false)
            .expect("traverse");
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .eval_in(FrameId::MAIN, &format!("String({iframe}.location.href)"))
                .expect("href"),
            "about:blank",
            "going back restores the blank document the navigation created"
        );
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-history-back
    #[test]
    fn a_child_push_state_precedes_the_back_it_queues() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/", "<!doctype html><iframe></iframe>"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let child = engine
            .frames
            .keys()
            .copied()
            .find(|frame| *frame != FrameId::MAIN)
            .expect("child frame");
        // https://w3c.github.io/FileAPI/#blob-url-entry-environment
        engine
            .eval_in(
                FrameId::MAIN,
                "const f = document.querySelector('iframe');\
                 f.src = URL.createObjectURL(new Blob(['<p>one</p>'], {type: 'text/html'}));",
            )
            .expect("blob load");
        let _ready = engine.drain_ready();
        let outcome = engine
            .eval_in(
                FrameId::MAIN,
                "const w = document.querySelector('iframe').contentWindow;\
                 let r; try { w.history.pushState({}, '', '#pushed'); w.history.back(); r = 'ok'; }\
                 catch (e) { r = String(e); } r",
            )
            .expect("script");
        assert_eq!(outcome, "ok", "the child history calls succeeded");
        let _ready = engine.drain_ready();
        let events = engine.take_browser_events().expect("events");
        let history: Vec<&crate::protocol::BrowserEvent> = events
            .iter()
            .filter(|(frame, _)| *frame == child)
            .map(|(_, event)| event)
            .filter(|event| {
                matches!(
                    event,
                    crate::protocol::BrowserEvent::HistoryUpdated { .. }
                        | crate::protocol::BrowserEvent::HistoryTraversal { .. }
                )
            })
            .collect();
        assert!(
            matches!(
                history.first(),
                Some(crate::protocol::BrowserEvent::HistoryUpdated {
                    handling: crate::protocol::HistoryHandling::Push,
                    ..
                })
            ),
            "the push reaches the browser before the back: {history:?}"
        );
        assert!(
            matches!(
                history.get(1),
                Some(crate::protocol::BrowserEvent::HistoryTraversal { delta: -1 })
            ),
            "the back follows it: {history:?}"
        );
    }

    // https://html.spec.whatwg.org/multipage/browsing-the-web.html#clear-the-forward-session-history
    #[test]
    fn a_history_sync_truncates_a_cleared_forward_branch() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/",
                    "<!doctype html><iframe srcdoc=\"<p>one</p>\"></iframe>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let child = engine
            .frames
            .keys()
            .copied()
            .find(|frame| *frame != FrameId::MAIN)
            .expect("child frame");
        engine
            .eval_in(
                FrameId::MAIN,
                "document.querySelector('iframe').srcdoc = '<p>two</p>'",
            )
            .expect("second load");
        let _ready = engine.drain_ready();
        let events = engine.take_browser_events().expect("events");
        let child_entries: Vec<crate::protocol::EntryId> = events
            .iter()
            .filter(|(frame, _)| *frame == child)
            .filter_map(|(_, event)| match event {
                crate::protocol::BrowserEvent::FrameAdded { entry, .. }
                | crate::protocol::BrowserEvent::NavigationStarted { entry, .. } => Some(*entry),
                _ => None,
            })
            .collect();
        assert_eq!(child_entries.len(), 3);
        assert_eq!(engine.entry_cache.len(), 3);

        engine.evict_history_entries(&[child_entries[0], child_entries[2]]);
        assert_eq!(engine.entry_cache.len(), 1, "the evicted entries are gone");
        assert!(!engine.entry_cache.contains_key(&child_entries[0]));
        assert!(engine.entry_cache.contains_key(&child_entries[1]));
        assert!(!engine.entry_cache.contains_key(&child_entries[2]));
    }

    #[test]
    fn mutations_in_one_batch_settle_once() {
        let (mut engine, _clock) = clocked_engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/",
                    "<!doctype html><div id=d style=\"width:1px;height:1px\"></div>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        engine
            .frames
            .get_mut(&FrameId::MAIN)
            .expect("main frame")
            .reset_blitz_resolve_passes();
        engine
            .eval_in(
                FrameId::MAIN,
                "var d = document.getElementById('d'); \
                 for (let i = 0; i < 50; i++) { \
                   setTimeout(() => { d.style.width = (i + 2) + 'px'; }, 0); \
                 }",
            )
            .expect("schedule mutations");
        let _ready = engine.drain_ready();
        assert_eq!(
            engine
                .frames
                .get(&FrameId::MAIN)
                .expect("main frame")
                .blitz_resolve_passes(),
            1,
            "fifty tasks' mutations before the next paint must share one resolve"
        );
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-createIsolatedWorld
    #[test]
    fn isolated_world_queries_use_its_realm_and_its_timers_fire_there() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/isolated-world",
                    "<!doctype html><p>one</p><p>two</p>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let query = engine
            .execute_remote_in(
                FrameId::MAIN,
                crate::ScriptSource::Isolated {
                    world: "probe",
                    source: r"
                    (function () {
                      const list = document.querySelectorAll('p');
                      setTimeout(() => { window.__isolatedTimer = true; }, 0);
                      return JSON.stringify({
                        ownPrototype: Object.getPrototypeOf(list) === NodeList.prototype,
                        instance: list instanceof NodeList,
                        length: list.length,
                      });
                    })()
                    ",
                },
                None,
            )
            .expect("isolated query");
        assert!(
            matches!(
                query,
                crate::RemoteValue::String(ref value)
                    if value == r#"{"ownPrototype":true,"instance":true,"length":2}"#
            ),
            "the isolated NodeList must use the isolated realm: {query:?}"
        );
        for _ in 0..20 {
            let _ready = engine.drain_ready();
            let fired = engine
                .execute_remote_in(
                    FrameId::MAIN,
                    crate::ScriptSource::Isolated {
                        world: "probe",
                        source: "String(window.__isolatedTimer === true)",
                    },
                    None,
                )
                .expect("isolated timer probe");
            if matches!(fired, crate::RemoteValue::String(ref value) if value == "true") {
                return;
            }
        }
        panic!("a timer scheduled in the isolated world must fire in that world");
    }

    // https://dom.spec.whatwg.org/#concept-event-dispatch
    #[test]
    fn isolated_world_window_listeners_observe_page_events() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/isolated-events",
                    "<!doctype html><input id=checkbox type=checkbox>",
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let installed = engine
            .execute_remote_in(
                FrameId::MAIN,
                crate::ScriptSource::Isolated {
                    world: "probe",
                    source: r"
                    (function () {
                      window.__events = [];
                      window.addEventListener('click', event => {
                        window.__events.push(event.type);
                        event.preventDefault();
                      }, true);
                      return true;
                    })()
                    ",
                },
                None,
            )
            .expect("isolated listener");
        assert!(
            matches!(installed, crate::RemoteValue::Bool(true)),
            "the isolated listener must install: {installed:?}"
        );
        let clicked = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const checkbox = document.querySelector('#checkbox');
                  checkbox.click();
                  return JSON.stringify({ checked: checkbox.checked });
                })()
                ",
            )
            .expect("main click");
        assert_eq!(
            clicked, r#"{"checked":false}"#,
            "an isolated window listener must be able to cancel the page event"
        );
        let events = engine
            .execute_remote_in(
                FrameId::MAIN,
                crate::ScriptSource::Isolated {
                    world: "probe",
                    source: "JSON.stringify(window.__events)",
                },
                None,
            )
            .expect("isolated event probe");
        assert!(
            matches!(events, crate::RemoteValue::String(ref value) if value == r#"["click"]"#),
            "the isolated window listener must observe the page event: {events:?}"
        );
    }

    // https://drafts.csswg.org/css-font-loading/#font-face-set-ready
    #[test]
    fn isolated_and_lazy_realms_observe_font_face_status_after_settlement() {
        use base64::Engine as _;

        let encoded = base64::engine::general_purpose::STANDARD.encode(blitz_dom::BULLET_FONT);
        let html = format!(
            "<!doctype html><style>\
             @font-face {{ font-family: LoadedFace; src: url(\"data:font/ttf;base64,{encoded}\"); }}\
             @font-face {{ font-family: ErrorFace; src: local(NoSuchFamily); }}\
             @media all {{ @font-face {{ font-family: NestedFace; src: url(\"data:font/ttf;base64,{encoded}\"); }} }}\
             </style><p style=\"font-family: LoadedFace\">hello</p>\
             <p style=\"font-family: ErrorFace\">hello</p>"
        );
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/isolated-fonts", &html),
            )
            .expect("mount");
        for _ in 0..10 {
            let _ready = engine.drain_ready();
        }
        let probe = r"
            (function () {
              window.__fontsReady = false;
              document.fonts.ready.then(() => { window.__fontsReady = true; });
              return JSON.stringify({
                status: document.fonts.status,
                size: document.fonts.size,
                faces: Array.from(document.fonts, face => [face.family, face.status]),
              });
            })()
        ";
        let expected = r#"{"status":"loaded","size":3,"faces":[["LoadedFace","loaded"],["ErrorFace","error"],["NestedFace","unloaded"]]}"#;
        let isolated = engine
            .execute_remote_in(
                FrameId::MAIN,
                crate::ScriptSource::Isolated {
                    world: "utility",
                    source: probe,
                },
                None,
            )
            .expect("isolated fonts probe");
        assert!(
            matches!(isolated, crate::RemoteValue::String(ref value) if value == expected),
            "isolated world must read settled/unloaded font statuses: {isolated:?}"
        );
        let _ready = engine.drain_ready();
        let isolated_ready = engine
            .execute_remote_in(
                FrameId::MAIN,
                crate::ScriptSource::Isolated {
                    world: "utility",
                    source: "String(window.__fontsReady)",
                },
                None,
            )
            .expect("isolated ready probe");
        assert!(
            matches!(isolated_ready, crate::RemoteValue::String(ref value) if value == "true"),
            "document.fonts.ready must resolve in the isolated world: {isolated_ready:?}"
        );
        let main = engine
            .eval_in(FrameId::MAIN, probe)
            .expect("main fonts probe");
        assert_eq!(
            main, expected,
            "lazily created main world must also observe settled/unloaded font statuses"
        );
        let _ready = engine.drain_ready();
        let main_ready = engine
            .eval_in(FrameId::MAIN, "String(window.__fontsReady)")
            .expect("main ready probe");
        assert_eq!(
            main_ready, "true",
            "document.fonts.ready must resolve in a lazily created main world"
        );
    }

    // https://webassembly.github.io/spec/js-api/#dom-memory-grow
    #[test]
    fn web_assembly_memory_grow_extends_a_shared_buffer_in_place() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/memory", "<!doctype html><p>memory"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const memory = new WebAssembly.Memory({shared: true, initial: 1, maximum: 2});
                  const buffer = memory.buffer;
                  const view = new Uint8Array(buffer);
                  view[0] = 7;
                  const previous = memory.grow(1);
                  let overflow;
                  try { memory.grow(1); } catch (error) { overflow = error.name; }
                  let missingMaximum;
                  try { new WebAssembly.Memory({shared: true, initial: 1}); }
                  catch (error) { missingMaximum = error.name; }
                  return JSON.stringify({
                    previous,
                    sameBuffer: memory.buffer === buffer,
                    shared: buffer instanceof SharedArrayBuffer,
                    growable: buffer.growable,
                    byteLength: memory.buffer.byteLength,
                    viewLength: view.length,
                    firstByte: view[0],
                    overflow,
                    missingMaximum,
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            probe,
            r#"{"previous":1,"sameBuffer":true,"shared":true,"growable":true,"byteLength":131072,"viewLength":131072,"firstByte":7,"overflow":"RangeError","missingMaximum":"TypeError"}"#
        );
    }

    // https://webassembly.github.io/spec/js-api/#ref-for-refresh-the-memory-buffer
    #[test]
    fn web_assembly_memory_grow_replaces_a_fixed_buffer() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/memory", "<!doctype html><p>memory"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const memory = new WebAssembly.Memory({initial: 1, maximum: 2});
                  const buffer = memory.buffer;
                  new Uint8Array(buffer)[0] = 9;
                  const resizable = buffer.resizable;
                  const maxByteLength = buffer.maxByteLength;
                  const previous = memory.grow(1);
                  const after = memory.buffer;
                  let overflow;
                  try { memory.grow(1); } catch (error) { overflow = error.name; }
                  const fixed = new WebAssembly.Memory({initial: 1, maximum: 1});
                  const fixedBuffer = fixed.buffer;
                  const zero = fixed.grow(0);
                  return JSON.stringify({
                    previous,
                    resizable,
                    maxByteLength,
                    oldByteLength: buffer.byteLength,
                    oldDetached: buffer.detached,
                    byteLength: after.byteLength,
                    firstByte: new Uint8Array(after)[0],
                    resizableAfter: after.resizable,
                    overflow,
                    zero,
                    zeroReplaced: fixed.buffer !== fixedBuffer,
                    zeroDetached: fixedBuffer.detached,
                    zeroByteLength: fixed.buffer.byteLength,
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            probe,
            r#"{"previous":1,"resizable":false,"maxByteLength":65536,"oldByteLength":0,"oldDetached":true,"byteLength":131072,"firstByte":9,"resizableAfter":false,"overflow":"RangeError","zero":1,"zeroReplaced":true,"zeroDetached":true,"zeroByteLength":65536}"#
        );
    }

    #[test]
    fn canvas_2d_paints_into_screenshot() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/canvas",
                    r##"<!doctype html><body style="margin:0"><canvas id="c" width="64" height="64"></canvas><script>const ctx = document.getElementById("c").getContext("2d"); ctx.fillStyle = "#cc2211"; ctx.fillRect(0, 0, 64, 64);</script></body>"##,
                ),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let frame = engine
            .render_frame(
                FrameId::MAIN,
                &crate::ScreenshotRequest {
                    viewport_width: 64,
                    viewport_height: 64,
                    clip: None,
                    format: crate::ScreenshotFormat::Png,
                    omit_background: false,
                },
            )
            .expect("render");
        let center = ((32 * 64 + 32) * 4) as usize;
        let pixel = &frame.data[center..center + 4];
        assert!(
            pixel[0] > 180 && pixel[1] < 60 && pixel[2] < 40 && pixel[3] == 255,
            "expected red canvas pixel at center, got {pixel:?}"
        );
    }

    // https://chromedevtools.github.io/devtools-protocol/tot/Page/#method-captureScreenshot
    #[test]
    fn render_frame_reflects_document_mutations_and_viewport_changes() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/render-frame",
                    "<!doctype html><body style=\"margin:0\"><div style=\"width:200px;height:200px;background:rgb(200,10,10)\"></div>",
                ),
            )
            .expect("mount");
        for _ in 0..5 {
            let _ready = engine.drain_ready();
        }
        let request = crate::ScreenshotRequest {
            viewport_width: 64,
            viewport_height: 48,
            clip: None,
            format: crate::ScreenshotFormat::Png,
            omit_background: false,
        };
        let first = engine
            .render_frame(FrameId::MAIN, &request)
            .expect("first render");
        assert_eq!((first.width, first.height), (64, 48));
        let center = ((24 * 64 + 32) * 4) as usize;
        let pixel = &first.data[center..center + 4];
        assert!(
            pixel[0] > 180 && pixel[1] < 60 && pixel[2] < 60 && pixel[3] == 255,
            "expected the red background, got {pixel:?}"
        );
        engine
            .eval_in(
                FrameId::MAIN,
                "document.querySelector('div').style.background = 'rgb(10,10,200)'",
            )
            .expect("mutate");
        let _ready = engine.drain_ready();
        let mutated = engine
            .render_frame(FrameId::MAIN, &request)
            .expect("render after mutation");
        let pixel = &mutated.data[center..center + 4];
        assert!(
            pixel[0] < 60 && pixel[1] < 60 && pixel[2] > 180,
            "the repaint must reflect the DOM mutation, got {pixel:?}"
        );
        let wider = crate::ScreenshotRequest {
            viewport_width: 96,
            viewport_height: 72,
            clip: None,
            format: crate::ScreenshotFormat::Png,
            omit_background: false,
        };
        let resized = engine
            .render_frame(FrameId::MAIN, &wider)
            .expect("render at a new viewport");
        assert_eq!((resized.width, resized.height), (96, 72));
        let center = ((36 * 96 + 48) * 4) as usize;
        let pixel = &resized.data[center..center + 4];
        assert!(
            pixel[0] < 60 && pixel[1] < 60 && pixel[2] > 180,
            "the resized render must still show the mutated background, got {pixel:?}"
        );
        let restored = engine
            .render_frame(FrameId::MAIN, &request)
            .expect("render at the original viewport");
        assert_eq!(
            restored.data, mutated.data,
            "the probe viewport must be restored after every render"
        );
    }

    #[test]
    fn device_scale_factor_restyles_and_scales_render() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount(
                    "https://example.test/device-scale-factor",
                    "<!doctype html><style>body{margin:0;background:rgb(10,120,20)}@media (resolution: 2dppx){body{background:rgb(20,30,220)}}#probe{position:absolute;left:10px;top:10px;width:20px;height:10px;background:rgb(240,240,240)}</style><body><div id=probe></div></body>",
                ),
            )
            .expect("mount");
        for _ in 0..5 {
            let _ready = engine.drain_ready();
        }
        let request = crate::ScreenshotRequest {
            viewport_width: 50,
            viewport_height: 40,
            clip: None,
            format: crate::ScreenshotFormat::Png,
            omit_background: false,
        };
        let first = engine
            .render_frame(FrameId::MAIN, &request)
            .expect("render at scale 1");
        assert_eq!((first.width, first.height), (50, 40));
        let pixel = &first.data[((30 * 50 + 40) * 4) as usize..][..4];
        assert!(
            pixel[1] > 80 && pixel[2] < 60,
            "the 1x render must use the green rule, got {pixel:?}"
        );

        engine
            .set_viewport(
                FrameId::MAIN,
                crate::Viewport::new(50, 40, crate::DeviceScaleFactor::new(2.0).expect("scale")),
            )
            .expect("set scale");
        let scaled = engine
            .render_frame(FrameId::MAIN, &request)
            .expect("render at scale 2");
        assert_eq!((scaled.width, scaled.height), (100, 80));
        let pixel = &scaled.data[((50 * 100 + 70) * 4) as usize..][..4];
        assert!(
            pixel[2] > 180 && pixel[0] < 60,
            "the 2x render must use the resolution rule, got {pixel:?}"
        );
        let probe = &scaled.data[((30 * 100 + 50) * 4) as usize..][..4];
        assert!(
            probe[0] > 200 && probe[1] > 200 && probe[2] > 200,
            "the 2x render must paint the CSS box at device scale, got {probe:?}"
        );

        let clipped = crate::ScreenshotRequest {
            clip: Some(crate::ScreenshotClip {
                x: 10.0,
                y: 5.0,
                width: 20.0,
                height: 15.0,
            }),
            ..request
        };
        let clipped = engine
            .render_frame(FrameId::MAIN, &clipped)
            .expect("clipped render");
        assert_eq!((clipped.width, clipped.height), (40, 30));
    }

    #[test]
    fn web_assembly_memory_validates_its_descriptor() {
        let mut engine = engine();
        engine
            .mount_frame(
                FrameId::MAIN,
                &mount("https://example.test/memory", "<!doctype html><p>memory"),
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let probe = engine
            .eval_in(
                FrameId::MAIN,
                r"
                (function () {
                  const name = (make) => {
                    try { make(); return 'none'; } catch (error) { return error.name; }
                  };
                  const memory = new WebAssembly.Memory({initial: 1n, maximum: 2n, address: 'i64'});
                  const grown = memory.grow(1n);
                  return JSON.stringify({
                    maximumBelowInitial: name(() => new WebAssembly.Memory({initial: 2, maximum: 1})),
                    tooManyPages: name(() => new WebAssembly.Memory({initial: 65537})),
                    negative: name(() => new WebAssembly.Memory({initial: -1})),
                    missingInitial: name(() => new WebAssembly.Memory({maximum: 1})),
                    sharedWithoutMaximum: name(() => new WebAssembly.Memory({shared: true, initial: 1})),
                    nonObject: name(() => new WebAssembly.Memory(null)),
                    fraction: new WebAssembly.Memory({initial: 1.9}).buffer.byteLength,
                    numberForI64: name(() => new WebAssembly.Memory({initial: 1, address: 'i64'})),
                    grown: String(grown),
                    i64ByteLength: memory.buffer.byteLength,
                    tag: Object.prototype.toString.call(memory),
                  });
                })()
                ",
            )
            .expect("probe");
        assert_eq!(
            probe,
            r#"{"maximumBelowInitial":"RangeError","tooManyPages":"RangeError","negative":"TypeError","missingInitial":"TypeError","sharedWithoutMaximum":"TypeError","nonObject":"TypeError","fraction":65536,"numberForI64":"TypeError","grown":"1","i64ByteLength":131072,"tag":"[object WebAssembly.Memory]"}"#
        );
    }
}

#[cfg(test)]
mod local_popup_tests {
    use super::{Engine, EngineGroup, FrameId, Mount, ResponseHead};
    use crate::test_services::NullServices;
    use std::sync::Arc;
    use url::Url;

    // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-auxiliary-browsing-context
    #[test]
    fn a_same_site_popup_shares_the_openers_javascript_runtime() {
        let group = EngineGroup::new(&crate::Fonts::default());
        let tab = crate::protocol::TabState {
            id: Some(crate::protocol::WindowId::new(2)),
            name: crate::protocol::ContextName::parse("peer"),
            auxiliary_with_opener: true,
            popup_sandbox: crate::protocol::SandboxFlags::empty(),
            secure_context: Some(false),
            time_zone: None,
        };
        let services = Arc::new(NullServices::opening_local_window(2, tab, false));
        let mut engine = Engine::in_group(
            &group,
            services,
            Arc::new(crate::js::Stop::new()),
            Arc::new(tokio::sync::Notify::new()),
            net::ValidIdentity::default(),
        );
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        Url::parse("https://example.test/").expect("URL"),
                        Some("text/html".to_owned()),
                        None,
                    ),
                    tab: crate::protocol::TabState::default(),
                    body: b"<!doctype html><script>window.__popup = window.open('about:blank', 'peer');</script>"
                        .to_vec(),
                },
            )
            .expect("mount");
        let _ready = engine.drain_ready();
        let mut pending = group.take_pending_windows();
        assert_eq!(pending.len(), 1, "the opener created one local engine");
        let mut popup = pending.pop().expect("popup").1;
        let _ready = popup.drain_ready();
        assert_eq!(
            engine
                .eval_in(
                    FrameId::MAIN,
                    "[window.__popup.document.URL, window.__popup.document.body !== null, window.__popup.name].join(',')"
                )
                .expect("evaluate"),
            "about:blank,true,peer"
        );
    }
}
