use std::{
    collections::HashMap,
    io,
    mem::size_of,
    sync::mpsc::{self, Receiver, Sender},
};

use log::error;
use pipewire::{
    properties::{PropertiesBox, properties},
    spa::{
        self,
        param::audio::AudioInfoRaw,
        pod::{self, Pod, serialize::PodSerializer},
        sys::{SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format},
    },
    stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState},
};

use crate::client::{
    PWResult, PipewireClient, PipewireError, Worker, WorkerTask,
    audio_source::{AudioSource, ReadStatus},
    graph::NodeId,
};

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

impl PipewireClient {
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
            if let Err(err) =
                create_playback_stream(w, config, source, finish_tx, responder.clone())
            {
                let _ = responder.send(Err(err));
            }
        })
    }
}

/// Holds a stream and its listener until PipeWire assigns a `NodeId` and the
/// stream can be promoted into [`crate::client::Graph`].
pub(crate) struct PendingStream {
    // Listener MUST be declared before stream so Rust drops it first.
    pub(crate) listener: StreamListener<()>,
    pub(crate) stream: StreamRc,
}

#[derive(Default)]
pub(crate) struct PendingStreams {
    entries: HashMap<u64, PendingStream>,
    next_id: u64,
}

impl PendingStreams {
    pub(crate) fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    pub(crate) fn insert(&mut self, id: u64, stream: StreamRc, listener: StreamListener<()>) {
        self.entries.insert(id, PendingStream { listener, stream });
    }

    pub(crate) fn take(&mut self, id: u64) -> Option<PendingStream> {
        self.entries.remove(&id)
    }

    pub(crate) fn contains(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }
}

/// Creates, connects, and registers a PipeWire audio playback stream on the
/// worker thread. Synchronous setup errors are returned immediately; once
/// connected, `responder` is resolved asynchronously from `state_changed`.
pub(crate) fn create_playback_stream(
    worker: &Worker,
    config: StreamConfig,
    mut audio_source: Box<dyn AudioSource>,
    stream_finished_tx: Sender<()>,
    responder: Sender<PWResult<NodeId>>,
) -> PWResult<()> {
    let audio_info = audio_source.audio_spec().to_spa_audio_info()?;
    let num_channels = audio_info.channels();

    let props = build_stream_properties(num_channels);
    let stream = StreamRc::new(worker.core().clone(), &config.name, props)
        .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

    let format_pod = serialize_audio_format_pod(&audio_info)?;
    connect_playback_stream(&stream, &config, &format_pod)?;

    let pending_id = worker.state().borrow_mut().pending_streams.alloc_id();
    let worker_ = worker.clone();
    let listener = stream
        .add_local_listener()
        .state_changed(move |stream, _, old, new| {
            handle_stream_state_change(&worker_, pending_id, &responder, stream, old, new);
        })
        .process(move |stream, _| {
            process_audio_buffer(
                stream,
                audio_source.as_mut(),
                num_channels,
                &stream_finished_tx,
            );
        })
        .register()
        .map_err(|err| {
            PipewireError::StreamCreation(format!("failed to register stream listener: {err}"))
        })?;

    worker
        .state()
        .borrow_mut()
        .pending_streams
        .insert(pending_id, stream, listener);

    let _ = worker.core().sync(0);
    Ok(())
}

fn build_stream_properties(num_channels: u32) -> PropertiesBox {
    properties! {
        *pipewire::keys::MEDIA_TYPE => "Audio",
        *pipewire::keys::MEDIA_CATEGORY => "Playback",
        *pipewire::keys::MEDIA_ROLE => "Music",
        *pipewire::keys::AUDIO_CHANNELS => num_channels.to_string(),
    }
}

fn serialize_audio_format_pod(audio_info: &AudioInfoRaw) -> PWResult<Vec<u8>> {
    let obj = pod::Object {
        type_: SPA_TYPE_OBJECT_Format,
        id: SPA_PARAM_EnumFormat,
        properties: (*audio_info).into(),
    };

    let (cursor, _) =
        PodSerializer::serialize(io::Cursor::new(Vec::new()), &pod::Value::Object(obj))
            .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

    Ok(cursor.into_inner())
}

