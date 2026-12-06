use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::mpsc;

use crate::actor::TabId;
use crate::context::PartitionServices;
use crate::link::{RendererHandle, ResponseWriter};
use crate::network::TabNetworkHandle;
use crate::site::Site;
use crate::wire::{Command as RendererCommand, RendererAssignmentId, Reply};
use renderer::{FrameId, Mount, RendererEvent, TabError};

const EVENT_SUBSCRIBER_CAPACITY: usize = 4096;

#[derive(Clone, Debug)]
pub(crate) enum RendererWake {
    Events(u64, Vec<(FrameId, RendererEvent)>),
    WaiterSettled(u64),
}

impl RendererWake {
    fn is_diagnostic(&self) -> bool {
        matches!(self, Self::Events(_, events) if events.iter().all(|(_, event)| event.is_diagnostic()))
    }
}

pub(crate) struct Assignment {
    id: RendererAssignmentId,
    process: Arc<RendererHandle>,
    registry: Arc<AssignmentRegistry>,
    pub(crate) tab: TabId,
    pub(crate) site: Site,
    pub(crate) network: TabNetworkHandle,
    pub(crate) partition: PartitionServices,
    subscribers: Mutex<Vec<mpsc::Sender<RendererWake>>>,
}

impl Assignment {
    #[must_use]
    pub(crate) fn id(&self) -> RendererAssignmentId {
        self.id
    }

    #[must_use]
    pub(crate) fn process(&self) -> &Arc<RendererHandle> {
        &self.process
    }

    #[must_use]
    pub(crate) fn hosted_by(&self, renderer: crate::manager::RendererId) -> bool {
        self.process.id == renderer
    }

    pub(crate) async fn request(&self, command: RendererCommand) -> Result<Reply, TabError> {
        self.process.request(self.id, command).await
    }

    pub(crate) async fn request_bytes(
        &self,
        command: RendererCommand,
    ) -> Result<Vec<u8>, TabError> {
        self.process.request_bytes(self.id, command).await
    }

    pub(crate) async fn request_rgba(
        &self,
        command: RendererCommand,
    ) -> Result<crate::wire::RgbaFrame, TabError> {
        self.process.request_rgba(self.id, command).await
    }

    pub(crate) async fn mount(
        &self,
        frame: FrameId,
        generation: u64,
        mount: Mount,
    ) -> Result<Reply, TabError> {
        self.process.mount(self.id, frame, generation, mount).await
    }

    pub(crate) async fn start_response(
        &self,
        frame: FrameId,
        generation: u64,
        mount: &Mount,
    ) -> Result<ResponseWriter, TabError> {
        self.process
            .start_response(self.id, frame, generation, mount)
            .await
    }

    #[must_use]
    pub(crate) fn subscribe(&self) -> mpsc::Receiver<RendererWake> {
        let (tx, rx) = mpsc::channel(EVENT_SUBSCRIBER_CAPACITY);
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(tx);
        rx
    }

    pub(crate) fn publish_events(
        &self,
        generation: u64,
        events: Vec<(FrameId, RendererEvent)>,
    ) -> bool {
        self.publish(&RendererWake::Events(generation, events))
    }

    pub(crate) fn publish_waiter_settled(&self, id: u64) -> bool {
        self.publish(&RendererWake::WaiterSettled(id))
    }

    pub(crate) fn close_subscribers(&self) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn publish(&self, wake: &RendererWake) -> bool {
        let mut saturated = false;
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|subscriber| match subscriber.try_send(wake.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if wake.is_diagnostic() {
                        true
                    } else {
                        saturated = true;
                        false
                    }
                }
            });
        saturated
    }
}

impl Drop for Assignment {
    fn drop(&mut self) {
        logging::debug!(
            target: "browser::assignment",
            "assignment released: tab={:?} id={:?}",
            self.tab,
            self.id
        );
        self.registry.note_released(self.id);
        self.network.release_streams(self.id);
        self.partition.object_urls.unload_owner(self.id);
        self.registry
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
        self.process.try_notify_release(self.id);
        self.process.assignments.fetch_sub(1, Ordering::Relaxed);
        let _ = self.registry.releases.send(Arc::clone(&self.process));
    }
}

pub(crate) struct AssignmentRegistry {
    live: Mutex<HashMap<RendererAssignmentId, Weak<Assignment>>>,
    next: AtomicU64,
    max_released: AtomicU64,
    releases: mpsc::UnboundedSender<Arc<RendererHandle>>,
}

impl AssignmentRegistry {
    pub(crate) fn new(releases: mpsc::UnboundedSender<Arc<RendererHandle>>) -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            max_released: AtomicU64::new(0),
            releases,
        }
    }

    pub(crate) fn reserve(
        self: &Arc<Self>,
        process: Arc<RendererHandle>,
        tab: TabId,
        site: Site,
        network: TabNetworkHandle,
        partition: PartitionServices,
    ) -> Arc<Assignment> {
        let id = RendererAssignmentId::new(self.next.fetch_add(1, Ordering::Relaxed));
        let assignment = Arc::new(Assignment {
            id,
            process,
            registry: Arc::clone(self),
            tab,
            site,
            network,
            partition,
            subscribers: Mutex::new(Vec::new()),
        });
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::downgrade(&assignment));
        assignment
            .process
            .assignments
            .fetch_add(1, Ordering::Relaxed);
        assignment
    }

    pub(crate) fn resolve(&self, id: RendererAssignmentId) -> Option<Arc<Assignment>> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let weak = live.get(&id)?;
        if let Some(assignment) = weak.upgrade() {
            return Some(assignment);
        }
        live.remove(&id);
        drop(live);
        self.note_released(id);
        None
    }

    pub(crate) fn renderer_hosts_origin(
        &self,
        renderer: crate::manager::RendererId,
        tabs: &crate::browser::TabRegistry,
        origin: &url::Origin,
    ) -> bool {
        let assignments: Vec<Arc<Assignment>> = self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(Weak::upgrade)
            .filter(|assignment| assignment.hosted_by(renderer))
            .collect();
        assignments
            .iter()
            .any(|assignment| tabs.allows_origin(assignment.tab, &assignment.site, origin))
    }

    pub(crate) fn close_renderer(&self, renderer: crate::manager::RendererId) {
        let assignments: Vec<Arc<Assignment>> = self
            .live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(Weak::upgrade)
            .filter(|assignment| assignment.hosted_by(renderer))
            .collect();
        for assignment in assignments {
            assignment.close_subscribers();
        }
    }

    pub(crate) fn was_released(&self, id: RendererAssignmentId) -> bool {
        id.get() != 0 && id.get() <= self.max_released.load(Ordering::Acquire)
    }

    fn note_released(&self, id: RendererAssignmentId) {
        self.max_released.fetch_max(id.get(), Ordering::AcqRel);
    }
}
