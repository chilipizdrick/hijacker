use std::{
    cell::Cell,
    collections::HashMap,
    io,
    mem::size_of,
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender},
};

use log::error;
use pipewire::{
    constants::ID_ANY,
    properties::{PropertiesBox, properties},
    spa::{
        self,
        param::audio::AudioInfoRaw,
        pod::{self, Pod, serialize::PodSerializer},
        sys::{SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format},
    },
    stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState},
};

use crate::{
    PWResult, PipewireClient, PipewireError, Worker, WorkerHandle,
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
        let node_id = self
            .client
            .create_stream(self.config, self.source, finish_tx)?;

        Ok(ManagedStream {
            node_id,
            worker: self.client.worker_handle(),
            finish_rx,
            finished: Cell::new(false),
        })
    }
}

pub struct ManagedStream {
    node_id: NodeId,
    worker: Rc<WorkerHandle>,
    finish_rx: Receiver<PWResult<()>>,
    finished: Cell<bool>,
}

impl ManagedStream {
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn play(&self) {
        let node_id = self.node_id;
        let _ = self.worker.post(move |w| w.set_stream_state(node_id, true));
    }

    pub fn pause(&self) {
        let node_id = self.node_id;
        let _ = self
            .worker
            .post(move |w| w.set_stream_state(node_id, false));
    }

    pub fn wait_until_finished(&self) -> PWResult<()> {
        if self.finished.get() {
            return Ok(());
        }
        let res = self
            .finish_rx
            .recv()
            .map_err(|_| PipewireError::WorkerDisconnected)?;
        if res.is_ok() {
            self.finished.set(true);
        }
        res
    }
}

impl Drop for ManagedStream {
    fn drop(&mut self) {
        let node_id = self.node_id;
        let _ = self.worker.post(move |w| w.destroy_stream(node_id));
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
        finish_tx: Sender<PWResult<()>>,
    ) -> PWResult<NodeId> {
        self.call(move |w, responder| {
            if let Err(err) =
                create_playback_stream(w, config, source, finish_tx, responder.clone())
            {
                let _ = responder.send(Err(err));
            }
        })?
    }
}

/// Holds a stream and its listener until PipeWire assigns a `NodeId` and the
/// stream can be promoted into [`crate::Graph`].
pub(crate) struct PendingStream {
    // Listener MUST be declared before stream so Rust drops it first.
    pub(crate) listener: StreamListener<()>,
    pub(crate) stream: StreamRc,
    pub(crate) playing: Rc<Cell<bool>>,
    failed: bool,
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

    pub(crate) fn insert(
        &mut self,
        id: u64,
        stream: StreamRc,
        listener: StreamListener<()>,
        playing: Rc<Cell<bool>>,
    ) {
        self.entries.insert(
            id,
            PendingStream {
                listener,
                stream,
                playing,
                failed: false,
            },
        );
    }

    pub(crate) fn take(&mut self, id: u64) -> Option<PendingStream> {
        self.entries.remove(&id)
    }

    /// Marks `id` as failed if it is still pending and not already marked.
    /// Returns `true` only on the first failure transition.
    pub(crate) fn mark_failed(&mut self, id: u64) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        if entry.failed {
            return false;
        }
        entry.failed = true;
        true
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }
}

