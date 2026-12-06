use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use rquickjs::{Ctx, Function, Persistent, Result};

use super::JsRealm;

// https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#animation-frames
#[derive(Default)]
pub(crate) struct AnimationFrames {
    callbacks: BTreeMap<u64, Persistent<Function<'static>>>,
    next_handle: u64,
}

impl AnimationFrames {
    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-requestanimationframe
    fn request<'js>(&mut self, ctx: &Ctx<'js>, callback: Function<'js>) -> u64 {
        self.next_handle += 1;
        let handle = self.next_handle;
        self.callbacks
            .insert(handle, Persistent::save(ctx, callback));
        handle
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-cancelanimationframe
    fn cancel(&mut self, handle: u64) {
        self.callbacks.remove(&handle);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.callbacks.is_empty()
    }

    pub(crate) fn pending(&self) -> usize {
        self.callbacks.len()
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    fn handles(&self) -> Vec<u64> {
        self.callbacks.keys().copied().collect()
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    fn remove(&mut self, handle: u64) -> Option<Persistent<Function<'static>>> {
        self.callbacks.remove(&handle)
    }
}

impl JsRealm {
    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-requestanimationframe
    pub(crate) fn install_animation_frame_host_functions<'js>(
        ctx: &Ctx<'js>,
        frames: &Rc<RefCell<AnimationFrames>>,
    ) -> Result<()> {
        let request = Rc::clone(frames);
        super::bridge::object(ctx)?.set(
            "__tbRequestAnimationFrame",
            rquickjs::function::Func::from(move |ctx: Ctx<'js>, callback: Function<'js>| -> u64 {
                request.borrow_mut().request(&ctx, callback)
            }),
        )?;
        let cancel = Rc::clone(frames);
        super::bridge::object(ctx)?.set(
            "__tbCancelAnimationFrame",
            rquickjs::function::Func::from(move |handle: u64| {
                cancel.borrow_mut().cancel(handle);
            }),
        )?;
        let pending = Rc::clone(frames);
        super::bridge::object(ctx)?.set(
            "__tbPendingFrameCallbacks",
            rquickjs::function::Func::from(move || pending.borrow().pending()),
        )?;
        Ok(())
    }

    pub(crate) fn has_pending_animation_frames(&self) -> bool {
        !self.animation_frames.borrow().is_empty()
    }

    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    pub(crate) fn run_animation_frame_callbacks(
        &self,
        timestamp: f64,
    ) -> std::result::Result<(), super::JsError> {
        if self.animation_frames.borrow().is_empty() {
            return Ok(());
        }
        self.with_budget(None, super::MicrotaskCheckpoint::Perform, || {
            self.context.with(|ctx| {
                let handles = self.animation_frames.borrow().handles();
                for handle in handles {
                    let Some(callback) = self.animation_frames.borrow_mut().remove(handle) else {
                        continue;
                    };
                    let callback = callback.restore(&ctx)?;
                    // https://html.spec.whatwg.org/multipage/webappapis.html#report-the-exception
                    if let Err(error) = callback.call::<_, ()>((timestamp,)) {
                        if !error.is_exception() {
                            return Err(error.into());
                        }
                        super::report_script_error(&ctx, &error, 0, "");
                    }
                }
                Ok(())
            })
        })
    }
}
