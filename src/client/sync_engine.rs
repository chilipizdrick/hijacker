use std::collections::HashMap;

use pipewire::{
    core::{Core, PW_ID_CORE},
    spa::utils::result::AsyncSeq,
};

use super::graph::GraphSyncStatus;

pub type SyncCallback = Box<dyn FnOnce()>;

/// Tracks PipeWire `core.sync(0)` round-trips and dirty generations inside
/// [`super::worker::WorkerState`], allowing the worker to settle across dynamic
/// proxy bindings signaled by [`super::graph::Graph`].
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

    /// Consumes a [`GraphSyncStatus`] returned by [`super::graph::Graph`] and
    /// advances the sync generation if an asynchronous PipeWire request was issued.
    pub fn record_graph_sync(&mut self, status: GraphSyncStatus) -> Option<u64> {
        status.needs_sync().then(|| self.mark_dirty())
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn sync_engine_tracks_graph_status_and_core_done() {
        let mut engine = SyncEngine::default();
        assert!(engine.is_settled());
        assert_eq!(engine.generation(), 0);

        assert_eq!(engine.record_graph_sync(GraphSyncStatus::Settled), None);
        assert!(engine.is_settled());

        assert_eq!(
            engine.record_graph_sync(GraphSyncStatus::SyncNeeded),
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
