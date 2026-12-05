use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use rt::JoinHandle;
use tokio::sync::watch;

use crate::exchange::{Receiver, Sender};
use crate::prompt::PromptHandler;
use crate::renderer_session::SyncServiceHost;
use crate::wire::{FromRenderer, ToRenderer};

pub(crate) const FRAME_CAPACITY: usize = 256;

pub struct RendererLink {
    pub(crate) to_renderer: Sender<ToRenderer>,
    pub(crate) from_renderer: Receiver<FromRenderer>,
    pub(crate) broken: watch::Receiver<bool>,
    pub(crate) tasks: Vec<JoinHandle<()>>,
    pub(crate) services: Option<tokio::sync::oneshot::Sender<Arc<dyn SyncServiceHost>>>,
}

pub trait RendererCarrier: Send + Sync + 'static {
    fn renderer_limit(&self) -> usize;

    // https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html#simple-dialogs
    fn prompt_handler(&self) -> Option<Arc<PromptHandler>> {
        None
    }

    fn spawn(
        &self,
        kill: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = io::Result<RendererLink>> + Send + '_>>;
}
