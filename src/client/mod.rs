pub mod graph;
// pub mod types;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Debug;
use std::io;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use log::error;
use pipewire::context::ContextRc;
use pipewire::core::{self, Core, CoreRc, PW_ID_CORE};
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::proxy::ProxyT;
use pipewire::registry::{self, GlobalObject, RegistryRc};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{self, Pod};
use pipewire::spa::sys::{SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format};
use pipewire::spa::utils::dict::DictRef;
use pipewire::spa::utils::result::AsyncSeq;
use pipewire::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use pipewire::{channel, spa};

use crate::audio_source::AudioSource;
pub use graph::{
    DefaultMetadataModel, Direction, Graph, GraphSyncStatus, LinkId, LinkModel, MediaClass, Models,
    NodeId, NodeModel, PortId, PortModel,
};
pub use types::{LinkToggleResult, ManagedStream, StreamBuilder, StreamConfig};

#[derive(Debug, thiserror::Error)]
pub enum PipewireError {
    #[error("failed to spawn worker thread: {0}")]
    ThreadSpawn(#[from] io::Error),
    #[error("pipewire core error: {0}")]
    Core(#[from] pipewire::Error),
    #[error("stream creation failed: {0}")]
    StreamCreation(String),
    #[error("link creation failed: {0}")]
    LinkCreation(String),
    #[error("link destruction failed")]
    LinkDestruction,
}

pub type PWResult<T> = std::result::Result<T, PipewireError>;

/// Holds a stream and its listener until PipeWire assigns a `NodeId` and the
/// stream can be moved into [`Graph`].
struct PendingStream {
    // Listener MUST be declared before stream so Rust drops it first.
    listener: StreamListener<()>,
    stream: StreamRc,
}

#[derive(Default)]
pub struct WorkerState {
    graph: Graph,
    sync_engine: SyncEngine,
    pending_streams: HashMap<u64, PendingStream>,
    next_pending_stream_id: u64,
}

pub type SyncCallback = Box<dyn FnOnce()>;

/// Tracks PipeWire `core.sync(0)` round-trips and dirty generations inside
/// [`WorkerState`], allowing `Worker` to settle across dynamic proxy bindings
/// signaled by [`Graph`].
#[derive(Default)]
pub struct SyncEngine {
    pending_sync_callbacks: HashMap<i32, SyncCallback>,
    sync_generation: u64,
    synced_generation: u64,
}

impl SyncEngine {
    pub fn generation(&self) -> u64 {
        self.sync_generation
    }

    pub fn synced_generation(&self) -> u64 {
        self.synced_generation
    }

    pub fn is_settled(&self) -> bool {
        self.synced_generation == self.sync_generation
    }

    pub fn has_pending_syncs(&self) -> bool {
        !self.pending_sync_callbacks.is_empty()
    }

    /// Marks that an asynchronous PipeWire request (such as binding a proxy or
    /// querying params) was issued and must be waited on by the next sync barrier.
    pub fn mark_dirty(&mut self) -> u64 {
        self.sync_generation = self.sync_generation.wrapping_add(1);
        self.sync_generation
    }

    /// Consumes a [`GraphSyncStatus`] returned by [`Graph`] and advances
    /// the sync generation if an asynchronous PipeWire request was issued.
    pub fn record_graph_sync(&mut self, status: GraphSyncStatus) -> Option<u64> {
        match status {
            GraphSyncStatus::Settled => None,
            GraphSyncStatus::SyncNeeded { generation } => {
                let next = self.sync_generation.wrapping_add(1).max(generation);
                self.sync_generation = next;
                Some(next)
            }
        }
    }

    /// Records that a `core.sync(0)` round-trip initiated at `generation`
    /// completed on the server.
    pub fn mark_synced(&mut self, generation: u64) {
        if generation > self.synced_generation {
            self.synced_generation = generation;
        }
    }

    /// Issues a single `core.sync(0)` round-trip and stores `callback` to run
    /// once `core::done(PW_ID_CORE, seq)` arrives.
    pub fn sync_barrier(
        &mut self,
        core: &Core,
        callback: impl FnOnce() + 'static,
    ) -> Result<(), pipewire::Error> {
        let seq = core.sync(0)?;
        self.pending_sync_callbacks
            .insert(seq.raw(), Box::new(callback));
        Ok(())
    }

    /// Removes and returns the callback matching a `core::done` event, if any.
    ///
    /// Returning the callback lets the caller release any `RefMut<WorkerState>`
    /// borrow before executing it, preventing re-entrant borrow panics when a
    /// callback schedules another sync round-trip.
    pub fn take_done_callback(&mut self, id: u32, seq: AsyncSeq) -> Option<SyncCallback> {
        if id == PW_ID_CORE {
            self.pending_sync_callbacks.remove(&seq.raw())
        } else {
            None
        }
    }
}

impl WorkerState {
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    pub fn graph_mut(&mut self) -> &mut Graph {
        &mut self.graph
    }

    pub fn sync(&self) -> &SyncEngine {
        &self.sync_engine
    }

    pub fn sync_mut(&mut self) -> &mut SyncEngine {
        &mut self.sync_engine
    }

    /// Marks that an asynchronous PipeWire request (such as binding a proxy or
    /// querying params) was issued and must be waited on by the next sync barrier.
    pub fn mark_dirty(&mut self) {
        self.sync_engine.mark_dirty();
    }

    fn alloc_pending_stream_id(&mut self) -> u64 {
        let id = self.next_pending_stream_id;
        self.next_pending_stream_id = self.next_pending_stream_id.wrapping_add(1);
        id
    }
}

type SharedWorkerState = Rc<RefCell<WorkerState>>;

pub type WorkerTask = Box<dyn FnOnce(&Worker) + Send>;

#[derive(Clone)]
pub struct PipewireClient {
    pub task_tx: pipewire::channel::Sender<WorkerTask>,
    pub _worker: Arc<JoinHandle<()>>,
}

fn run_worker_thread(
    client_name: String,
    ready_tx: Sender<PWResult<()>>,
    task_rx: channel::Receiver<WorkerTask>,
) {
    let worker = match Worker::new(client_name) {
        Ok(w) => w,
        Err(e) => {
            let _ = ready_tx.send(Err(PipewireError::Core(e)));
            return;
        }
    };
    worker.run(task_rx, ready_tx);
}

impl PipewireClient {
    pub fn new(client_name: impl Into<String>) -> PWResult<Self> {
        let (task_tx, task_rx) = pipewire::channel::channel::<WorkerTask>();
        let (ready_tx, ready_rx) = mpsc::channel();

        let client_name = client_name.into();
        let handle = thread::Builder::new()
            .name("PipewireWorker".into())
            .spawn(|| run_worker_thread(client_name, ready_tx, task_rx))
            .map_err(PipewireError::ThreadSpawn)?;

        ready_rx
            .recv()
            .expect("pipewire worker thread panicked during startup")?;

        Ok(Self {
            task_tx,
            _worker: Arc::new(handle),
        })
    }

    pub fn new_synced(client_name: impl Into<String>) -> PWResult<Self> {
        let client = Self::new(client_name)?;
        client.sync()?;
        Ok(client)
    }

    /// Dispatches a fire-and-forget callback onto the PipeWire worker thread.
    pub fn post(&self, task: impl FnOnce(&Worker) + Send + 'static) {
        let _ = self.task_tx.send(Box::new(task));
    }

    /// Runs `task` on the PipeWire worker thread and blocks until it sends `T`
    /// on the provided responder channel.
    pub fn call<T: Send + 'static>(
        &self,
        task: impl FnOnce(&Worker, Sender<T>) + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        self.task_tx
            .send(Box::new(move |worker| task(worker, tx)))
            .map_err(|_| ())
            .expect("pipewire worker thread is dead");
        rx.recv().expect("pipewire worker terminated unexpectedly")
    }

    /// Blocks until all currently registered object proxies and their listeners
    /// have finished syncing with the PipeWire server.
    pub fn sync(&self) -> PWResult<()> {
        self.call(|w, tx| {
            w.sync_until_settled(move |res| {
                let _ = tx.send(res);
            });
        })
    }

    pub fn snapshot(&self) -> Models {
        self.call(|w, tx| {
            let _ = tx.send(w.state.borrow().graph.snapshot());
        })
    }

    pub fn link_ports(&self, out_port: PortId, in_port: PortId, linger: bool) -> PWResult<LinkId> {
        self.call(move |w, tx| {
            if let Err(err) = w.handle_create_link(out_port, in_port, linger, tx.clone()) {
                let _ = tx.send(Err(err));
            }
        })
    }

    pub fn link_nodes(&self, src: NodeId, dst: NodeId, linger: bool) -> PWResult<Vec<LinkId>> {
        let snapshot = self.snapshot();
        let pairs = snapshot.match_ports(src, dst);
        let mut links = Vec::with_capacity(pairs.len());

        for (out_p, in_p) in pairs {
            let link_id = self.link_ports(out_p, in_p, linger)?;
            links.push(link_id);
        }

        Ok(links)
    }

    pub fn destroy_link(&self, link_id: LinkId) -> PWResult<()> {
        self.call(move |w, tx| {
            let res = w.handle_destroy_link(link_id);
            w.respond_synced(tx, res);
        })
    }

    pub fn unlink_nodes(&self, src: NodeId, dst: NodeId) -> PWResult<usize> {
        let snapshot = self.snapshot();
        let link_ids: Vec<LinkId> = snapshot
            .links_between(src, dst)
            .into_iter()
            .map(|l| l.id)
            .collect();

        let link_count = link_ids.len();

        if link_count == 0 {
            return Ok(0);
        }

        for link_id in link_ids {
            self.destroy_link(link_id)?;
        }

        Ok(link_count)
    }

    pub fn toggle_link_nodes(
        &self,
        src: NodeId,
        dst: NodeId,
        linger: bool,
    ) -> PWResult<LinkToggleResult> {
        let snapshot = self.snapshot();
        let existing = snapshot.links_between(src, dst);

        if !existing.is_empty() {
            let removed = self.unlink_nodes(src, dst)?;
            Ok(LinkToggleResult::Unlinked(removed))
        } else {
            let created = self.link_nodes(src, dst, linger)?;
            Ok(LinkToggleResult::Linked(created))
        }
    }

    pub fn stream_builder(&self, source: Box<dyn AudioSource>) -> StreamBuilder<'_> {
        StreamBuilder::new(self, source)
    }

