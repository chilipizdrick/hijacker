use std::sync::mpsc::{self, Receiver};

use crate::{
    audio_source::AudioSource,
    client::{
        PWResult, PipewireClient, WorkerTask,
        graph::{LinkId, NodeId},
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkToggleResult {
    Linked(Vec<LinkId>),
    Unlinked(usize),
}

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub name: String,
    pub autoconnect: bool,
    pub autoplay: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            name: "pipewire-playback".into(),
            autoconnect: true,
            autoplay: true,
        }
    }
}

pub struct StreamBuilder<'a> {
    client: &'a PipewireClient,
    source: Box<dyn AudioSource>,
    config: StreamConfig,
}

impl<'a> StreamBuilder<'a> {
    pub fn new(client: &'a PipewireClient, source: Box<dyn AudioSource>) -> Self {
        Self {
            client,
            source,
            config: StreamConfig::default(),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.config.name = name.into();
        self
    }

    pub fn with_autoconnect(mut self, autoconnect: bool) -> Self {
        self.config.autoconnect = autoconnect;
        self
    }

    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.config.autoplay = autoplay;
        self
    }

    pub fn build(self) -> PWResult<ManagedStream> {
        let (finish_tx, finish_rx) = mpsc::channel();
        let config = self.config;
        let autoplay = config.autoplay;

        let node_id = self.client.create_stream(config, self.source, finish_tx)?;

        let stream = ManagedStream {
            node_id,
            task_tx: self.client.task_tx.clone(),
            finish_rx,
        };

        if !autoplay {
            stream.pause();
        }

        Ok(stream)
    }
}

pub struct ManagedStream {
    node_id: NodeId,
    task_tx: pipewire::channel::Sender<WorkerTask>,
    finish_rx: Receiver<()>,
}

impl ManagedStream {
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn play_audio(&self, _audio_source: Box<dyn AudioSource>) {}

    pub fn play(&self) {
        let node_id = self.node_id;
        let _ = self
            .task_tx
            .send(Box::new(move |w| w.set_stream_state(node_id, true)));
    }

    pub fn pause(&self) {
        let node_id = self.node_id;
        let _ = self
            .task_tx
            .send(Box::new(move |w| w.set_stream_state(node_id, false)));
    }

    pub fn wait_until_finished(&self) {
        let _ = self.finish_rx.recv();
    }
}

impl Drop for ManagedStream {
    fn drop(&mut self) {
        let node_id = self.node_id;
        let _ = self
            .task_tx
            .send(Box::new(move |w| w.destroy_stream(node_id)));
    }
}