/// Creates, registers, and connects a PipeWire audio playback stream on the
/// worker thread. Synchronous setup errors are returned immediately; once
/// connected, `responder` is resolved asynchronously from `state_changed`.
pub(crate) fn create_playback_stream(
    worker: &Worker,
    config: StreamConfig,
    mut audio_source: Box<dyn AudioSource>,
    stream_finished_tx: Sender<PWResult<()>>,
    responder: Sender<PWResult<NodeId>>,
) -> PWResult<()> {
    let audio_info = audio_source.audio_spec().to_spa_audio_info();
    let num_channels = audio_info.channels();

    let props = build_stream_properties(num_channels);
    let stream = StreamRc::new(worker.core().clone(), &config.name, props)
        .map_err(|e| PipewireError::StreamCreation(e.to_string()))?;

    let format_pod = serialize_audio_format_pod(&audio_info)?;

    let pending_id = worker.state().borrow_mut().pending_streams.alloc_id();
    let worker_ = worker.clone();
    let autoplay = config.autoplay;
    let playing = Rc::new(Cell::new(autoplay));
    let playing_ = Rc::clone(&playing);
    let mut eof_tx = Some(stream_finished_tx.clone());
    let mut error_tx = Some(stream_finished_tx);
    let listener = stream
        .add_local_listener()
        .state_changed(move |stream, _, old, new| {
            handle_stream_state_change(
                &worker_,
                pending_id,
                autoplay,
                &responder,
                &mut error_tx,
                stream,
                old,
                new,
            );
        })
        .process(move |stream, _| {
            process_audio_buffer(
                stream,
                audio_source.as_mut(),
                num_channels,
                &playing_,
                &mut eof_tx,
            );
        })
        .register()
        .map_err(|err| {
            PipewireError::StreamCreation(format!("failed to register stream listener: {err}"))
        })?;

    worker.state().borrow_mut().pending_streams.insert(
        pending_id,
        stream.clone(),
        listener,
        playing,
    );

    if let Err(err) = connect_playback_stream(&stream, &config, &format_pod) {
        worker
            .state()
            .borrow_mut()
            .pending_streams
            .remove(pending_id);
        return Err(err);
    }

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

#[allow(clippy::too_many_arguments)]
fn handle_stream_state_change(
    worker: &Worker,
    pending_id: u64,
    autoplay: bool,
    responder: &Sender<PWResult<NodeId>>,
    error_tx: &mut Option<Sender<PWResult<()>>>,
    stream: &Stream,
    old: StreamState,
    new: StreamState,
) {
    match new {
        StreamState::Streaming if old == StreamState::Paused && stream.node_id() != ID_ANY => {
            let pending = worker.state().borrow_mut().pending_streams.take(pending_id);
            if let Some(PendingStream {
                listener,
                stream: stream_rc,
                playing,
                failed: false,
            }) = pending
            {
                let node_id = NodeId(stream.node_id());
                {
                    let mut state = worker.state().borrow_mut();
                    state
                        .graph_mut()
                        .insert_stream(node_id, stream_rc, listener, playing);
                    state.mark_dirty();
                }
                if !autoplay {
                    let _ = stream.set_active(false);
                }
                worker.respond_synced(responder.clone(), Ok(node_id));
            }
        }
        StreamState::Error(err_msg) => {
            if !fail_pending_stream(worker, pending_id, responder, err_msg.clone()) {
                let raw_id = stream.node_id();
                error!("pipewire stream {raw_id} error: {err_msg}");
                if let Some(tx) = error_tx.take() {
                    let _ = tx.send(Err(PipewireError::StreamError(err_msg)));
                }
                if raw_id != ID_ANY {
                    defer_destroy_stream(worker, NodeId(raw_id));
                }
            }
        }
        StreamState::Unconnected if old != StreamState::Unconnected => {
            let was_pending = fail_pending_stream(
                worker,
                pending_id,
                responder,
                "stream disconnected unexpectedly during setup".into(),
            );
            if !was_pending && stream.node_id() != ID_ANY {
                defer_destroy_stream(worker, NodeId(stream.node_id()));
            }
        }
        _ => {}
    }
}

/// Defers removing a promoted stream from [`crate::Graph`] until after
/// `state_changed` returns, avoiding dropping its listener while executing.
fn defer_destroy_stream(worker: &Worker, node_id: NodeId) {
    let worker_ = worker.clone();
    let _ = worker.sync_barrier(move || {
        worker_.destroy_stream(node_id);
    });
}

/// Sends a setup error once if the stream is still pending and defers dropping
/// its listener until after `state_changed` returns. Returns `true` if the
/// stream was still pending.
fn fail_pending_stream(
    worker: &Worker,
    pending_id: u64,
    responder: &Sender<PWResult<NodeId>>,
    message: String,
) -> bool {
    let was_pending = worker
        .state()
        .borrow_mut()
        .pending_streams
        .mark_failed(pending_id);
    if !was_pending {
        return false;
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
    true
}

fn process_audio_buffer(
    stream: &Stream,
    audio_source: &mut dyn AudioSource,
    num_channels: u32,
    playing: &Cell<bool>,
    stream_finished_tx: &mut Option<Sender<PWResult<()>>>,
) {
    let Some(mut buf) = stream.dequeue_buffer() else {
        return;
    };
    let data = &mut buf.datas_mut()[0];
    let Some(samples_slice) = data.data() else {
        return;
    };

    let (prefix, f32_samples_slice, suffix) = unsafe { samples_slice.align_to_mut::<f32>() };
    if !prefix.is_empty() || !suffix.is_empty() {
        error!("slice of u8 is not properly aligned or sized for f32");
        return;
    }

    let channels = num_channels as usize;
    let usable_len = (f32_samples_slice.len() / channels) * channels;
    let usable_slice = &mut f32_samples_slice[..usable_len];

    if !playing.get() {
        usable_slice.fill(0.0);
    } else {
        match audio_source.read_samples(usable_slice) {
            ReadStatus::Samples(n) => {
                usable_slice[n..].fill(0.0);
            }
            ReadStatus::Underrun => {
                usable_slice.fill(0.0);
            }
            ReadStatus::Finished => {
                usable_slice.fill(0.0);
                if let Some(tx) = stream_finished_tx.take() {
                    let _ = tx.send(Ok(()));
                }
            }
        }
    }

    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = (size_of::<f32>() as u32 * num_channels) as i32;
    *chunk.size_mut() = (usable_len * size_of::<f32>()) as u32;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::audio_source::AudioSpec;

    struct FinishedSource {
        spec: AudioSpec,
        calls: Arc<AtomicUsize>,
    }
    impl AudioSource for FinishedSource {
        fn audio_spec(&self) -> &AudioSpec {
            &self.spec
        }
        fn read_samples(&mut self, _buf: &mut [f32]) -> ReadStatus {
            self.calls.fetch_add(1, Ordering::Relaxed);
            ReadStatus::Finished
        }
    }

    struct InfiniteSilentSource(AudioSpec);
    impl AudioSource for InfiniteSilentSource {
        fn audio_spec(&self) -> &AudioSpec {
            &self.0
        }
        fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
            buf.fill(0.0);
            ReadStatus::Samples(buf.len())
        }
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn eof_sends_single_finish_signal_and_wait_is_idempotent() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = PipewireClient::new_synced("pw-client-test-eof").unwrap();
        let stream = client
            .stream_builder(Box::new(FinishedSource {
                spec: AudioSpec::stereo(48_000),
                calls: Arc::clone(&calls),
            }))
            .with_name("pw-client-test-eof-stream")
            .with_autoconnect(true)
            .with_autoplay(true)
            .build()
            .unwrap();

        stream.wait_until_finished().unwrap();
        // Calling wait_until_finished() again after EOF must not block.
        stream.wait_until_finished().unwrap();

        thread::sleep(Duration::from_millis(300));

        let mut extra = 0usize;
        while stream.finish_rx.try_recv().is_ok() {
            extra += 1;
        }
        assert!(calls.load(Ordering::Relaxed) >= 1);
        assert_eq!(extra, 0, "expected single EOF signal, got {} extra", extra);
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn runtime_stream_error_unblocks_wait_until_finished() {
        let client = PipewireClient::new_synced("pw-client-test-err").unwrap();
        let stream = client
            .stream_builder(Box::new(InfiniteSilentSource(AudioSpec::stereo(48_000))))
            .with_name("pw-client-test-err-stream")
            .with_autoconnect(true)
            .with_autoplay(true)
            .build()
            .unwrap();

        let node_id = stream.node_id();
        client
            .call(move |w, tx| {
                let s = w.graph().get_stream(node_id).cloned().unwrap();
                unsafe {
                    pipewire::sys::pw_stream_set_error(
                        s.as_raw_ptr(),
                        -5,
                        c"simulated runtime error".as_ptr(),
                    );
                }
                let _ = tx.send(());
            })
            .unwrap();

        let res = stream.finish_rx.recv_timeout(Duration::from_millis(500));
        assert!(
            matches!(res, Ok(Err(PipewireError::StreamError(ref msg))) if msg == "simulated runtime error"),
            "expected StreamError, got {res:?}"
        );
    }
}
