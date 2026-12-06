use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::engine::Engine;
use crate::js::Stop;
use crate::{BrowserServices, FrameId, Mount, RemoteValue, RendererEvent, TabError};

pub struct EmbeddedRenderer {
    engine: Engine,
    stop: Arc<Stop>,
    ready_queued: bool,
}

impl EmbeddedRenderer {
    #[must_use]
    pub fn new(host: Arc<dyn BrowserServices>, identity: net::ValidIdentity) -> Self {
        Self::with_fonts(host, identity, &crate::Fonts::default())
    }

    #[must_use]
    pub fn with_fonts(
        host: Arc<dyn BrowserServices>,
        identity: net::ValidIdentity,
        fonts: &crate::Fonts,
    ) -> Self {
        let stop = Arc::new(Stop::new());
        let mut engine = Engine::with_fonts(
            host,
            Arc::clone(&stop),
            Arc::new(Notify::new()),
            identity,
            fonts,
        );
        engine.use_standalone_history();
        Self {
            engine,
            stop,
            ready_queued: false,
        }
    }

    pub fn mount(&mut self, mount: &Mount) -> Result<(), TabError> {
        self.mount_bounded(mount, crate::TURN_SCRIPT_BUDGET)
    }

    pub fn mount_bounded(&mut self, mount: &Mount, budget: Duration) -> Result<(), TabError> {
        self.engine.mount_frame(FrameId::MAIN, mount)?;
        let _yielded = self.drain_until(std::time::Instant::now() + budget);
        Ok(())
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity
    fn pump_rendering(&mut self) {
        self.engine.update_rendering_if_due();
    }

    pub fn eval(&mut self, source: &str) -> Result<String, TabError> {
        self.pump_rendering();
        self.engine.eval_in(FrameId::MAIN, source)
    }

    pub fn execute(
        &mut self,
        source: &str,
        timeout: Option<Duration>,
    ) -> Result<RemoteValue, TabError> {
        self.pump_rendering();
        self.engine
            .execute_remote_in(FrameId::MAIN, crate::ScriptSource::Page(source), timeout)
    }

    pub fn execute_browser(
        &mut self,
        source: &str,
        timeout: Option<Duration>,
    ) -> Result<RemoteValue, TabError> {
        self.pump_rendering();
        self.engine
            .execute_remote_in(FrameId::MAIN, crate::ScriptSource::Browser(source), timeout)
    }

    pub fn eval_in(&mut self, frame: FrameId, source: &str) -> Result<String, TabError> {
        self.pump_rendering();
        self.engine.eval_in(frame, source)
    }

    pub fn execute_in(
        &mut self,
        frame: FrameId,
        source: &str,
        timeout: Option<Duration>,
    ) -> Result<RemoteValue, TabError> {
        self.pump_rendering();
        self.engine
            .execute_remote_in(frame, crate::ScriptSource::Page(source), timeout)
    }

    pub fn execute_browser_in(
        &mut self,
        frame: FrameId,
        source: &str,
        timeout: Option<Duration>,
    ) -> Result<RemoteValue, TabError> {
        self.pump_rendering();
        self.engine
            .execute_remote_in(frame, crate::ScriptSource::Browser(source), timeout)
    }

    pub fn content_size(&mut self, frame: FrameId) -> Result<(f32, f32), TabError> {
        self.engine.content_size(frame)
    }

    pub fn document_state(&self, frame: FrameId) -> Result<crate::DocumentLoadState, TabError> {
        self.engine.document_state(frame)
    }

    pub fn document_generation(&self, frame: FrameId) -> Result<u64, TabError> {
        self.engine.document_generation(frame)
    }

    #[must_use]
    pub fn frame_ids(&self) -> Vec<FrameId> {
        self.engine.frame_ids()
    }

    pub fn dom(
        &mut self,
        frame: FrameId,
        request: &crate::DomRequest,
    ) -> Result<crate::DomReply, TabError> {
        self.engine.dom(frame, request)
    }

    pub fn screenshot_in(
        &mut self,
        frame: FrameId,
        request: &crate::ScreenshotRequest,
    ) -> Result<Vec<u8>, TabError> {
        self.engine.screenshot_frame(frame, request)
    }

    pub fn render_in(
        &mut self,
        frame: FrameId,
        request: &crate::ScreenshotRequest,
    ) -> Result<crate::RgbaImage, TabError> {
        self.engine.render_frame(frame, request)
    }

    pub fn stop_loading(&mut self, frame: FrameId) -> Result<(), TabError> {
        self.engine.stop_loading(frame)
    }

    pub fn screenshot(&mut self, request: &crate::ScreenshotRequest) -> Result<Vec<u8>, TabError> {
        self.engine.screenshot_frame(FrameId::MAIN, request)
    }

    pub fn render(
        &mut self,
        request: &crate::ScreenshotRequest,
    ) -> Result<crate::RgbaImage, TabError> {
        self.engine.render_frame(FrameId::MAIN, request)
    }

    pub fn set_viewport(&mut self, viewport: crate::Viewport) -> Result<(), TabError> {
        self.engine.set_viewport(FrameId::MAIN, viewport)
    }

    pub fn set_identity(&mut self, identity: net::ValidIdentity) {
        self.engine.set_identity(identity);
    }

    pub fn add_binding(&mut self, name: &str) {
        self.engine.add_binding(name, true);
    }

    pub fn receive_remote_window_message(&mut self, message: crate::protocol::PostedMessage) {
        self.engine.receive_remote_window_message(message);
    }

    pub fn receive_broadcast_message(
        &mut self,
        origin: &crate::StorageKey,
        name: &str,
        payload: &str,
        source_channel: Option<u64>,
    ) {
        self.engine
            .receive_broadcast_message(origin, name, payload, source_channel);
    }

    pub fn receive_storage_event(&mut self, event: crate::PendingStorageEvent) {
        self.engine.receive_storage_event(event);
    }

    #[must_use]
    pub fn drain_ready(&mut self) -> bool {
        self.drain_until(std::time::Instant::now() + crate::TURN_SCRIPT_BUDGET)
    }

    #[must_use]
    pub fn drain_until(&mut self, deadline: std::time::Instant) -> bool {
        let yielded = self.engine.drain_ready_until(deadline);
        self.ready_queued = yielded;
        yielded
    }

    pub fn take_events(&mut self) -> Result<Vec<(FrameId, RendererEvent)>, TabError> {
        self.engine.take_events()
    }

    #[must_use]
    pub fn has_pending_dials(&self) -> bool {
        self.engine.has_pending_dials()
    }

    #[must_use]
    pub fn has_active_workers(&self) -> bool {
        self.engine.has_active_workers()
    }

    #[must_use]
    pub fn time_until_deadline(&self) -> Option<Duration> {
        if self.ready_queued || self.engine.has_ready_work() {
            return Some(Duration::ZERO);
        }
        self.engine
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(self.engine.now()))
    }

