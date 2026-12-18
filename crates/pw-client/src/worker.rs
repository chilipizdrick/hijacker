use std::{
    cell::{Cell, Ref, RefCell},
    io,
    rc::{Rc, Weak},
    sync::{
        Once,
        mpsc::{Receiver, Sender},
    },
};

use log::error;
use pipewire::{
    channel,
    context::ContextRc,
    core::{self, CoreRc, PW_ID_CORE},
    link::Link,
    main_loop::MainLoopRc,
    properties::properties,
    proxy::{ProxyListener, ProxyT},
    registry::{self, GlobalObject, RegistryRc},
    spa::utils::dict::DictRef,
};

use super::{
    LinkToggleResult, PWResult, PipewireError,
    graph::{Graph, LinkId, NodeId, PortId},
    stream::PendingStreams,
    sync_engine::SyncEngine,
};

static PW_INIT: Once = Once::new();

#[derive(Default)]
pub(crate) struct WorkerState {
    graph: Graph,
    sync_engine: SyncEngine,
    pub(crate) pending_streams: PendingStreams,
}

impl WorkerState {
    pub(crate) fn graph(&self) -> &Graph {
        &self.graph
    }

    pub(crate) fn graph_mut(&mut self) -> &mut Graph {
        &mut self.graph
    }

    /// Marks that an asynchronous PipeWire request (such as binding a proxy or
    /// querying params) was issued and must be waited on by the next sync barrier.
    pub(crate) fn mark_dirty(&mut self) {
        self.sync_engine.mark_dirty();
    }
}

pub(crate) type SharedWorkerState = Rc<RefCell<WorkerState>>;

pub(crate) type WorkerTask = Box<dyn FnOnce(&Worker) + Send>;

#[derive(Clone)]
pub struct Worker {
    mainloop: MainLoopRc,
    core: CoreRc,
    registry: RegistryRc,
    state: SharedWorkerState,
}

/// Non-owning handle to [`Worker`] for SPA listeners stored inside [`WorkerState`],
/// preventing `Rc` reference cycles back to `WorkerState`.
#[derive(Clone)]
pub(crate) struct WeakWorker {
    mainloop: MainLoopRc,
    core: CoreRc,
    registry: RegistryRc,
    state: Weak<RefCell<WorkerState>>,
}

impl WeakWorker {
    pub(crate) fn upgrade(&self) -> Option<Worker> {
        Some(Worker {
            mainloop: self.mainloop.clone(),
            core: self.core.clone(),
            registry: self.registry.clone(),
            state: self.state.upgrade()?,
        })
    }
}

impl Worker {
    pub(crate) fn new(client_name: String) -> Result<Self, pipewire::Error> {
        PW_INIT.call_once(pipewire::init);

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

    pub(crate) fn run(
        self,
        task_rx: Receiver<WorkerTask>,
        wake_rx: channel::Receiver<()>,
        ready_tx: Sender<PWResult<()>>,
    ) {
        let _reg_listener = self.setup_registry_listener();
        let _core_listener = self.setup_core_listener();

        let self_ = self.clone();
        let _wake_listener = wake_rx.attach(self.mainloop.loop_(), move |()| {
            while let Ok(task) = task_rx.try_recv() {
                task(&self_);
            }
        });

        let _ = ready_tx.send(Ok(()));

        self.mainloop.run();

        // Drop all graph proxies, stream listeners, and pending sync callbacks
        // outside the RefMut borrow so callers unblock immediately on worker exit.
        let _ = std::mem::take(&mut *self.state.borrow_mut());
    }

    pub(crate) fn downgrade(&self) -> WeakWorker {
        WeakWorker {
            mainloop: self.mainloop.clone(),
            core: self.core.clone(),
            registry: self.registry.clone(),
            state: Rc::downgrade(&self.state),
        }
    }

    pub(crate) fn quit(&self) {
        self.mainloop.quit();
    }

    /// Returns a reference to the underlying PipeWire [`CoreRc`].
    pub fn core(&self) -> &CoreRc {
        &self.core
    }

    /// Returns a reference to the underlying PipeWire [`RegistryRc`].
    pub fn registry(&self) -> &RegistryRc {
        &self.registry
    }

    /// Borrows a read-only view of the live PipeWire [`Graph`].
    pub fn graph(&self) -> Ref<'_, Graph> {
        Ref::map(self.state.borrow(), |s| s.graph())
    }