    pub(crate) fn create_stream(
        &self,
        config: StreamConfig,
        source: Box<dyn AudioSource>,
        finish_tx: Sender<()>,
    ) -> PWResult<NodeId> {
        self.call(move |w, responder| {
            if let Err(err) = w.handle_create_stream(config, source, finish_tx, responder.clone()) {
                let _ = responder.send(Err(err));
            }
        })
    }

    pub fn execute<F>(&self, f: F)
    where
        F: FnOnce(&mut WorkerState, &CoreRc) + Send + 'static,
    {
        self.post(move |w| f(&mut w.state.borrow_mut(), &w.core));
    }
}

impl Drop for PipewireClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self._worker) == 1 {
            self.post(|w| w.mainloop.quit());
        }
    }
}

#[derive(Clone)]
pub struct Worker {
    mainloop: MainLoopRc,
    core: CoreRc,
    registry: RegistryRc,
    state: SharedWorkerState,
}

impl Worker {
    fn new(client_name: String) -> Result<Self, pipewire::Error> {
        let mainloop = MainLoopRc::new(None)?;
        let props = properties! {
            "pipewire.client.name" => client_name,
            "media.category" => "Manager",
        };
        let context = ContextRc::new(&mainloop, Some(props))?;
        let core = context.connect_rc(None)?;
        let registry = core.get_registry_rc()?;
        let state = Rc::new(RefCell::new(WorkerState::default()));

        Ok(Self {
            mainloop,
            core,
            registry,
            state,
        })
    }

