use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use renderer::{
    BrowsingContextHost, DialCancellation, DialCompletion, DialRequest, Engine, EngineGroup,
    FrameId, MAX_RESPONSE_BODY_BYTES, MessagingHost, NetworkHost, Stop, StorageChange,
    StorageError, StorageHost, StorageKind, TURN_SCRIPT_BUDGET, TabError,
};
use tokio::sync::Notify;
use url::Url;

use crate::exchange::{Frame, RequestId};
use crate::wire::MAX_BODY_CHUNK_BYTES;
use crate::wire::{
    BodyChunk, BrowsingContextCall, Command, FromRenderer, HostNotice, MessagingCall, NetworkCall,
    RendererAssignmentId, RendererCall, RendererNotice, RendererReply, Reply, ResponseStart,
    ServiceCall, ServiceReply, StorageCall, ToRenderer,
};
use renderer::{OpenerPolicy, WindowId};

const MAX_CANCELLED_STREAMS: usize = 256;

enum Handled {
    Reply(Reply),
    Screenshot(Vec<u8>),
    Render(renderer::RgbaImage),
}

pub(crate) struct Pump {
    pub(crate) ran: bool,
    pub(crate) next_deadline: Option<Instant>,
    pub(crate) failed: bool,
}

pub(crate) trait HostClient: Send + Sync + 'static {
    fn call(&self, assignment: RendererAssignmentId, call: ServiceCall) -> Option<ServiceReply>;

    // https://w3c.github.io/hr-time/#dfn-monotonic-clock
    fn clock(&self) -> net::Clock {
        net::Clock::default()
    }

    fn start_dial(
        &self,
        assignment: RendererAssignmentId,
        request: DialRequest,
        completion: DialCompletion,
    ) -> DialCancellation;

    fn dial_blocking(
        &self,
        assignment: RendererAssignmentId,
        request: DialRequest,
        timeout: Duration,
    ) -> Result<renderer::DialOutcome, renderer::DialFailure> {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let cancel = self.start_dial(
            assignment,
            request,
            Box::new(move |outcome| {
                let _ = send.send(outcome);
            }),
        );
        if let Ok(outcome) = receive.recv_timeout(timeout) {
            outcome
        } else {
            cancel();
            Err(renderer::DialFailure::Timeout)
        }
    }
}

pub(crate) trait SyncServiceHost: Send + Sync + 'static {
    fn call(&self, assignment: RendererAssignmentId, call: ServiceCall) -> Option<ServiceReply>;

    // https://w3c.github.io/hr-time/#dfn-monotonic-clock
    fn clock(&self) -> net::Clock;
}

pub(crate) struct HostServices {
    assignment: RendererAssignmentId,
    client: Arc<dyn HostClient>,
}

impl HostServices {
    pub(crate) fn new(assignment: RendererAssignmentId, client: Arc<dyn HostClient>) -> Self {
        Self { assignment, client }
    }

    fn call(&self, call: ServiceCall) -> Option<ServiceReply> {
        self.client.call(self.assignment, call)
    }
}

impl NetworkHost for HostServices {
    fn clock(&self) -> net::Clock {
        self.client.clock()
    }

    fn start_dial(&self, request: DialRequest, completion: DialCompletion) -> DialCancellation {
        self.client.start_dial(self.assignment, request, completion)
    }

    fn dial_blocking(
        &self,
        request: DialRequest,
        timeout: Duration,
    ) -> Result<renderer::DialOutcome, renderer::DialFailure> {
        self.client.dial_blocking(self.assignment, request, timeout)
    }

    fn dial_read(
        &self,
        stream: renderer::StreamId,
    ) -> Result<Option<Vec<u8>>, renderer::DialFailure> {
        match self.call(ServiceCall::Network(NetworkCall::DialRead { id: stream })) {
            Some(ServiceReply::StreamChunk(result)) => {
                result.map(|chunk| chunk.map(BodyChunk::into_bytes))
            }
            _ => Err(renderer::DialFailure::Connect),
        }
    }

    fn cancel_stream(&self, stream: renderer::StreamId) {
        let _result = self.call(ServiceCall::Network(NetworkCall::CancelStream {
            id: stream,
        }));
    }

    fn dial_sync(
        &self,
        request: renderer::DialRequest,
    ) -> Result<renderer::DialOutcome, renderer::DialFailure> {
        match self.call(ServiceCall::Network(NetworkCall::Dial(Box::new(request)))) {
            Some(ServiceReply::Dial(outcome)) => *outcome,
            _ => Err(renderer::DialFailure::Connect),
        }
    }
}

fn claim(origin: &renderer::StorageKey) -> renderer::SerializedOrigin {
    renderer::SerializedOrigin::from(origin.origin())
}

impl StorageHost for HostServices {
    fn cookies_for(&self, url: &Url, partition_key: Option<&str>) -> String {
        match self.call(ServiceCall::Storage(StorageCall::CookieGet {
            url: url.to_string(),
            partition_key: partition_key.map(str::to_owned),
        })) {
            Some(ServiceReply::Cookie(value)) => value,
            _ => String::new(),
        }
    }