    /// Marks that an asynchronous PipeWire request was issued on [`Self::core`]
    /// or [`Self::registry`] and must be waited on by the next sync barrier.
    pub fn mark_dirty(&self) {
        self.state.borrow_mut().mark_dirty();
    }

    pub(crate) fn state(&self) -> &SharedWorkerState {
        &self.state
    }

    pub(crate) fn set_stream_state(&self, node_id: NodeId, playing: bool) {
        let stream = self
            .state
            .borrow()
            .graph
            .set_stream_playing(node_id, playing);
        if let Some(stream) = stream {
            let _ = stream.set_active(playing);
        }
    }

    pub(crate) fn destroy_stream(&self, node_id: NodeId) {
        self.state.borrow_mut().graph.remove_stream(node_id);
    }

    /// Issues a single `core.sync(0)` round-trip and invokes `callback` when
    /// the matching `core::done` event arrives.
    pub fn sync_barrier(&self, callback: impl FnOnce() + 'static) -> Result<(), pipewire::Error> {
        self.sync_barrier_with(move |_| callback())
    }

    pub(crate) fn sync_barrier_with(
        &self,
        callback: impl FnOnce(&Worker) + 'static,
    ) -> Result<(), pipewire::Error> {
        self.state
            .borrow_mut()
            .sync_engine
            .sync_barrier(&self.core, callback)
    }

    /// Sends `Err(err)` immediately, or waits until all pending PipeWire
    /// requests and graph proxy bindings have settled before sending `Ok(value)`.
    pub fn respond_synced<T: 'static>(&self, responder: Sender<PWResult<T>>, res: PWResult<T>) {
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
    pub fn sync_until_settled(&self, on_done: impl FnOnce(PWResult<()>) + 'static) {
        self.sync_until_settled_with(move |_, res| on_done(res));
    }

    pub(crate) fn sync_until_settled_with(
        &self,
        on_done: impl FnOnce(&Worker, PWResult<()>) + 'static,
    ) {
        let gen_before = self.state.borrow().sync_engine.generation();
        let seq = match self.core.sync(0) {
            Ok(seq) => seq,
            Err(err) => {
                on_done(self, Err(PipewireError::Core(err)));
                return;
            }
        };

        self.state
            .borrow_mut()
            .sync_engine
            .register_sync_callback(seq, move |w| {
                let settled = w.state.borrow().sync_engine.generation() == gen_before;
                if !settled {
                    w.sync_until_settled_with(on_done);
                } else {
                    on_done(w, Ok(()));
                }
            });
    }