    #[cfg(test)]
    pub(crate) fn mount_for_test(&mut self, mount: &Mount) -> Result<(), TabError> {
        self.engine.mount_frame(FrameId::MAIN, mount)
    }

    #[cfg(test)]
    pub(crate) fn drain_for(&mut self, budget: Duration) -> bool {
        self.drain_until(std::time::Instant::now() + budget)
    }
}

impl Drop for EmbeddedRenderer {
    fn drop(&mut self) {
        self.stop.request();
        self.engine.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::EmbeddedRenderer;
    use crate::protocol::{Mount, ResponseHead, ScriptFailure, TabError, TabState};
    use crate::test_services::NullServices;
    use std::sync::Arc;
    use std::time::Duration;

    fn renderer() -> EmbeddedRenderer {
        let services: Arc<dyn crate::BrowserServices> = Arc::new(NullServices::default());
        let mut renderer = EmbeddedRenderer::new(services, net::ValidIdentity::default());
        renderer
            .mount_for_test(&Mount {
                head: ResponseHead::local(
                    "https://example.test/".parse().expect("URL"),
                    Some("text/html".into()),
                    None,
                ),
                tab: TabState::default(),
                body: b"<!doctype html><title>timeout</title>".to_vec(),
            })
            .expect("mount");
        renderer
    }

    #[test]
    fn execute_interrupts_a_busy_loop_at_its_budget() {
        let mut renderer = renderer();
        let result = renderer.execute("while (true) {}", Some(Duration::from_millis(50)));
        assert!(
            matches!(&result, Err(TabError::Script(ScriptFailure::Interrupted))),
            "expected Interrupted, got {result:?}"
        );
    }

    #[test]
    fn execute_accepts_a_timeout_past_instant_range() {
        let mut renderer = renderer();
        let result = renderer.execute("1 + 1", Some(Duration::from_millis(u64::MAX)));
        assert_eq!(result, Ok(crate::RemoteValue::Number(2.0)));
    }

    #[test]
    fn eval_samples_running_css_animations() {
        let services: Arc<dyn crate::BrowserServices> = Arc::new(NullServices::default());
        let mut renderer = EmbeddedRenderer::new(services, net::ValidIdentity::default());
        renderer
            .mount_for_test(&Mount {
                head: ResponseHead::local(
                    "https://example.test/animations".parse().expect("URL"),
                    Some("text/html".into()),
                    None,
                ),
                tab: TabState::default(),
                body: b"<!doctype html><style>\
                    @keyframes fade { from { opacity: 1 } to { opacity: 0 } }\
                    #a { animation: fade 60ms linear forwards }\
                    </style><div id=a></div><script>\
                    window.__log = [];\
                    const a = document.getElementById('a');\
                    a.addEventListener('animationstart', () => __log.push('animationstart'));\
                    a.addEventListener('animationend', () => __log.push('animationend'));\
                    </script>"
                    .to_vec(),
            })
            .expect("mount");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            renderer
                .eval("getComputedStyle(document.getElementById('a')).opacity")
                .expect("opacity"),
            "0"
        );
        let before = renderer.eval("__log.join(',')").expect("log");
        assert!(
            !before.contains("animationend"),
            "event before a pump: {before}"
        );
        renderer.drain_for(Duration::from_millis(10));
        let after = renderer.eval("__log.join(',')").expect("log");
        assert!(after.contains("animationstart"), "missing start: {after}");
        assert!(after.contains("animationend"), "missing end: {after}");
    }

