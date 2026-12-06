use super::Document;

impl Document {
    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering — the page has no visible work, so the event loop must not wake it for a rendering opportunity.
    pub(crate) fn rendering_needed(&self) -> bool {
        self.resize_pending
            || self.observations_pending.get()
            || self.animation_frames_pending()
            || self.scroll_animation_active()
            || self.css_animation_active()
            || self.scroll_events_pending()
            || self.layout_changes_pending()
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    fn animation_frames_pending(&self) -> bool {
        self.js
            .as_ref()
            .is_some_and(crate::js::JsRealm::has_pending_animation_frames)
            || self
                .isolated_js
                .values()
                .any(|(_, js)| js.has_pending_animation_frames())
    }

    // https://drafts.csswg.org/cssom-view/#run-the-scroll-steps
    fn scroll_events_pending(&self) -> bool {
        let world = self.world.borrow();
        world
            .main_document()
            .is_some_and(|parsed| parsed.document.base.has_pending_scroll_events())
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering
    fn layout_changes_pending(&self) -> bool {
        let world = self.world.borrow();
        world
            .main_document()
            .is_some_and(|parsed| parsed.document.base.has_changes())
    }

    // https://drafts.csswg.org/cssom-view/#run-the-resize-steps
    pub(crate) fn run_resize_steps(&mut self) {
        if self.resize_pending {
            self.resize_pending = false;
            self.fire_js(crate::js::JsRealm::fire_resize);
        }
        self.fire_js(crate::js::JsRealm::report_visual_viewport_changes);
    }

    // https://drafts.csswg.org/cssom-view/#run-the-scroll-steps
    pub(crate) fn run_scroll_steps(&mut self) {
        let events = {
            let world = self.world.borrow();
            match world.main_document_mut() {
                Some(mut parsed) => parsed.document.base.take_pending_scroll_events(),
                None => Vec::new(),
            }
        };
        if events.is_empty() {
            return;
        }
        self.fire_js(|js| js.fire_scroll_events(&events));
    }

    // https://drafts.csswg.org/cssom-view/#evaluate-media-queries-and-report-changes
    pub(crate) fn evaluate_media_queries(&mut self) {
        self.fire_js(crate::js::JsRealm::report_media_changes);
    }

    // https://drafts.csswg.org/web-animations-1/#update-animations-and-send-events
    pub(crate) fn update_animations_and_send_events(&mut self) {
        let _passes = self.settle_layout();
        self.adopt_animation_events();
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    pub(crate) fn run_animation_frame_callbacks(&mut self) {
        let timestamp = self.performance_now();
        self.fire_js(|js| js.run_animation_frame_callbacks(timestamp));
        self.for_each_isolated_realm(|js| js.run_animation_frame_callbacks(timestamp));
    }

    // https://drafts.csswg.org/resize-observer/#html-event-loop
    pub(crate) fn gather_and_broadcast_active_resize_observations(&mut self) {
        self.observations_pending.set(false);
        self.fire_js(crate::js::JsRealm::broadcast_resize_observations);
        self.for_each_isolated_realm(crate::js::JsRealm::broadcast_resize_observations);
    }

    // https://w3c.github.io/IntersectionObserver/#run-the-update-intersection-observations-steps
    pub(crate) fn run_update_intersection_observations(&mut self) {
        let timestamp = self.performance_now();
        self.fire_js(|js| js.update_intersection_observations(timestamp));
        self.for_each_isolated_realm(|js| js.update_intersection_observations(timestamp));
    }

    // https://html.spec.whatwg.org/multipage/webappapis.html#update-the-rendering — a rendering update runs the same steps for every realm of the document.
    fn for_each_isolated_realm(
        &mut self,
        operation: impl Fn(&crate::js::JsRealm) -> Result<(), crate::js::JsError>,
    ) {
        let realms: Vec<crate::task_queue::RealmId> = self.isolated_js.keys().copied().collect();
        for realm in realms {
            self.fire_realm(realm, &operation);
        }
    }
}
