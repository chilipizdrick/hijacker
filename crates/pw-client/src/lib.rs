pub mod audio_source;
pub mod graph;
pub mod stream;
mod sync_engine;
pub mod worker;

use std::io;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

pub use pipewire;
use pipewire::channel;
#[cfg(feature = "audio-file")]
pub use symphonia;

#[cfg(feature = "audio-file")]
pub use audio_source::{AudioFileStream, AudioSourceError};
#[cfg(feature = "normalization")]
pub use audio_source::{
    DEFAULT_LIMITER_THRESHOLD_DBFS, DEFAULT_MAX_GAIN_DB, DEFAULT_TARGET_LUFS, FileLoudnessCache,
    GainAudioSource, LoudnessCache, LoudnessMeasurement, MemoryLoudnessCache, NormalizationConfig,
    NormalizationError, NormalizedAudioFileStream, analyze_file, analyze_media_source, hash_bytes,
    hash_file,
};
pub use audio_source::{
    AudioSource, AudioSpec, AudioSpecError, ChannelLayout, ChannelPosition, MAX_AUDIO_CHANNELS,
    ReadStatus,
};
pub use graph::{
    DefaultMetadataModel, Direction, Graph, LinkId, LinkModel, MediaClass, Models, NodeId,
    NodeModel, PortId, PortModel,
};
pub use stream::{ManagedStream, StreamBuilder, StreamConfig};
pub use worker::Worker;

use worker::WorkerTask;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkToggleResult {
    Linked(Vec<LinkId>),
    Unlinked(usize),
}

#[derive(Debug, thiserror::Error)]
pub enum PipewireError {
    #[error("failed to spawn worker thread: {0}")]
    ThreadSpawn(#[from] io::Error),
    #[error("pipewire worker thread disconnected")]
    WorkerDisconnected,
    #[error("pipewire core error: {0}")]
    Core(#[from] pipewire::Error),
    #[error("stream creation failed: {0}")]
    StreamCreation(String),
    #[error("stream error: {0}")]
    StreamError(String),
    #[error("link creation failed: {0}")]
    LinkCreation(String),
    #[error("link destruction failed")]
    LinkDestruction,
}

pub type PWResult<T> = std::result::Result<T, PipewireError>;

/// Single-threaded handle keeping the background PipeWire worker thread alive
/// as long as [`PipewireClient`] or any [`ManagedStream`] references it.
pub(crate) struct WorkerHandle {
    task_tx: Sender<WorkerTask>,
    wake_tx: channel::Sender<()>,
    join_handle: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub(crate) fn post(&self, task: impl FnOnce(&Worker) + Send + 'static) -> PWResult<()> {
        self.task_tx
            .send(Box::new(task))
            .map_err(|_| PipewireError::WorkerDisconnected)?;
        let _ = self.wake_tx.send(());
        Ok(())
    }

    pub(crate) fn call<T: Send + 'static>(
        &self,
        task: impl FnOnce(&Worker, Sender<T>) + Send + 'static,
    ) -> PWResult<T> {
        let (tx, rx) = mpsc::channel();
        self.post(move |worker| task(worker, tx))?;
        rx.recv().map_err(|_| PipewireError::WorkerDisconnected)
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.post(|w| w.quit());
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Handle to a background PipeWire worker thread.
///
/// Intentionally `!Send`, `!Sync`, and `!Clone` so all client operations are
/// driven from the owning thread without cross-thread handle synchronization.
pub struct PipewireClient {
    worker: Rc<WorkerHandle>,
}

impl PipewireClient {
    pub fn new(client_name: impl Into<String>) -> PWResult<Self> {
        let (task_tx, task_rx) = mpsc::channel::<WorkerTask>();
        let (wake_tx, wake_rx) = channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel();

        let client_name = client_name.into();
        let handle = thread::Builder::new()
            .name("PipewireWorker".into())
            .spawn(|| Self::run_worker_thread(client_name, ready_tx, task_rx, wake_rx))
            .map_err(PipewireError::ThreadSpawn)?;

        ready_rx
            .recv()
            .map_err(|_| PipewireError::WorkerDisconnected)??;

        Ok(Self {
            worker: Rc::new(WorkerHandle {
                task_tx,
                wake_tx,
                join_handle: Some(handle),
            }),
        })
    }

    pub fn new_synced(client_name: impl Into<String>) -> PWResult<Self> {
        let client = Self::new(client_name)?;
        client.sync()?;
        Ok(client)
    }

    pub(crate) fn worker_handle(&self) -> Rc<WorkerHandle> {
        Rc::clone(&self.worker)
    }

    /// Dispatches a fire-and-forget callback onto the PipeWire worker thread.
    pub fn post(&self, task: impl FnOnce(&Worker) + Send + 'static) -> PWResult<()> {
        self.worker.post(task)
    }

    /// Runs `task` on the PipeWire worker thread and blocks until it sends `T`
    /// on the provided responder channel.
    pub fn call<T: Send + 'static>(
        &self,
        task: impl FnOnce(&Worker, Sender<T>) + Send + 'static,
    ) -> PWResult<T> {
        self.worker.call(task)
    }

    /// Blocks until all currently registered object proxies and their listeners
    /// have finished syncing with the PipeWire server.
    pub fn sync(&self) -> PWResult<()> {
        self.call(|w, tx| {
            w.sync_until_settled(move |res| {
                let _ = tx.send(res);
            });
        })?
    }

    pub fn snapshot(&self) -> PWResult<Models> {
        self.call(|w, tx| {
            let _ = tx.send(w.graph().snapshot());
        })
    }

    pub fn link_ports(&self, out_port: PortId, in_port: PortId, linger: bool) -> PWResult<LinkId> {
        self.call(move |w, tx| w.handle_create_link(out_port, in_port, linger, tx))?
    }

    pub fn link_nodes(&self, src: NodeId, dst: NodeId, linger: bool) -> PWResult<Vec<LinkId>> {
        self.call(move |w, tx| w.handle_link_nodes(src, dst, linger, tx))?
    }

    pub fn destroy_link(&self, link_id: LinkId) -> PWResult<()> {
        self.call(move |w, tx| w.handle_destroy_link(link_id, tx))?
    }

    pub fn unlink_nodes(&self, src: NodeId, dst: NodeId) -> PWResult<usize> {
        self.call(move |w, tx| w.handle_unlink_nodes(src, dst, tx))?
    }

    pub fn toggle_link_nodes(
        &self,
        src: NodeId,
        dst: NodeId,
        linger: bool,
    ) -> PWResult<LinkToggleResult> {
        self.call(move |w, tx| w.handle_toggle_link_nodes(src, dst, linger, tx))?
    }

    fn run_worker_thread(
        client_name: String,
        ready_tx: Sender<PWResult<()>>,
        task_rx: Receiver<WorkerTask>,
        wake_rx: channel::Receiver<()>,
    ) {
        let worker = match Worker::new(client_name) {
            Ok(w) => w,
            Err(e) => {
                let _ = ready_tx.send(Err(PipewireError::Core(e)));
                return;
            }
        };
        worker.run(task_rx, wake_rx, ready_tx);
    }
}