fn connect_playback_stream(
    stream: &StreamRc,
    config: &StreamConfig,
    format_pod_bytes: &[u8],
) -> PWResult<()> {
    let mut flags = StreamFlags::MAP_BUFFERS;
    if config.autoconnect {
        flags |= StreamFlags::AUTOCONNECT;
    }

    let pod_buf = Pod::from_bytes(format_pod_bytes)
        .ok_or_else(|| PipewireError::StreamCreation("failed to parse POD buffer".into()))?;
    let mut params = [pod_buf];

    stream
        .connect(spa::utils::Direction::Output, None, flags, &mut params)
        .map_err(|e| PipewireError::StreamCreation(e.to_string()))
}

fn handle_stream_state_change(
    worker: &Worker,
    pending_id: u64,
    responder: &Sender<PWResult<NodeId>>,
    stream: &Stream,
    old: StreamState,
    new: StreamState,
) {
    match new {
        StreamState::Streaming if old == StreamState::Paused => {
            let pending = worker.state().borrow_mut().pending_streams.take(pending_id);
            if let Some(PendingStream {
                listener,
                stream: stream_rc,
            }) = pending
            {
                let node_id = NodeId(stream.node_id());
                {
                    let mut state = worker.state().borrow_mut();
                    state
                        .graph_mut()
                        .insert_stream(node_id, stream_rc, listener);
                    state.mark_dirty();
                }
                worker.respond_synced(responder.clone(), Ok(node_id));
            }
        }
        StreamState::Error(err_msg) => {
            fail_pending_stream(worker, pending_id, responder, err_msg);
        }
        StreamState::Unconnected => {
            fail_pending_stream(
                worker,
                pending_id,
                responder,
                "stream disconnected unexpectedly during setup".into(),
            );
        }
        _ => {}
    }
}

/// Sends a setup error if the stream is still pending and defers dropping its
/// listener until after `state_changed` returns.
fn fail_pending_stream(
    worker: &Worker,
    pending_id: u64,
    responder: &Sender<PWResult<NodeId>>,
    message: String,
) {
    if !worker.state().borrow().pending_streams.contains(pending_id) {
        return;
    }

    let _ = responder.send(Err(PipewireError::StreamCreation(message)));

    let worker_ = worker.clone();
    let _ = worker.sync_barrier(move || {
        worker_
            .state()
            .borrow_mut()
            .pending_streams
            .remove(pending_id);
    });
}

fn process_audio_buffer(
    stream: &Stream,
    audio_source: &mut dyn AudioSource,
    num_channels: u32,
    stream_finished_tx: &Sender<()>,
) {
    let Some(mut buf) = stream.dequeue_buffer() else {
        return;
    };
    let data = &mut buf.datas_mut()[0];
    let Some(samples_slice) = data.data() else {
        return;
    };
    let samples_slice_len = samples_slice.len();

    let (prefix, f32_samples_slice, suffix) = unsafe { samples_slice.align_to_mut::<f32>() };
    if !prefix.is_empty() || !suffix.is_empty() {
        error!("slice of u8 is not properly aligned or sized for f32");
        return;
    }

    let channels = (num_channels as usize).max(1);
    let usable_len = (f32_samples_slice.len() / channels) * channels;

    match audio_source.read_samples(&mut f32_samples_slice[..usable_len]) {
        ReadStatus::Samples(n) => {
            f32_samples_slice[n..].fill(0.0);
        }
        ReadStatus::Underrun => {
            f32_samples_slice.fill(0.0);
        }
        ReadStatus::Finished => {
            f32_samples_slice.fill(0.0);
            let _ = stream_finished_tx.send(());
        }
    }

    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = (size_of::<f32>() as u32 * num_channels) as i32;
    *chunk.size_mut() = samples_slice_len as u32;
}
