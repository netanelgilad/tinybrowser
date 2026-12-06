use std::time::{Duration, Instant};

use crate::protocol::FrameId;

use super::Engine;

// https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity — UA-defined: the 60 Hz cadence the spec names as its example.
pub(crate) const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

impl Engine {
    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering
    #[must_use]
    pub(crate) fn rendering_needed(&self) -> bool {
        self.frames
            .values()
            .any(crate::document::Document::rendering_needed)
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity
    #[must_use]
    pub(crate) fn frame_deadline(&self) -> Option<Instant> {
        self.rendering_needed()
            .then(|| self.last_rendering + FRAME_INTERVAL)
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity
    #[must_use]
    pub(crate) fn rendering_due(&self, now: Instant) -> bool {
        self.rendering_needed() && now >= self.last_rendering + FRAME_INTERVAL
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering
    pub(crate) fn update_rendering_if_due(&mut self) {
        if self.rendering_due(self.runtime.now()) {
            self.update_rendering();
        }
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering
    pub(crate) fn update_rendering(&mut self) {
        let now = self.runtime.now();
        self.last_rendering = now;
        // https://drafts.csswg.org/web-animations-1/#update-animations-and-send-events
        self.runtime.advance_rendering_time(now);
        let documents = self.rendering_documents();
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.run_resize_steps();
            }
        }
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.run_scroll_steps();
            }
        }
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.evaluate_media_queries();
            }
        }
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.update_animations_and_send_events();
            }
        }
        // https://html.spec.whatwg.org/multipage/fullscreen.html#run-the-fullscreen-steps — no fullscreen element is exposed by this engine.
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.run_animation_frame_callbacks();
            }
        }
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.gather_and_broadcast_active_resize_observations();
            }
        }
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.run_update_intersection_observations();
            }
        }
        // https://w3c.github.io/paint-timing/#mark-paint-timing — no paint timing entry type is exposed by this engine.
        for frame in &documents {
            if let Some(document) = self.frames.get_mut(frame) {
                document.adopt_js_work();
            }
        }
        self.reconcile_frames();
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering — documents are ordered with a container before its children and siblings in the tree order of their containers.
    fn rendering_documents(&self) -> Vec<FrameId> {
        let mut ordered: Vec<(Vec<usize>, FrameId)> = self
            .frames
            .keys()
            .map(|frame| (self.document_position(*frame), *frame))
            .collect();
        ordered.sort();
        ordered.into_iter().map(|(_, frame)| frame).collect()
    }

    fn document_position(&self, frame: FrameId) -> Vec<usize> {
        let mut position = Vec::new();
        let mut current = frame;
        loop {
            let (parent, container) = {
                let tree = self.runtime.shared.lock();
                (tree.tree.parent(current), tree.tree.container(current))
            };
            let (Some(parent), Some(container)) = (parent, container) else {
                break;
            };
            let index = self.container_index(parent, container);
            position.push(index);
            current = parent;
        }
        position.reverse();
        position
    }

    fn container_index(&self, parent: FrameId, container: crate::dom::tree::NodeId) -> usize {
        let Some(document) = self.frames.get(&parent) else {
            return 0;
        };
        let world = document.world();
        let world = world.borrow();
        let Some(parsed) = world.document(container) else {
            return 0;
        };
        let base = &parsed.document.base;
        let Some(node) = base.get_node(container.node) else {
            return 0;
        };
        let Some(parent_node) = node.parent.and_then(|parent| base.get_node(parent)) else {
            return 0;
        };
        parent_node
            .children
            .iter()
            .position(|child| *child == container.node)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::{Engine, FRAME_INTERVAL};
    use crate::protocol::{FrameId, Mount, ResponseHead, TabState};
    use crate::test_services::{ManualClock, NullServices};
    use std::sync::Arc;
    use std::time::Duration;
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

    fn mount(engine: &mut Engine, body: &str) {
        engine
            .mount_frame(
                FrameId::MAIN,
                &Mount {
                    head: ResponseHead::local(
                        Url::parse("https://example.test/").expect("URL"),
                        Some("text/html".to_owned()),
                        None,
                    ),
                    tab: TabState::default(),
                    body: body.as_bytes().to_vec(),
                },
            )
            .expect("mount");
    }

    fn eval(engine: &mut Engine, source: &str) -> String {
        engine.eval_in(FrameId::MAIN, source).expect("evaluate")
    }

    fn document_changes(engine: &Engine) -> bool {
        let document = engine.frames.get(&FrameId::MAIN).expect("main frame");
        let world = document.world();
        let world = world.borrow();
        world
            .main_document()
            .expect("main document")
            .document
            .base
            .has_changes()
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering — "update animations and send events" comes before "run the animation frame callbacks", so a style change a callback makes is laid out by the next frame, not this one.
    #[test]
    fn an_animation_frame_callback_style_change_waits_for_the_next_frame() {
        let (mut engine, clock) = clocked_engine();
        mount(&mut engine, "<!doctype html><div id=box></div>");
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "requestAnimationFrame(() => { document.getElementById('box').style.width = '50px'; })",
        );
        clock.advance_ms(20);
        engine.update_rendering();
        assert!(
            document_changes(&engine),
            "the animation update lays the frame out before the callbacks run, so a callback's style change must be left dirty for the next frame"
        );
        clock.advance_ms(20);
        engine.update_rendering();
        assert!(
            !document_changes(&engine),
            "the next frame's layout consumes the callback's style change"
        );
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks — the map is snapshotted, so a callback requested during a run is not called until the next rendering opportunity.
    #[test]
    fn a_callback_requested_inside_a_callback_runs_next_frame() {
        let (mut engine, clock) = clocked_engine();
        mount(&mut engine, "<!doctype html><p>nested</p>");
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "window.stamps = [];\
             requestAnimationFrame(function first(time) {\
               stamps.push(time);\
               requestAnimationFrame(function second(later) { stamps.push(later); });\
             })",
        );
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "String(stamps.length)"),
            "1",
            "a callback added during the run must wait for the next frame"
        );
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "String(stamps.length)"),
            "2",
            "the nested callback runs on the next frame"
        );
        assert_eq!(
            eval(&mut engine, "String(stamps[1] > stamps[0])"),
            "true",
            "the next frame runs later than the frame that requested it"
        );
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-cancelanimationframe — a handle stays live until its callback runs, so cancelling a later callback from an earlier one in the same frame skips it.
    #[test]
    fn cancelling_a_later_callback_during_a_frame_skips_it() {
        let (mut engine, clock) = clocked_engine();
        mount(&mut engine, "<!doctype html><p>cancel</p>");
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "window.order = [];\
             window.later = 0;\
             requestAnimationFrame(() => { order.push('first'); cancelAnimationFrame(later); });\
             later = requestAnimationFrame(() => { order.push('second'); })",
        );
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert_eq!(eval(&mut engine, "order.join()"), "first");
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks — every callback in one frame receives the same timestamp, sampled once when the frame starts.
    #[test]
    fn every_callback_in_a_frame_receives_one_timestamp() {
        let mut engine = engine();
        mount(&mut engine, "<!doctype html><p>timestamp</p>");
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "window.stamps = [];\
             requestAnimationFrame(time => {\
               stamps.push(time);\
               const until = Date.now() + 25;\
               while (Date.now() < until) {}\
             });\
             requestAnimationFrame(time => stamps.push(time))",
        );
        std::thread::sleep(Duration::from_millis(20));
        let _ = engine.drain_ready();
        assert_eq!(
            eval(&mut engine, "String(stamps.length)"),
            "2",
            "both callbacks run in one frame"
        );
        assert_eq!(
            eval(&mut engine, "String(stamps[0] === stamps[1])"),
            "true",
            "the timestamp is sampled once per frame, so a slow first callback cannot desynchronize the second (per-callback performance.now() would)"
        );
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering — "gather/broadcast active resize observations" and "run the update intersection observations steps" come after "run the animation frame callbacks".
    #[test]
    fn intersection_observations_run_after_animation_frame_callbacks() {
        let (mut engine, clock) = clocked_engine();
        mount(
            &mut engine,
            "<!doctype html><div id=target style='width:10px;height:10px'></div>",
        );
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "window.order = [];\
             const observer = new IntersectionObserver(() => order.push('intersection'));\
             observer.observe(document.getElementById('target'));\
             requestAnimationFrame(() => order.push('frame'))",
        );
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert_eq!(eval(&mut engine, "order.join()"), "frame,intersection");
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#rendering-opportunity — a page with no callbacks, no animations, no observers, and a clean layout gets no frame deadline.
    #[test]
    fn an_idle_document_asks_for_no_rendering_step() {
        let (mut engine, clock) = clocked_engine();
        mount(&mut engine, "<!doctype html><p>idle</p>");
        let _ = engine.drain_ready();
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert!(
            !engine.rendering_needed(),
            "an idle page must not report rendering work"
        );
        assert_eq!(
            engine.frame_deadline(),
            None,
            "an idle page must not schedule a frame"
        );
        assert!(
            !engine.has_ready_work(),
            "an idle page must let the event loop sleep"
        );
        assert_eq!(
            FRAME_INTERVAL,
            Duration::from_micros(16_667),
            "the rendering opportunity is the UA-defined 60 Hz cadence"
        );
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks — child frames share the event loop, so the engine's frame runs their callbacks too.
    #[test]
    fn a_child_frames_animation_frame_callback_runs_in_the_same_event_loop() {
        let (mut engine, clock) = clocked_engine();
        mount(&mut engine, "<!doctype html><iframe id=f></iframe>");
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "window.got = 'none';\
             window.addEventListener('message', event => { window.got = String(event.data); });",
        );
        let _ = engine.drain_ready();
        eval(
            &mut engine,
            "const doc = document.getElementById('f').contentDocument;\
             doc.open();\
             doc.write('<!doctype html><script>requestAnimationFrame(t => parent.postMessage(\"raf\", \"*\"))<\\/script>');\
             doc.close();",
        );
        let _ = engine.drain_ready();
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        clock.advance_ms(20);
        let _ = engine.drain_ready();
        assert_eq!(eval(&mut engine, "window.got"), "raf");
    }
}
