use std::collections::HashMap;

use pipewire::{
    core::{Core, PW_ID_CORE},
    spa::utils::result::AsyncSeq,
};

use super::{graph::GraphSyncStatus, worker::Worker};

pub(crate) type SyncCallback<Ctx> = Box<dyn FnOnce(&Ctx)>;

/// Tracks PipeWire `core.sync(0)` round-trips and dirty generations inside
/// [`super::worker::WorkerState`], allowing the worker to settle across dynamic
/// proxy bindings signaled by [`super::graph::Graph`].
///
/// Callbacks receive `&Ctx` (typically `&Worker`) when invoked instead of
/// capturing owned `Worker` clones, preventing `Rc` reference cycles inside
/// `WorkerState`.
pub(crate) struct SyncEngine<Ctx = Worker> {
    pending_sync_callbacks: HashMap<i32, SyncCallback<Ctx>>,
    sync_generation: u64,
}

impl<Ctx> Default for SyncEngine<Ctx> {
    fn default() -> Self {
        Self {
            pending_sync_callbacks: HashMap::new(),
            sync_generation: 0,
        }
    }
}

impl<Ctx> SyncEngine<Ctx> {
    pub(crate) fn generation(&self) -> u64 {
        self.sync_generation
    }

    /// Marks that an asynchronous PipeWire request (such as binding a proxy or
    /// querying params) was issued and must be waited on by the next sync barrier.
    pub(crate) fn mark_dirty(&mut self) -> u64 {
        self.sync_generation = self.sync_generation.wrapping_add(1);
        self.sync_generation
    }

    /// Consumes a [`GraphSyncStatus`] returned by [`super::graph::Graph`] and
    /// advances the sync generation if an asynchronous PipeWire request was issued.
    pub(crate) fn record_graph_sync(&mut self, status: GraphSyncStatus) -> Option<u64> {
        status.needs_sync().then(|| self.mark_dirty())
    }

    /// Registers `callback` for a `core.sync(0)` sequence number already issued.
    pub(crate) fn register_sync_callback(
        &mut self,
        seq: AsyncSeq,
        callback: impl FnOnce(&Ctx) + 'static,
    ) {
        self.pending_sync_callbacks
            .insert(seq.raw(), Box::new(callback));
    }

    /// Issues a single `core.sync(0)` round-trip and stores `callback` to run
    /// once `core::done(PW_ID_CORE, seq)` arrives.
    pub(crate) fn sync_barrier(
        &mut self,
        core: &Core,
        callback: impl FnOnce(&Ctx) + 'static,
    ) -> Result<(), pipewire::Error> {
        let seq = core.sync(0)?;
        self.register_sync_callback(seq, callback);
        Ok(())
    }

    /// Removes and returns the callback matching a `core::done` event, if any.
    ///
    /// Returning the callback lets the caller release any `RefMut<WorkerState>`
    /// borrow before executing it, preventing re-entrant borrow panics when a
    /// callback schedules another sync round-trip.
    pub(crate) fn take_done_callback(
        &mut self,
        id: u32,
        seq: AsyncSeq,
    ) -> Option<SyncCallback<Ctx>> {
        if id == PW_ID_CORE {
            self.pending_sync_callbacks.remove(&seq.raw())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn sync_engine_tracks_graph_status_and_core_done() {
        let mut engine = SyncEngine::<()>::default();
        assert_eq!(engine.generation(), 0);

        assert_eq!(engine.record_graph_sync(GraphSyncStatus::Settled), None);
        assert_eq!(engine.generation(), 0);

        assert_eq!(
            engine.record_graph_sync(GraphSyncStatus::SyncNeeded),
            Some(1)
        );
        assert_eq!(engine.generation(), 1);

        let seq = AsyncSeq::from_seq(42);
        let called = Rc::new(Cell::new(false));
        let called_ = Rc::clone(&called);
        engine.register_sync_callback(seq, move |()| called_.set(true));

        // Non-core object IDs must be ignored.
        assert!(engine.take_done_callback(99, seq).is_none());

        let cb = engine
            .take_done_callback(PW_ID_CORE, seq)
            .expect("expected pending sync callback");
        cb(&());
        assert!(called.get());
        assert!(engine.take_done_callback(PW_ID_CORE, seq).is_none());
    }
}
