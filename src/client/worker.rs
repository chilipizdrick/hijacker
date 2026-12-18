use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc::Sender,
};

use pipewire::{
    channel,
    context::ContextRc,
    core::{self, CoreRc},
    main_loop::MainLoopRc,
    properties::properties,
    proxy::ProxyT,
    registry::{self, GlobalObject, RegistryRc},
    spa::utils::dict::DictRef,
};

use super::{
    PWResult, PipewireError,
    graph::{Graph, LinkId, NodeId, PortId},
    stream::PendingStreams,
    sync_engine::SyncEngine,
};

#[derive(Default)]
pub struct WorkerState {
    graph: Graph,
    sync_engine: SyncEngine,
    pub(crate) pending_streams: PendingStreams,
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
}

pub(crate) type SharedWorkerState = Rc<RefCell<WorkerState>>;

pub type WorkerTask = Box<dyn FnOnce(&Worker) + Send>;

#[derive(Clone)]
pub struct Worker {
    mainloop: MainLoopRc,
    core: CoreRc,
    registry: RegistryRc,
    state: SharedWorkerState,
}

impl Worker {
    pub(crate) fn new(client_name: String) -> Result<Self, pipewire::Error> {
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
        task_rx: channel::Receiver<WorkerTask>,
        ready_tx: Sender<PWResult<()>>,
    ) {
        let _reg_listener = self.setup_registry_listener();
        let _core_listener = self.setup_core_listener();

        let self_ = self.clone();
        let _task_listener = task_rx.attach(self.mainloop.loop_(), move |task| task(&self_));

        let _ = ready_tx.send(Ok(()));

        self.mainloop.run();
    }

    pub(crate) fn quit(&self) {
        self.mainloop.quit();
    }

    pub(crate) fn core(&self) -> &CoreRc {
        &self.core
    }

    pub(crate) fn state(&self) -> &SharedWorkerState {
        &self.state
    }

    pub(crate) fn set_stream_state(&self, node_id: NodeId, playing: bool) {
        let stream = self.state.borrow().graph.get_stream(node_id).cloned();
        if let Some(stream) = stream {
            let _ = stream.set_active(playing);
        }
    }

    pub(crate) fn destroy_stream(&self, node_id: NodeId) {
        self.state.borrow_mut().graph.remove_stream(node_id);
    }

    pub(crate) fn sync_barrier(
        &self,
        callback: impl FnOnce() + 'static,
    ) -> Result<(), pipewire::Error> {
        self.state
            .borrow_mut()
            .sync_engine
            .sync_barrier(&self.core, callback)
    }

    /// Sends `Err(err)` immediately, or waits until all pending PipeWire
    /// requests and graph proxy bindings have settled before sending `Ok(value)`.
    pub(crate) fn respond_synced<T: 'static>(
        &self,
        responder: Sender<PWResult<T>>,
        res: PWResult<T>,
    ) {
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
    pub(crate) fn sync_until_settled(&self, on_done: impl FnOnce(PWResult<()>) + 'static) {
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

        if let Err(err) = sync_res {
            let cb = on_done.borrow_mut().take();
            if let Some(cb) = cb {
                cb(Err(PipewireError::Core(err)));
            }
        }
    }

    fn setup_core_listener(&self) -> core::Listener {
        let state = Rc::clone(&self.state);
        self.core
            .add_listener_local()
            .done(move |id, seq| {
                // Bind `cb` in a separate statement so `RefMut<WorkerState>` is
                // dropped before invoking `cb()`, which may re-borrow `state`.
                let cb = state.borrow_mut().sync_engine.take_done_callback(id, seq);
                if let Some(cb) = cb {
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

    pub(crate) fn handle_create_link(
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

    pub(crate) fn handle_destroy_link(&self, link_id: LinkId) -> PWResult<()> {
        self.state.borrow_mut().graph.remove_owned_link(link_id);

        self.registry
            .destroy_global(link_id.0)
            .into_result()
            .map_err(|_| PipewireError::LinkDestruction)?;

        self.state.borrow_mut().mark_dirty();
        Ok(())
    }
}