    fn set_cookie(&self, value: &str, url: &Url, partition_key: Option<&str>) {
        let _result = self.call(ServiceCall::Storage(StorageCall::CookieSet {
            value: value.to_owned(),
            url: url.to_string(),
            partition_key: partition_key.map(str::to_owned),
        }));
    }

    fn cookie_store_records(
        &self,
        url: &Url,
        partition_key: Option<&str>,
    ) -> Vec<renderer::ScriptCookie> {
        match self.call(ServiceCall::Storage(StorageCall::CookieStoreGet {
            url: url.to_string(),
            partition_key: partition_key.map(str::to_owned),
        })) {
            Some(ServiceReply::CookieStore(records)) => records,
            _ => Vec::new(),
        }
    }

    fn cookie_store_store(
        &self,
        write: &net::ScriptCookieWrite,
        url: &Url,
        partition_key: Option<&str>,
    ) {
        let _reply = self.call(ServiceCall::Storage(StorageCall::CookieStoreSet {
            write: write.clone(),
            url: url.to_string(),
            partition_key: partition_key.map(str::to_owned),
        }));
    }

    fn remote_session_get(
        &self,
        window: WindowId,
        origin: &renderer::StorageKey,
        key: &str,
    ) -> Option<String> {
        match self.call(ServiceCall::Storage(StorageCall::RemoteSessionGet {
            window,
            origin: claim(origin),
            key: key.to_owned(),
        })) {
            Some(ServiceReply::StorageValue(value)) => value,
            _ => None,
        }
    }
    fn storage_get(
        &self,
        kind: StorageKind,
        origin: &renderer::StorageKey,
        key: &str,
    ) -> Option<String> {
        match self.call(ServiceCall::Storage(StorageCall::Get {
            kind,
            origin: claim(origin),
            key: key.to_owned(),
        })) {
            Some(ServiceReply::StorageValue(value)) => value,
            _ => None,
        }
    }

    fn storage_keys(&self, kind: StorageKind, origin: &renderer::StorageKey) -> Vec<String> {
        match self.call(ServiceCall::Storage(StorageCall::Keys {
            kind,
            origin: claim(origin),
        })) {
            Some(ServiceReply::StorageKeys(keys)) => keys,
            _ => Vec::new(),
        }
    }

    fn storage_set(
        &self,
        kind: StorageKind,
        origin: &renderer::StorageKey,
        url: &str,
        key: &str,
        value: &str,
        source: FrameId,
    ) -> Result<Option<StorageChange>, StorageError> {
        match self.call(ServiceCall::Storage(StorageCall::Set {
            kind,
            origin: claim(origin),
            url: url.to_owned(),
            key: key.to_owned(),
            value: value.to_owned(),
            source,
        })) {
            Some(ServiceReply::StorageChanged(change)) => change,
            _ => Ok(None),
        }
    }

    fn storage_remove(
        &self,
        kind: StorageKind,
        origin: &renderer::StorageKey,
        url: &str,
        key: &str,
        source: FrameId,
    ) -> Option<StorageChange> {
        match self.call(ServiceCall::Storage(StorageCall::Remove {
            kind,
            origin: claim(origin),
            url: url.to_owned(),
            key: key.to_owned(),
            source,
        })) {
            Some(ServiceReply::StorageChanged(Ok(change))) => change,
            _ => None,
        }
    }

    fn storage_clear(
        &self,
        kind: StorageKind,
        origin: &renderer::StorageKey,
        url: &str,
        source: FrameId,
    ) -> Option<StorageChange> {
        match self.call(ServiceCall::Storage(StorageCall::Clear {
            kind,
            origin: claim(origin),
            url: url.to_owned(),
            source,
        })) {
            Some(ServiceReply::StorageChanged(Ok(change))) => change,
            _ => None,
        }
    }

    fn create_object_url(
        &self,
        scope: u64,
        origin: &renderer::SerializedOrigin,
        contents: String,
        content_type: String,
    ) -> Option<String> {
        match self.call(ServiceCall::Storage(StorageCall::BlobCreate {
            scope,
            origin: origin.clone(),
            contents,
            content_type,
        })) {
            Some(ServiceReply::BlobUrl(url)) => url,
            _ => None,
        }
    }

    fn resolve_object_url(
        &self,
        scope: u64,
        origin: &renderer::SerializedOrigin,
        url: &str,
    ) -> Option<renderer::BlobRecord> {
        match self.call(ServiceCall::Storage(StorageCall::BlobResolve {
            scope,
            origin: origin.clone(),
            url: url.to_owned(),
        })) {
            Some(ServiceReply::Blob(record)) => record,
            _ => None,
        }
    }

    fn revoke_object_url(&self, scope: u64, origin: &renderer::SerializedOrigin, url: &str) {
        let _result = self.call(ServiceCall::Storage(StorageCall::BlobRevoke {
            scope,
            origin: origin.clone(),
            url: url.to_owned(),
        }));
    }

    fn unload_object_urls(&self, scope: u64) {
        let _result = self.call(ServiceCall::Storage(StorageCall::BlobUnload { scope }));
    }
}