    fn run(self, task_rx: channel::Receiver<WorkerTask>, ready_tx: Sender<PWResult<()>>) {
        let _reg_listener = self.setup_registry_listener();
        let _core_listener = self.setup_core_listener();

        let self_ = self.clone();
        let _task_listener = task_rx.attach(self.mainloop.loop_(), move |task| task(&self_));

        let _ = ready_tx.send(Ok(()));

        self.mainloop.run();
    }

    pub(crate) fn set_stream_state(&self, node_id: NodeId, playing: bool) {
        if let Some(stream) = self.state.borrow().graph.get_stream(node_id) {
            let _ = stream.set_active(playing);
        }
    }

    pub(crate) fn destroy_stream(&self, node_id: NodeId) {
        self.state.borrow_mut().graph.remove_stream(node_id);
    }

    fn sync_barrier(&self, callback: impl FnOnce() + 'static) -> Result<(), pipewire::Error> {
        self.state
            .borrow_mut()
            .sync_engine
            .sync_barrier(&self.core, callback)
    }

    /// Sends `Err(err)` immediately, or waits until all pending PipeWire
    /// requests and graph proxy bindings have settled before sending `Ok(value)`.
    fn respond_synced<T: 'static>(&self, responder: Sender<PWResult<T>>, res: PWResult<T>) {
        match res {
            Ok(value) => self.sync_until_settled(move |sync_res| {
                let _ = responder.send(sync_res.map(|()| value));
            }),
            Err(err) => {
                let _ = responder.send(Err(err));
            }
        }
    }

    /// Repeatedly issues `core.sync(0)` until a full PipeWire round-trip completes
    /// without binding new proxies or marking worker state dirty, then runs `on_done`.
    fn sync_until_settled(&self, on_done: impl FnOnce(PWResult<()>) + 'static) {
        let gen_before = self.state.borrow().sync_engine.generation();
        let self_ = self.clone();
        let on_done = Rc::new(RefCell::new(Some(on_done)));
        let on_done_ = Rc::clone(&on_done);

        let sync_res = self.sync_barrier(move || {
            let settled = {
                let mut state = self_.state.borrow_mut();
                state.sync_engine.mark_synced(gen_before);
                state.sync_engine.generation() == gen_before
            };

            let Some(cb) = on_done_.borrow_mut().take() else {
                return;
            };

            if !settled {
                self_.sync_until_settled(cb);
            } else {
                cb(Ok(()));
            }
        });

        if let Err(err) = sync_res
            && let Some(cb) = on_done.borrow_mut().take()
        {
            cb(Err(PipewireError::Core(err)));
        }
    }

    fn setup_core_listener(&self) -> core::Listener {
        let state = Rc::clone(&self.state);
        self.core
            .add_listener_local()
            .done(move |id, seq| {
                if let Some(cb) = state.borrow_mut().sync_engine.take_done_callback(id, seq) {
                    cb();
                }
            })
            .register()
    }

    fn setup_registry_listener(&self) -> registry::Listener {
        self.registry
            .add_listener_local()
            .global({
                let self_ = self.clone();
                move |obj| self_.on_global_added(obj)
            })
            .global_remove({
                let self_ = self.clone();
                move |id| self_.on_global_removed(id)
            })
            .register()
    }

    fn on_global_added(&self, obj: &GlobalObject<&DictRef>) {
        let mut state = self.state.borrow_mut();
        let status = state.graph.on_global_added(&self.registry, obj);
        state.sync_engine.record_graph_sync(status);
    }

    fn on_global_removed(&self, id: u32) {
        self.state.borrow_mut().graph.on_global_removed(id);
    }

    fn handle_create_link(
        &self,
        out_port: PortId,
        in_port: PortId,
        linger: bool,
        responder: Sender<PWResult<LinkId>>,
    ) -> PWResult<()> {
        let props = properties! {
            "link.output.port" => out_port.0.to_string(),
            "link.input.port" => in_port.0.to_string(),
            "object.linger" => if linger { "1" } else { "0" },
        };

        let link_proxy = self
            .core
            .create_object::<pipewire::link::Link>("link-factory", &props)
            .map_err(|e| PipewireError::LinkCreation(e.to_string()))?;

        let bound_id = Rc::new(Cell::new(None));
        let bound_id_ = Rc::clone(&bound_id);
        let bound_listener = link_proxy
            .upcast_ref()
            .add_listener_local()
            .bound(move |global_id| {
                bound_id_.set(Some(LinkId(global_id)));
            })
            .register();

        self.state.borrow_mut().mark_dirty();

        let self_ = self.clone();
        self.sync_until_settled(move |sync_res| {
            // Unregister the temporary proxy listener before storing or dropping `link_proxy`.
            drop(bound_listener);

            let res = sync_res.and_then(|()| {
                let link_id = bound_id.get().ok_or_else(|| {
                    PipewireError::LinkCreation("link was not bound by server".into())
                })?;

                if !linger {
                    self_
                        .state
                        .borrow_mut()
                        .graph
                        .insert_owned_link(link_id, link_proxy);
                }

                Ok(link_id)
            });

            let _ = responder.send(res);
        });

        Ok(())
    }

    fn handle_destroy_link(&self, link_id: LinkId) -> PWResult<()> {
        self.state.borrow_mut().graph.remove_owned_link(link_id);

        self.registry
            .destroy_global(link_id.0)
            .into_result()
            .map_err(|_| PipewireError::LinkDestruction)?;

        self.state.borrow_mut().mark_dirty();
        Ok(())
    }

    fn handle_create_stream(
        &self,
        config: StreamConfig,
        mut audio_source: Box<dyn AudioSource>,
        stream_finished_tx: Sender<()>,
        responder: Sender<PWResult<NodeId>>,
    ) -> PWResult<()> {
        let num_channels = audio_source.audio_info().channels();
        let stream_props = properties! {
            *pipewire::keys::MEDIA_TYPE => "Audio",
            *pipewire::keys::MEDIA_CATEGORY => "Playback",
            *pipewire::keys::MEDIA_ROLE => "Music",
            *pipewire::keys::AUDIO_CHANNELS => num_channels.to_string(),
        };

        let stream = StreamRc::new(self.core.clone(), &config.name, stream_props)
            .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

        let mut flags = StreamFlags::MAP_BUFFERS;
        if config.autoconnect {
            flags |= StreamFlags::AUTOCONNECT;
        }

        let obj = pod::Object {
            type_: SPA_TYPE_OBJECT_Format,
            id: SPA_PARAM_EnumFormat,
            properties: (*audio_source.audio_info()).into(),
        };

        let serializer =
            PodSerializer::serialize(io::Cursor::new(Vec::new()), &pod::Value::Object(obj))
                .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

        let values = serializer.0.into_inner();
        let pod_buf = Pod::from_bytes(&values)
            .ok_or_else(|| PipewireError::StreamCreation("failed to parse POD buffer".into()))?;
        let mut params = [pod_buf];

        stream
            .connect(spa::utils::Direction::Output, None, flags, &mut params)
            .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

        let pending_id = self.state.borrow_mut().alloc_pending_stream_id();
        let self_ = self.clone();

        let listener = stream
            .add_local_listener()
            .state_changed(move |stream, _, old, new| match new {
                StreamState::Streaming if old == StreamState::Paused => {
                    let pending = self_.state.borrow_mut().pending_streams.remove(&pending_id);
                    if let Some(PendingStream {
                        listener,
                        stream: stream_rc,
                    }) = pending
                    {
                        let node_id = NodeId(stream.node_id());
                        {
                            let mut state = self_.state.borrow_mut();
                            state.graph.insert_stream(node_id, stream_rc, listener);
                            state.mark_dirty();
                        }
                        self_.respond_synced(responder.clone(), Ok(node_id));
                    }
                }
                StreamState::Error(err_msg) => {
                    if self_
                        .state
                        .borrow()
                        .pending_streams
                        .contains_key(&pending_id)
                    {
                        let _ =
                            responder.send(Err(PipewireError::StreamCreation(err_msg.to_string())));
                        let self__ = self_.clone();
                        let _ = self_.sync_barrier(move || {
                            self__
                                .state
                                .borrow_mut()
                                .pending_streams
                                .remove(&pending_id);
                        });
                    }
                }
                StreamState::Unconnected => {
                    if self_
                        .state
                        .borrow()
                        .pending_streams
                        .contains_key(&pending_id)
                    {
                        let _ = responder.send(Err(PipewireError::StreamCreation(
                            "stream disconnected unexpectedly during setup".into(),
                        )));
                        let self__ = self_.clone();
                        let _ = self_.sync_barrier(move || {
                            self__
                                .state
                                .borrow_mut()
                                .pending_streams
                                .remove(&pending_id);
                        });
                    }
                }
                _ => {}
            })
            .process(move |steam, _| {
                let Some(mut buf) = steam.dequeue_buffer() else {
                    return;
                };
                let data = &mut buf.datas_mut()[0];
                let Some(samples_slice) = data.data() else {
                    return;
                };
                let samples_slice_len = samples_slice.len();

                let (prefix, f32_samples_slice, suffix) =
                    unsafe { samples_slice.align_to_mut::<f32>() };
                if !prefix.is_empty() || !suffix.is_empty() {
                    error!("slice of u8 is not properly aligned or sized for f32");
                    return;
                }

                let (filled_samples_slice, empty_samples_slice) =
                    audio_source.consumer().pop_partial_slice(f32_samples_slice);

                if !empty_samples_slice.is_empty() {
                    empty_samples_slice.fill(0.0);
                }

                if filled_samples_slice.is_empty() {
                    let _ = stream_finished_tx.send(());
                }

                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = (size_of::<f32>() as u32 * num_channels) as i32;
                *chunk.size_mut() = samples_slice_len as u32;
            })
            .register()
            .map_err(|err| {
                PipewireError::StreamCreation(format!("failed to register stream listener: {err}"))
            })?;

        self.state
            .borrow_mut()
            .pending_streams
            .insert(pending_id, PendingStream { listener, stream });

        let _ = self.core.sync(0);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn sync_engine_tracks_graph_status_and_core_done() {
        let mut engine = SyncEngine::default();
        assert!(engine.is_settled());
        assert_eq!(engine.generation(), 0);

        assert_eq!(engine.record_graph_sync(GraphSyncStatus::Settled), None);
        assert!(engine.is_settled());

        assert_eq!(
            engine.record_graph_sync(GraphSyncStatus::SyncNeeded { generation: 1 }),
            Some(1)
        );
        assert!(!engine.is_settled());

        let called = Rc::new(Cell::new(false));
        let called_ = Rc::clone(&called);
        engine
            .pending_sync_callbacks
            .insert(42, Box::new(move || called_.set(true)));

        // Non-core object IDs must be ignored.
        assert!(
            engine
                .take_done_callback(99, AsyncSeq::from_raw(42))
                .is_none()
        );
        assert!(engine.has_pending_syncs());

        let cb = engine
            .take_done_callback(PW_ID_CORE, AsyncSeq::from_raw(42))
            .expect("expected pending sync callback");
        assert!(!engine.has_pending_syncs());
        cb();
        assert!(called.get());

        engine.mark_synced(1);
        assert!(engine.is_settled());
    }
}
