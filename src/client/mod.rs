pub mod audio_source;
pub mod graph;
pub mod stream;
pub mod sync_engine;
pub mod worker;

use std::fmt::Debug;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use pipewire::channel;
use pipewire::core::CoreRc;

pub use audio_source::{
    AudioFileStream, AudioSource, AudioSourceError, AudioSpec, AudioSpecError, ChannelLayout,
    ChannelPosition, ReadStatus,
};
pub use graph::{
    DefaultMetadataModel, Direction, Graph, GraphSyncStatus, LinkId, LinkModel, MediaClass, Models,
    NodeId, NodeModel, PortId, PortModel,
};
pub use stream::{ManagedStream, StreamBuilder, StreamConfig};
pub use sync_engine::{SyncCallback, SyncEngine};
pub use worker::{Worker, WorkerState, WorkerTask};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkToggleResult {
    Linked(Vec<LinkId>),
    Unlinked(usize),
}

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

#[derive(Clone)]
pub struct PipewireClient {
    pub task_tx: pipewire::channel::Sender<WorkerTask>,
    pub _worker: Arc<JoinHandle<()>>,
}

impl PipewireClient {
    pub fn new(client_name: impl Into<String>) -> PWResult<Self> {
        let (task_tx, task_rx) = pipewire::channel::channel::<WorkerTask>();
        let (ready_tx, ready_rx) = mpsc::channel();

        let client_name = client_name.into();
        let handle = thread::Builder::new()
            .name("PipewireWorker".into())
            .spawn(|| Self::run_worker_thread(client_name, ready_tx, task_rx))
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
            let _ = tx.send(w.state().borrow().graph().snapshot());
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

    pub fn execute<F>(&self, f: F)
    where
        F: FnOnce(&mut WorkerState, &CoreRc) + Send + 'static,
    {
        self.post(move |w| f(&mut w.state().borrow_mut(), w.core()));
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
}

impl Drop for PipewireClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self._worker) == 1 {
            self.post(|w| w.quit());
        }
    }
}