impl BrowsingContextHost for HostServices {
    fn window_open(
        &self,
        url: Option<&Url>,
        target: &renderer::TargetName,
        opener: OpenerPolicy,
        source: &renderer::NavigationSource,
    ) -> Option<renderer::OpenedWindow> {
        match self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::WindowOpen {
                url: url.cloned(),
                target: target.clone(),
                opener,
                source: source.clone(),
            },
        )) {
            Some(ServiceReply::OpenedWindow(window)) => window,
            _ => None,
        }
    }

    fn for_assignment(&self, assignment: u64) -> Option<Arc<dyn renderer::BrowserServices>> {
        Some(Arc::new(HostServices::new(
            RendererAssignmentId::new(assignment),
            Arc::clone(&self.client),
        )))
    }

    fn navigate_named(
        &self,
        name: &renderer::ContextName,
        url: Option<&Url>,
        opener: OpenerPolicy,
        source: &renderer::NavigationSource,
    ) -> Option<WindowId> {
        match self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::NavigateNamed {
                name: name.clone(),
                url: url.cloned(),
                opener,
                source: source.clone(),
            },
        )) {
            Some(ServiceReply::Window(tab)) => tab,
            _ => None,
        }
    }

    fn navigate_top_level(&self, url: &Url, source: &renderer::NavigationSource) -> bool {
        matches!(
            self.call(ServiceCall::BrowsingContext(
                BrowsingContextCall::NavigateTopLevel {
                    url: url.clone(),
                    source: source.clone(),
                },
            )),
            Some(ServiceReply::Unit)
        )
    }

    fn frame_created(
        &self,
        frame: FrameId,
        parent: FrameId,
        kind: renderer::FrameKind,
        sandbox: renderer::SandboxFlags,
    ) {
        let _result = self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::FrameCreated {
                frame,
                parent,
                kind,
                sandbox,
            },
        ));
    }

    fn frame_destroyed(&self, frame: FrameId) {
        let _result = self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::FrameDestroyed { frame },
        ));
    }

    fn set_window_name(&self, change: renderer::NameChange) {
        let _result = self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::WindowName { change },
        ));
    }

    fn window_close(&self, window: WindowId) {
        let _result = self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::WindowClose { window },
        ));
    }

    fn window_opener(&self) -> Option<WindowId> {
        match self.call(ServiceCall::BrowsingContext(BrowsingContextCall::Opener)) {
            Some(ServiceReply::Window(tab)) => tab,
            _ => None,
        }
    }

    fn window_post_message(&self, window: WindowId, message: renderer::PostedMessage) {
        let _result = self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::WindowMessage { window, message },
        ));
    }

    fn user_prompt(
        &self,
        frame: FrameId,
        kind: renderer::PromptKind,
        message: &str,
        default_value: Option<&str>,
    ) -> renderer::PromptOutcome {
        match self.call(ServiceCall::BrowsingContext(
            BrowsingContextCall::UserPrompt {
                frame,
                kind,
                message: message.to_owned(),
                default_value: default_value.map(str::to_owned),
            },
        )) {
            Some(ServiceReply::Prompt(outcome)) => outcome,
            _ => renderer::PromptOutcome::Dismissed,
        }
    }
}

impl MessagingHost for HostServices {
    fn broadcast_post(
        &self,
        origin: &renderer::StorageKey,
        name: &str,
        payload: &str,
        channel: u64,
    ) {
        let _result = self.call(ServiceCall::Messaging(MessagingCall::BroadcastPost {
            origin: claim(origin),
            name: name.to_owned(),
            payload: payload.to_owned(),
            channel,
        }));
    }
}

pub(crate) struct Session {
    group: EngineGroup,
    fonts: renderer::Fonts,
    engines: HashMap<RendererAssignmentId, Engine>,
    responses: ResponseStreams,
    identity: net::ValidIdentity,
    generations: HashMap<RendererAssignmentId, u64>,
    stop: Arc<Stop>,
    wake: Arc<Notify>,
    client: Arc<dyn HostClient>,
    // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — a host that drives the clock pins one script turn's wall-clock budget here.
    turn_budget: Duration,
}

impl Session {
    pub(crate) fn new(stop: Arc<Stop>, wake: Arc<Notify>, client: Arc<dyn HostClient>) -> Self {
        let fonts = renderer::Fonts::default();
        Self {
            group: EngineGroup::new(&fonts),
            fonts,
            engines: HashMap::new(),
            responses: ResponseStreams::default(),
            identity: net::ValidIdentity::default(),
            generations: HashMap::new(),
            stop,
            wake,
            client,
            turn_budget: TURN_SCRIPT_BUDGET,
        }
    }

    pub(crate) fn with_turn_budget(mut self, turn_budget: Duration) -> Self {
        self.turn_budget = turn_budget;
        self
    }