    fn setup_core_listener(&self) -> core::Listener {
        let self_ = self.clone();
        let mainloop = self.mainloop.clone();
        self.core
            .add_listener_local()
            .done(move |id, seq| {
                // Bind `cb` in a separate statement so `RefMut<WorkerState>` is
                // dropped before invoking `cb(&self_)`, which may re-borrow `state`.
                let cb = self_
                    .state
                    .borrow_mut()
                    .sync_engine
                    .take_done_callback(id, seq);
                if let Some(cb) = cb {
                    cb(&self_);
                }
            })
            .error(move |id, seq, res, message| {
                if id == PW_ID_CORE {
                    error!("pipewire core error (seq {seq}, res {res}): {message}");
                    if is_fatal_core_error(res) {
                        mainloop.quit();
                    }
                } else {
                    error!("pipewire object {id} error (seq {seq}, res {res}): {message}");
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

    pub(crate) fn handle_create_link(
        &self,
        out_port: PortId,
        in_port: PortId,
        linger: bool,
        responder: Sender<PWResult<LinkId>>,
    ) {
        self.create_links_batch(&[(out_port, in_port)], linger, move |res| {
            let res = res.and_then(|mut ids| {
                ids.pop()
                    .ok_or_else(|| PipewireError::LinkCreation("link was not created".into()))
            });
            let _ = responder.send(res);
        });
    }

    pub(crate) fn handle_link_nodes(
        &self,
        src: NodeId,
        dst: NodeId,
        linger: bool,
        responder: Sender<PWResult<Vec<LinkId>>>,
    ) {
        self.link_nodes_with(src, dst, linger, move |res| {
            let _ = responder.send(res);
        });
    }

    fn link_nodes_with(
        &self,
        src: NodeId,
        dst: NodeId,
        linger: bool,
        on_done: impl FnOnce(PWResult<Vec<LinkId>>) + 'static,
    ) {
        let pairs = self
            .state
            .borrow()
            .graph
            .models()
            .missing_port_pairs(src, dst);
        self.create_links_batch(&pairs, linger, on_done);
    }

    fn links_between_ids(&self, src: NodeId, dst: NodeId) -> Vec<LinkId> {
        self.state
            .borrow()
            .graph
            .models()
            .links_between(src, dst)
            .into_iter()
            .map(|l| l.id)
            .collect()
    }

    fn create_links_batch(
        &self,
        pairs: &[(PortId, PortId)],
        linger: bool,
        on_done: impl FnOnce(PWResult<Vec<LinkId>>) + 'static,
    ) {
        if pairs.is_empty() {
            on_done(Ok(Vec::new()));
            return;
        }

        struct PendingLink {
            // Listener MUST be declared before proxy so Rust drops it first.
            listener: ProxyListener,
            proxy: Link,
            bound_id: Rc<Cell<Option<LinkId>>>,
            error_msg: Rc<RefCell<Option<String>>>,
        }

        let mut pending = Vec::with_capacity(pairs.len());
        let mut create_err: Option<PipewireError> = None;
        for (out_port, in_port) in pairs {
            let props = properties! {
                "link.output.port" => out_port.0.to_string(),
                "link.input.port" => in_port.0.to_string(),
                "object.linger" => if linger { "1" } else { "0" },
            };

            let proxy = match self.core.create_object::<Link>("link-factory", &props) {
                Ok(p) => p,
                Err(e) => {
                    create_err = Some(PipewireError::LinkCreation(e.to_string()));
                    break;
                }
            };

            let bound_id = Rc::new(Cell::new(None));
            let error_msg = Rc::new(RefCell::new(None));

            let bound_id_ = Rc::clone(&bound_id);
            let error_msg_ = Rc::clone(&error_msg);
            let listener = proxy
                .upcast_ref()
                .add_listener_local()
                .bound(move |global_id| {
                    bound_id_.set(Some(LinkId(global_id)));
                })
                .error(move |_seq, res, message| {
                    *error_msg_.borrow_mut() = Some(format!("{message} (code {res})"));
                })
                .register();

            pending.push(PendingLink {
                listener,
                proxy,
                bound_id,
                error_msg,
            });
        }

        if pending.is_empty() {
            on_done(Err(create_err.unwrap_or_else(|| {
                PipewireError::LinkCreation("link was not created".into())
            })));
            return;
        }

        self.state.borrow_mut().mark_dirty();

        self.sync_until_settled_with(move |w, sync_res| {
            let mut created = Vec::with_capacity(pending.len());
            let mut proxies_to_own = Vec::new();
            let mut first_err: Option<PipewireError> = create_err.or(sync_res.err());

            for item in pending {
                // Drop the temporary proxy listener before storing or dropping the proxy.
                drop(item.listener);

                if let Some(err) = item.error_msg.borrow_mut().take() {
                    first_err.get_or_insert(PipewireError::LinkCreation(err));
                    continue;
                }

                match item.bound_id.get() {
                    Some(link_id) => {
                        created.push(link_id);
                        if !linger {
                            proxies_to_own.push((link_id, item.proxy));
                        }
                    }
                    None => {
                        first_err.get_or_insert_with(|| {
                            PipewireError::LinkCreation("link was not bound by server".into())
                        });
                    }
                }
            }

            if let Some(err) = first_err {
                // Non-lingering proxies drop here and are destroyed automatically.
                // Lingering links that already bound must be explicitly rolled back.
                if linger && !created.is_empty() {
                    for link_id in created {
                        let _ = w.registry.destroy_global(link_id.0);
                    }
                    w.state.borrow_mut().mark_dirty();
                    w.sync_until_settled(move |_| on_done(Err(err)));
                } else {
                    on_done(Err(err));
                }
                return;
            }

            if !proxies_to_own.is_empty() {
                let mut state = w.state.borrow_mut();
                for (link_id, proxy) in proxies_to_own {
                    state.graph.insert_owned_link(link_id, proxy);
                }
            }

            on_done(Ok(created));
        });
    }

    pub(crate) fn handle_destroy_link(&self, link_id: LinkId, responder: Sender<PWResult<()>>) {
        let res = self.destroy_links_batch(&[link_id]);
        self.respond_synced(responder, res);
    }

    pub(crate) fn handle_unlink_nodes(
        &self,
        src: NodeId,
        dst: NodeId,
        responder: Sender<PWResult<usize>>,
    ) {
        let link_ids = self.links_between_ids(src, dst);
        if link_ids.is_empty() {
            let _ = responder.send(Ok(0));
            return;
        }

        let res = self.destroy_links_batch(&link_ids).map(|()| link_ids.len());
        self.respond_synced(responder, res);
    }

    pub(crate) fn handle_toggle_link_nodes(
        &self,
        src: NodeId,
        dst: NodeId,
        linger: bool,
        responder: Sender<PWResult<LinkToggleResult>>,
    ) {
        let existing_ids = self.links_between_ids(src, dst);
        if !existing_ids.is_empty() {
            let res = self
                .destroy_links_batch(&existing_ids)
                .map(|()| LinkToggleResult::Unlinked(existing_ids.len()));
            self.respond_synced(responder, res);
        } else {
            self.link_nodes_with(src, dst, linger, move |res| {
                let _ = responder.send(res.map(LinkToggleResult::Linked));
            });
        }
    }

    fn destroy_links_batch(&self, link_ids: &[LinkId]) -> PWResult<()> {
        let external = self
            .state
            .borrow_mut()
            .graph
            .take_external_links_to_destroy(link_ids);

        for link_id in external {
            self.registry
                .destroy_global(link_id.0)
                .into_result()
                .map_err(|_| PipewireError::LinkDestruction)?;
        }

        self.state.borrow_mut().mark_dirty();
        Ok(())
    }
}

fn is_fatal_core_error(res: i32) -> bool {
    let Some(errno) = res.checked_neg().filter(|&e| e > 0) else {
        return false;
    };
    matches!(
        io::Error::from_raw_os_error(errno).kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PipewireClient;
    use crate::audio_source::{AudioSource, AudioSpec, ReadStatus};
    use crate::graph::Direction;

    struct SilentSource(AudioSpec);
    impl AudioSource for SilentSource {
        fn audio_spec(&self) -> &AudioSpec {
            &self.0
        }
        fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
            buf.fill(0.0);
            ReadStatus::Samples(buf.len())
        }
    }

    #[test]
    fn fatal_core_error_classification() {
        assert!(is_fatal_core_error(-32));
        assert!(is_fatal_core_error(-104));
        assert!(!is_fatal_core_error(0));
        assert!(!is_fatal_core_error(1));
        assert!(!is_fatal_core_error(-2));
        assert!(!is_fatal_core_error(-22));
        assert!(!is_fatal_core_error(i32::MIN));
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn create_links_batch_rolls_back_lingering_links_on_partial_failure() {
        let client = PipewireClient::new_synced("pw-client-test-batch").unwrap();
        let stream = client
            .stream_builder(Box::new(SilentSource(AudioSpec::stereo(48_000))))
            .with_name("pw-client-test-batch-stream")
            .with_autoconnect(true)
            .with_autoplay(false)
            .build()
            .unwrap();

        let snapshot = client.snapshot().unwrap();
        let out_port = snapshot
            .ports_for_node(stream.node_id(), Direction::Out)
            .into_iter()
            .find(|p| p.is_audio())
            .expect("stream should have audio output port")
            .id;

        let existing_targets: std::collections::HashSet<PortId> = snapshot
            .links
            .values()
            .filter(|l| l.output_port == out_port)
            .map(|l| l.input_port)
            .collect();

        let in_port = snapshot
            .nodes
            .values()
            .filter(|n| n.is_audio_sink())
            .flat_map(|n| snapshot.ports_for_node(n.id, Direction::In))
            .find(|p| p.is_audio() && !existing_targets.contains(&p.id))
            .expect("system should have an unlinked audio sink input port")
            .id;

        let res: PWResult<Vec<LinkId>> = client
            .call(move |w, tx| {
                w.create_links_batch(
                    &[(out_port, in_port), (PortId(999_999), PortId(999_998))],
                    true,
                    move |r| {
                        let _ = tx.send(r);
                    },
                );
            })
            .unwrap();

        assert!(
            res.is_err(),
            "expected batch to fail due to invalid port pair"
        );

        client.sync().unwrap();
        let after = client.snapshot().unwrap();
        let leaked: Vec<LinkId> = after
            .links
            .values()
            .filter(|l| l.output_port == out_port && l.input_port == in_port)
            .map(|l| l.id)
            .collect();

        for id in &leaked {
            let _ = client.destroy_link(*id);
        }

        assert!(
            leaked.is_empty(),
            "lingering link leaked after batch failure: {leaked:?}"
        );
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn public_worker_api_exposes_core_registry_and_graph() {
        let client = PipewireClient::new_synced("pw-client-test-worker-api").unwrap();
        let global_count = client
            .call(|w, tx| {
                let _core = w.core();
                let _registry = w.registry();
                let count = w.graph().global_objects().len();
                let _ = tx.send(count);
            })
            .unwrap();
        assert!(global_count > 0);
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn pending_sync_callback_drops_on_client_drop_without_cycle_leak() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        {
            let client = PipewireClient::new_synced("pw-client-test-no-leak").unwrap();
            let flag = DropFlag(Arc::clone(&dropped));
            client
                .post(move |w| {
                    w.sync_until_settled(move |_| {
                        let _keep = flag;
                    });
                })
                .unwrap();
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "pending sync callback leaked due to Rc reference cycle"
        );
    }

    #[test]
    #[ignore = "requires a running PipeWire daemon"]
    fn link_nodes_is_idempotent_on_already_linked_ports() {
        let client = PipewireClient::new_synced("pw-client-test-idempotent-link").unwrap();
        let stream = client
            .stream_builder(Box::new(SilentSource(AudioSpec::stereo(48_000))))
            .with_name("pw-client-test-idempotent-stream")
            .with_autoconnect(true)
            .with_autoplay(false)
            .build()
            .unwrap();

        let snap = client.snapshot().unwrap();
        let sink_id = snap
            .downstream_links(stream.node_id())
            .into_iter()
            .next()
            .expect("autoconnected stream should have downstream link")
            .input_node;

        let created = client
            .link_nodes(stream.node_id(), sink_id, false)
            .expect("re-linking already linked nodes must succeed idempotently");
        assert!(created.is_empty());
    }
}