    // https://drafts.csswg.org/css-animations-1/#interface-animationevent
    // https://drafts.csswg.org/css-transitions-1/#interface-transitionevent
    #[test]
    fn css_animation_events_use_their_interface_prototype() {
        let services: Arc<dyn crate::BrowserServices> = Arc::new(NullServices::default());
        let mut renderer = EmbeddedRenderer::new(services, net::ValidIdentity::default());
        renderer
            .mount_for_test(&Mount {
                head: ResponseHead::local(
                    "https://example.test/event-interfaces"
                        .parse()
                        .expect("URL"),
                    Some("text/html".into()),
                    None,
                ),
                tab: TabState::default(),
                body: b"<!doctype html><style>\
                    @keyframes fade { from { opacity: 1 } to { opacity: 0 } }\
                    #a { animation: fade 60ms linear forwards }\
                    #b { opacity: 1; transition: opacity 60ms linear }\
                    </style><div id=a></div><div id=b></div><script>\
                    window.__events = [];\
                    const record = name => event => __events.push(name + ':' + (\
                        event instanceof AnimationEvent ? 'AnimationEvent' :\
                        event instanceof TransitionEvent ? 'TransitionEvent' :\
                        event.constructor.name));\
                    const a = document.getElementById('a');\
                    const b = document.getElementById('b');\
                    a.addEventListener('animationstart', record('animationstart'));\
                    b.addEventListener('transitionrun', record('transitionrun'));\
                    getComputedStyle(b).opacity;\
                    b.style.opacity = '0';\
                    </script>"
                    .to_vec(),
            })
            .expect("mount");
        std::thread::sleep(Duration::from_millis(150));
        renderer.drain_for(Duration::from_millis(50));
        let events = renderer.eval("__events.join(',')").expect("events");
        assert!(
            events.contains("animationstart:AnimationEvent"),
            "animation event interface: {events}"
        );
        assert!(
            events.contains("transitionrun:TransitionEvent"),
            "transition event interface: {events}"
        );
    }
}