    pub(crate) fn handle(
        &mut self,
        input: Option<ToRenderer>,
        out: &mut impl FnMut(FromRenderer) -> bool,
    ) -> bool {
        // https://html.spec.whatwg.org/multipage/document-sequences.html#creating-a-new-browsing-context — a local popup's engine is queued from the opener's script, and the browser may address its first response before the next page turn.
        self.drain_pending_windows();
        match input {
            Some(Frame::Notify(HostNotice::Hello { identity })) => {
                self.identity = *identity;
                true
            }
            Some(Frame::Notify(HostNotice::Assign { assignment })) => {
                self.generations.insert(assignment, 0);
                self.assign_engine(assignment)
            }
            Some(Frame::Notify(HostNotice::Release { assignment })) => {
                self.responses.release(assignment, &mut self.engines);
                self.generations.remove(&assignment);
                if let Some(mut engine) = self.engines.remove(&assignment) {
                    engine.release();
                }
                true
            }
            Some(Frame::Call {
                id,
                body:
                    RendererCall::Command {
                        assignment,
                        command,
                    },
            }) => self.handle_request(out, id, assignment, command),
            Some(Frame::Call {
                id,
                body: RendererCall::Response { response },
            }) => self.handle_response_start(out, id, &response),
            Some(Frame::RequestChunk { id, bytes }) => {
                match self.responses.push(id, &bytes, &mut self.engines) {
                    Ok(()) => true,
                    Err((assignment, error)) => reply_result(out, id, (assignment, Err(error))),
                }
            }
            Some(Frame::RequestEnd { id, error: None }) => {
                if self.responses.is_cancelled(id) {
                    true
                } else {
                    let result = self.responses.finish(id, &mut self.engines);
                    reply_result(out, id, result)
                }
            }
            Some(Frame::RequestEnd {
                id,
                error: Some(error),
            }) => {
                if self.responses.is_cancelled(id) {
                    true
                } else {
                    let result = self.responses.abort(id, &error, &mut self.engines);
                    reply_result(out, id, result)
                }
            }
            Some(Frame::Notify(HostNotice::StorageEvent {
                origin,
                kind,
                key,
                old_value,
                new_value,
                url,
                source,
            })) => {
                self.queue_storage_event(
                    &renderer::PendingStorageEvent::broadcast(
                        origin, kind, key, old_value, new_value, url,
                    ),
                    source,
                );
                true
            }
            Some(Frame::Notify(HostNotice::BroadcastMessage {
                origin,
                name,
                payload,
                source,
            })) => {
                self.queue_broadcast_message(&origin, &name, &payload, source);
                true
            }
            Some(Frame::Notify(HostNotice::RegisterFont { bytes })) => {
                let _families = self.fonts.register_fallback_font(bytes);
                true
            }
            Some(Frame::Cancel { id }) => {
                self.responses.cancel(id, &mut self.engines);
                true
            }
            Some(
                Frame::Notify(HostNotice::Shutdown)
                | Frame::Reply { .. }
                | Frame::ResponseChunk { .. },
            )
            | None => false,
        }
    }

    pub(crate) fn pump(
        &mut self,
        now: Instant,
        out: &mut impl FnMut(FromRenderer) -> bool,
        outbox_has_room: bool,
    ) -> Pump {
        self.drain_pending_windows();
        let yield_deadline = now + DRAIN_SLICE;
        let script_deadline = now + self.turn_budget;
        let mut ran = false;
        let mut failed = false;
        let mut blocked = false;
        for (assignment, engine) in &mut self.engines {
            if Instant::now() >= yield_deadline {
                ran = true;
                break;
            }
            // https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — a host that has not drained the previous turn must not let the page run further turns into the same bounded buffer.
            if !outbox_has_room && engine.has_pending_events() {
                blocked = true;
                continue;
            }
            if engine.drain_ready_slice(yield_deadline, script_deadline) {
                ran = true;
            }
            let generation = self.generations.get(assignment).copied().unwrap_or(0);
            if !publish(*assignment, generation, engine, out, outbox_has_room) {
                failed = true;
                break;
            }
            if engine.has_ready_work() {
                ran = true;
            }
        }
        let next_deadline = if blocked {
            Some(now + EVENT_RETRY)
        } else {
            self.engines
                .values()
                .filter_map(Engine::next_deadline)
                .min()
        };
        Pump {
            ran,
            next_deadline,
            failed,
        }
    }

    pub(crate) fn shutdown(&mut self) {
        for (_, mut engine) in self.engines.drain() {
            engine.shutdown();
        }
    }

    fn handle_response_start(
        &mut self,
        out: &mut impl FnMut(FromRenderer) -> bool,
        id: RequestId,
        response: &ResponseStart,
    ) -> bool {
        let Some(engine) = self.engines.get_mut(&response.assignment) else {
            self.responses.cancel(id, &mut self.engines);
            return reply_result(
                out,
                id,
                (
                    response.assignment,
                    Err(stream_error("response assignment is gone")),
                ),
            );
        };
        if response.frame == FrameId::MAIN {
            let _ = engine.take_browser_events();
            self.generations
                .insert(response.assignment, response.generation);
        }
        match self.responses.start(id, response, engine) {
            Ok(()) => true,
            Err(error) => reply_result(out, id, (response.assignment, Err(error))),
        }
    }

    fn handle_request(
        &mut self,
        out: &mut impl FnMut(FromRenderer) -> bool,
        id: RequestId,
        assignment: RendererAssignmentId,
        command: Command,
    ) -> bool {
        let Some(engine) = self.engines.get_mut(&assignment) else {
            let reply = match command {
                Command::ExecuteScript { .. } => {
                    Reply::Value(Err(stream_error("unknown assignment")))
                }
                Command::Evaluate { .. } => Reply::Text(Err(stream_error("unknown assignment"))),
                Command::Screenshot { .. } => Reply::Screenshot {
                    result: Err(stream_error("unknown assignment")),
                },
                Command::Render { .. } => Reply::Rgba {
                    result: Err(stream_error("unknown assignment")),
                },
                Command::DocumentGeneration { .. } => {
                    Reply::Generation(Err(stream_error("unknown assignment")))
                }
                Command::Dom { .. } => Reply::Dom(Err(stream_error("unknown assignment"))),
                Command::DocumentState { .. } => {
                    Reply::DocumentState(Err(stream_error("unknown assignment")))
                }
                Command::ScheduleState => {
                    Reply::ScheduleState(Err(stream_error("unknown assignment")))
                }
                Command::AddInitScript { .. }
                | Command::AddBinding { .. }
                | Command::RemoveInitScript { .. }
                | Command::SetViewport { .. }
                | Command::SetIdentity { .. }
                | Command::SetTimeZone { .. }
                | Command::ContentSize { .. }
                | Command::WaitForJs { .. }
                | Command::CancelWait { .. }
                | Command::WindowMessage(..)
                | Command::HistoryTraverse { .. }
                | Command::HistoryTraverseFrame { .. }
                | Command::HistoryEvicted { .. }
                | Command::SetHistory { .. }
                | Command::StopLoading { .. } => {
                    Reply::Unit(Err(stream_error("unknown assignment")))
                }
            };
            return out(Frame::Reply {
                id,
                body: RendererReply { assignment, reply },
            });
        };
        match handle_command(engine, command) {
            Handled::Reply(reply) => out(Frame::Reply {
                id,
                body: RendererReply { assignment, reply },
            }),
            Handled::Screenshot(png) => stream_screenshot(out, id, assignment, &png),
            Handled::Render(image) => stream_render(out, id, assignment, &image),
        }
    }

    fn assign_engine(&mut self, assignment: RendererAssignmentId) -> bool {
        if self.engines.contains_key(&assignment) {
            return true;
        }
        let assignment_services = Arc::new(HostServices::new(assignment, Arc::clone(&self.client)));
        self.engines.insert(
            assignment,
            Engine::in_group(
                &self.group,
                assignment_services,
                Arc::clone(&self.stop),
                Arc::clone(&self.wake),
                self.identity.clone(),
            ),
        );
        true
    }

    fn drain_pending_windows(&mut self) {
        for (assignment, engine) in self.group.take_pending_windows() {
            self.engines
                .entry(RendererAssignmentId::new(assignment))
                .or_insert(engine);
        }
    }

    fn queue_broadcast_message(
        &mut self,
        origin: &renderer::StorageKey,
        name: &str,
        payload: &str,
        source: Option<(RendererAssignmentId, u64)>,
    ) {
        for (assignment, engine) in &mut self.engines {
            let source_channel = source.and_then(|(source_assignment, channel)| {
                (source_assignment == *assignment).then_some(channel)
            });
            engine.receive_broadcast_message(origin, name, payload, source_channel);
        }
    }

    fn queue_storage_event(
        &mut self,
        event: &renderer::PendingStorageEvent,
        source: Option<(RendererAssignmentId, FrameId)>,
    ) {
        for (assignment, engine) in &mut self.engines {
            let mut event = event.clone();
            event.source = source.and_then(|(source_assignment, frame)| {
                (source_assignment == *assignment).then_some(frame)
            });
            engine.receive_storage_event(event);
        }
    }
}

fn reply_result(
    out: &mut impl FnMut(FromRenderer) -> bool,
    id: RequestId,
    (assignment, result): (RendererAssignmentId, Result<(), TabError>),
) -> bool {
    out(Frame::Reply {
        id,
        body: RendererReply {
            assignment,
            reply: Reply::Unit(result),
        },
    })
}

const DRAIN_SLICE: Duration = Duration::from_millis(50);

// https://html.spec.whatwg.org/multipage/webappapis.html#event-loop-processing-model — a renderer whose host queue is full waits for the host to drain it instead of dropping or disconnecting.
const EVENT_RETRY: Duration = Duration::from_millis(1);

struct ActiveResponse {
    assignment: RendererAssignmentId,
    frame: FrameId,
    bytes: usize,
}

#[derive(Default)]
struct ResponseStreams {
    active: HashMap<RequestId, ActiveResponse>,
    cancelled: HashSet<RequestId>,
    cancelled_order: VecDeque<RequestId>,
}

impl ResponseStreams {
    fn is_cancelled(&self, id: RequestId) -> bool {
        self.cancelled.contains(&id)
    }

    fn tombstone(&mut self, id: RequestId) {
        if self.cancelled.insert(id) {
            self.cancelled_order.push_back(id);
        }
        while self.cancelled.len() > MAX_CANCELLED_STREAMS {
            let Some(oldest) = self.cancelled_order.pop_front() else {
                break;
            };
            self.cancelled.remove(&oldest);
        }
    }

    fn start(
        &mut self,
        id: RequestId,
        response: &ResponseStart,
        engine: &mut Engine,
    ) -> Result<(), TabError> {
        if self.cancelled.contains(&id) {
            return Ok(());
        }
        if self.active.contains_key(&id) {
            return Err(stream_error("duplicate response start"));
        }
        engine.open_body(response.frame, &response.head, &response.tab)?;
        self.active.insert(
            id,
            ActiveResponse {
                assignment: response.assignment,
                frame: response.frame,
                bytes: 0,
            },
        );
        Ok(())
    }

    fn push(
        &mut self,
        id: RequestId,
        bytes: &[u8],
        engines: &mut HashMap<RendererAssignmentId, Engine>,
    ) -> Result<(), (RendererAssignmentId, TabError)> {
        if self.cancelled.contains(&id) {
            return Ok(());
        }
        let Some(response) = self.active.get_mut(&id) else {
            return Ok(());
        };
        response.bytes = response.bytes.saturating_add(bytes.len());
        if response.bytes > MAX_RESPONSE_BODY_BYTES {
            let assignment = response.assignment;
            let frame = response.frame;
            self.active.remove(&id);
            self.tombstone(id);
            if let Some(engine) = engines.get_mut(&assignment) {
                let _result = engine.abort_body(frame);
            }
            return Err((
                assignment,
                stream_error("streamed response exceeds body limit"),
            ));
        }
        let assignment = response.assignment;
        let frame = response.frame;
        let result = match engines.get_mut(&assignment) {
            Some(engine) => engine
                .write_body(frame, bytes)
                .map_err(|error| (assignment, error)),
            None => Err((assignment, stream_error("response assignment is gone"))),
        };
        if result.is_err() {
            self.active.remove(&id);
            self.tombstone(id);
            if let Some(engine) = engines.get_mut(&assignment) {
                let _result = engine.abort_body(frame);
            }
        }
        result
    }

    fn finish(
        &mut self,
        id: RequestId,
        engines: &mut HashMap<RendererAssignmentId, Engine>,
    ) -> (RendererAssignmentId, Result<(), TabError>) {
        let response = match self.take(id, "response end without start") {
            Ok(response) => response,
            Err((assignment, error)) => return (assignment, Err(error)),
        };
        let assignment = response.assignment;
        let result =
            engine_mut(engines, assignment).and_then(|engine| engine.end_body(response.frame));
        (assignment, result)
    }

    fn abort(
        &mut self,
        id: RequestId,
        failure: &str,
        engines: &mut HashMap<RendererAssignmentId, Engine>,
    ) -> (RendererAssignmentId, Result<(), TabError>) {
        let response = match self.take(id, "response error without start") {
            Ok(response) => response,
            Err((assignment, error)) => return (assignment, Err(error)),
        };
        if let Ok(engine) = engine_mut(engines, response.assignment) {
            let _ = engine.abort_body(response.frame);
        }
        (
            response.assignment,
            Err(stream_error(&format!(
                "streamed response failed: {failure}"
            ))),
        )
    }

    fn cancel(&mut self, id: RequestId, engines: &mut HashMap<RendererAssignmentId, Engine>) {
        if let Some(response) = self.active.remove(&id)
            && let Some(engine) = engines.get_mut(&response.assignment)
        {
            let _result = engine.abort_body(response.frame);
        }
        self.tombstone(id);
    }

    fn take(
        &mut self,
        id: RequestId,
        missing_start: &str,
    ) -> Result<ActiveResponse, (RendererAssignmentId, TabError)> {
        self.active
            .remove(&id)
            .ok_or_else(|| (RendererAssignmentId::new(0), stream_error(missing_start)))
    }

    fn release(
        &mut self,
        assignment: RendererAssignmentId,
        engines: &mut HashMap<RendererAssignmentId, Engine>,
    ) {
        let stale: Vec<_> = self
            .active
            .iter()
            .filter(|(_, response)| response.assignment == assignment)
            .map(|(&id, response)| (id, response.frame))
            .collect();
        for (id, frame) in stale {
            self.active.remove(&id);
            self.tombstone(id);
            if let Some(engine) = engines.get_mut(&assignment) {
                let _result = engine.abort_body(frame);
            }
        }
    }
}

fn engine_mut(
    engines: &mut HashMap<RendererAssignmentId, Engine>,
    assignment: RendererAssignmentId,
) -> Result<&mut Engine, TabError> {
    engines
        .get_mut(&assignment)
        .ok_or_else(|| stream_error("response assignment is gone"))
}

fn stream_error(message: &str) -> TabError {
    TabError::RendererUnavailable {
        message: message.to_owned(),
    }
}

fn handle_command(engine: &mut Engine, command: Command) -> Handled {
    match command {
        Command::ExecuteScript {
            frame,
            source,
            timeout_ms,
        } => {
            let timeout = timeout_ms.map(Duration::from_millis);
            let value = engine.execute_remote_in(frame, source.as_ref(), timeout);
            Handled::Reply(Reply::Value(value))
        }
        Command::Evaluate { frame, source } => {
            Handled::Reply(Reply::Text(engine.eval_in(frame, &source)))
        }
        Command::AddInitScript {
            id,
            source,
            run_immediately,
        } => {
            engine.add_init_script(id, &source, run_immediately);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        // https://chromedevtools.github.io/devtools-protocol/tot/Runtime/#method-addBinding
        Command::AddBinding {
            name,
            run_immediately,
        } => {
            engine.add_binding(&name, run_immediately);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::RemoveInitScript { id } => {
            engine.remove_init_script(id);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::SetViewport { frame, viewport } => {
            Handled::Reply(Reply::Unit(engine.set_viewport(frame, viewport)))
        }
        Command::SetIdentity { identity } => {
            engine.set_identity(*identity);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::SetTimeZone { time_zone } => {
            engine.set_time_zone(time_zone);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::ContentSize { frame } => {
            Handled::Reply(Reply::ContentSize(engine.content_size(frame)))
        }
        Command::DocumentState { frame } => {
            Handled::Reply(Reply::DocumentState(engine.document_state(frame)))
        }
        Command::ScheduleState => Handled::Reply(Reply::ScheduleState(Ok(engine.schedule_state()))),
        Command::Dom { frame, request } => {
            Handled::Reply(Reply::Dom(engine.dom(frame, &request).map(Box::new)))
        }
        Command::WaitForJs { id, frame, source } => {
            engine.add_js_waiter(id, frame, source);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::CancelWait { id } => {
            engine.cancel_js_waiter(id);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::Screenshot { frame, request } => screenshot(engine, frame, &request),
        Command::Render { frame, request } => render(engine, frame, &request),
        Command::DocumentGeneration { frame } => {
            Handled::Reply(Reply::Generation(engine.document_generation(frame)))
        }
        Command::WindowMessage(message) => {
            engine.receive_remote_window_message(message);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::HistoryTraverse { url, history } => {
            Handled::Reply(Reply::Unit(engine.traverse_history(&url, &history)))
        }
        Command::HistoryTraverseFrame {
            frame,
            entry,
            url,
            history,
            same_document,
            reload,
        } => Handled::Reply(Reply::Unit(engine.traverse_frame_history(
            frame,
            entry,
            &url,
            &history,
            same_document,
            reload,
        ))),
        Command::HistoryEvicted { entries } => {
            engine.evict_history_entries(&entries);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        Command::SetHistory { frame, history } => {
            engine.set_history(frame, &history);
            Handled::Reply(Reply::Unit(Ok(())))
        }
        // https://html.spec.whatwg.org/multipage/browsing-the-web.html#stop-document-loading
        Command::StopLoading { frame } => Handled::Reply(Reply::Unit(engine.stop_loading(frame))),
    }
}

fn screenshot(
    engine: &mut Engine,
    frame: FrameId,
    request: &renderer::ScreenshotRequest,
) -> Handled {
    match engine.screenshot_frame(frame, request) {
        Ok(png) => Handled::Screenshot(png),
        Err(error) => Handled::Reply(Reply::Screenshot { result: Err(error) }),
    }
}

fn render(engine: &mut Engine, frame: FrameId, request: &renderer::ScreenshotRequest) -> Handled {
    match engine.render_frame(frame, request) {
        Ok(image) => Handled::Render(image),
        Err(error) => Handled::Reply(Reply::Rgba { result: Err(error) }),
    }
}

fn stream_screenshot(
    out: &mut impl FnMut(FromRenderer) -> bool,
    id: RequestId,
    assignment: RendererAssignmentId,
    png: &[u8],
) -> bool {
    let Ok(len) = u32::try_from(png.len()) else {
        return out(Frame::Reply {
            id,
            body: RendererReply {
                assignment,
                reply: Reply::Screenshot {
                    result: Err(stream_error("screenshot exceeds the IPC length cap")),
                },
            },
        });
    };
    if !stream_payload(out, id, png) {
        return false;
    }
    out(Frame::Reply {
        id,
        body: RendererReply {
            assignment,
            reply: Reply::Screenshot { result: Ok(len) },
        },
    })
}

fn stream_render(
    out: &mut impl FnMut(FromRenderer) -> bool,
    id: RequestId,
    assignment: RendererAssignmentId,
    image: &renderer::RgbaImage,
) -> bool {
    if u32::try_from(image.data.len()).is_err() {
        return out(Frame::Reply {
            id,
            body: RendererReply {
                assignment,
                reply: Reply::Rgba {
                    result: Err(stream_error("rendered frame exceeds the IPC length cap")),
                },
            },
        });
    }
    if !stream_payload(out, id, &image.data) {
        return false;
    }
    out(Frame::Reply {
        id,
        body: RendererReply {
            assignment,
            reply: Reply::Rgba {
                result: Ok(crate::wire::RgbaSize {
                    width: image.width,
                    height: image.height,
                }),
            },
        },
    })
}

fn stream_payload(
    out: &mut impl FnMut(FromRenderer) -> bool,
    id: RequestId,
    payload: &[u8],
) -> bool {
    if payload.len() <= MAX_BODY_CHUNK_BYTES {
        return out(Frame::ResponseChunk {
            id,
            bytes: payload.to_vec(),
        });
    }
    for chunk in payload.chunks(MAX_BODY_CHUNK_BYTES) {
        if !out(Frame::ResponseChunk {
            id,
            bytes: chunk.to_vec(),
        }) {
            return false;
        }
    }
    true
}

fn publish(
    assignment: RendererAssignmentId,
    generation: u64,
    engine: &mut Engine,
    out: &mut impl FnMut(FromRenderer) -> bool,
    outbox_has_room: bool,
) -> bool {
    let settled = engine.settle_js_waiters();
    if outbox_has_room {
        let Ok(events) = engine.take_renderer_events() else {
            return false;
        };
        if !events.is_empty()
            && !out(Frame::Notify(RendererNotice::Events {
                assignment,
                generation,
                events,
            }))
        {
            return false;
        }
    }
    for id in settled {
        if !out(Frame::Notify(RendererNotice::WaiterSettled {
            assignment,
            id,
        })) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::{RemoteValue, ResponseHead, ScriptSource, TabState};
    use url::Url;

    struct NullHost;

    impl HostClient for NullHost {
        fn call(
            &self,
            _assignment: RendererAssignmentId,
            _call: ServiceCall,
        ) -> Option<ServiceReply> {
            None
        }

        fn start_dial(
            &self,
            _assignment: RendererAssignmentId,
            _request: DialRequest,
            completion: DialCompletion,
        ) -> DialCancellation {
            completion(Err(renderer::DialFailure::Connect));
            Box::new(|| {})
        }
    }

    fn session() -> Session {
        Session::new(
            Arc::new(Stop::new()),
            Arc::new(Notify::new()),
            Arc::new(NullHost),
        )
    }

    fn assign(session: &mut Session, id: u64, out: &mut impl FnMut(FromRenderer) -> bool) {
        let assignment = RendererAssignmentId::new(id);
        assert!(session.handle(Some(Frame::Notify(HostNotice::Assign { assignment })), out));
    }

    fn mount(
        session: &mut Session,
        request: u64,
        assignment: RendererAssignmentId,
        url: &str,
        body: &str,
        out: &mut impl FnMut(FromRenderer) -> bool,
    ) {
        let id = RequestId::new(request);
        let response = ResponseStart {
            assignment,
            frame: FrameId::MAIN,
            generation: 0,
            head: ResponseHead::local(
                Url::parse(url).expect("URL"),
                Some("text/html".to_owned()),
                None,
            ),
            tab: TabState::default(),
        };
        assert!(session.handle(
            Some(Frame::Call {
                id,
                body: RendererCall::Response {
                    response: Box::new(response),
                },
            }),
            out,
        ));
        assert!(session.handle(
            Some(Frame::RequestChunk {
                id,
                bytes: body.as_bytes().to_vec(),
            }),
            out,
        ));
        assert!(session.handle(Some(Frame::RequestEnd { id, error: None }), out,));
    }

    fn pump_until_idle(session: &mut Session, out: &mut impl FnMut(FromRenderer) -> bool) {
        loop {
            let pumped = session.pump(Instant::now(), out, true);
            assert!(!pumped.failed, "the in-memory sink never fails");
            if !pumped.ran {
                return;
            }
        }
    }

    fn execute(
        session: &mut Session,
        request: u64,
        assignment: RendererAssignmentId,
        source: &str,
        out: &mut impl FnMut(FromRenderer) -> bool,
    ) {
        assert!(session.handle(
            Some(Frame::Call {
                id: RequestId::new(request),
                body: RendererCall::Command {
                    assignment,
                    command: Command::ExecuteScript {
                        frame: FrameId::MAIN,
                        source: ScriptSource::Page(source.to_owned()),
                        timeout_ms: None,
                    },
                },
            }),
            out,
        ));
    }

    fn assert_string_reply(out: &[FromRenderer], request: u64, expected: &str) {
        let reply = out
            .iter()
            .find_map(|message| match message {
                Frame::Reply { id, body } if id.get() == request => Some(&body.reply),
                Frame::Call { .. }
                | Frame::Reply { .. }
                | Frame::Notify(_)
                | Frame::RequestChunk { .. }
                | Frame::RequestEnd { .. }
                | Frame::ResponseChunk { .. }
                | Frame::Cancel { .. } => None,
            })
            .expect("reply");
        match reply {
            Reply::Value(Ok(RemoteValue::String(actual))) => assert_eq!(actual, expected),
            other => panic!("unexpected reply: {other:?}"),
        }
    }

    #[test]
    fn a_session_steps_engines_without_tokio() {
        let mut session = session();
        let assignment = RendererAssignmentId::new(1);
        let mut out = Vec::new();
        let mut sink = |message| {
            out.push(message);
            true
        };
        assign(&mut session, 1, &mut sink);
        mount(
            &mut session,
            1,
            assignment,
            "https://example.test/page",
            "<!doctype html><script>setTimeout(() => { document.title = 'stepped'; }, 0);</script>",
            &mut sink,
        );
        pump_until_idle(&mut session, &mut sink);
        execute(&mut session, 2, assignment, "document.title", &mut sink);
        drop(sink);
        assert_string_reply(&out, 2, "stepped");
    }

    #[test]
    fn leftover_chunks_after_cancel_are_ignored() {
        let mut streams = ResponseStreams::default();
        let mut engines = HashMap::new();
        let id = RequestId::new(1);
        streams.cancel(id, &mut engines);
        assert!(streams.push(id, b"leftover", &mut engines).is_ok());
        assert!(streams.is_cancelled(id));
    }

    #[test]
    fn cancel_before_start_ignores_later_chunks() {
        let mut streams = ResponseStreams::default();
        let mut engines = HashMap::new();
        let id = RequestId::new(7);
        streams.cancel(id, &mut engines);
        assert!(streams.push(id, b"early", &mut engines).is_ok());
    }
}
