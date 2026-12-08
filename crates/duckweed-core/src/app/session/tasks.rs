//! Task reclamation for a session.
//!
//! A run, a compaction request and every `wait: false` sub-agent belong to the
//! session that started them. There are two boundaries:
//! - `clear`/`restore` replace the conversation and `shutdown` ends it, so the
//!   sub-agent pool is emptied completely (finished reports included): they
//!   belong to the old conversation.
//! - `cancel` keeps the conversation; it only stops children that are still
//!   running, and reports that already finished stay collectable.

use super::*;

impl SessionRuntime {
    /// Abort the run task, if one is in flight.
    pub(super) fn abort_run_task(&mut self) {
        if let Some(abort) = self.run_abort.take() {
            abort.abort();
        }
    }

    /// Abort the compaction task, if one is in flight.
    pub(super) fn abort_compact_task(&mut self) {
        if let Some(abort) = self.compact_abort.take() {
            abort.abort();
        }
    }

    /// Abort both tasks owned by this runtime and invalidate every event they
    /// may still have queued. The sub-agent pool is left alone: callers with a
    /// session boundary use [`Self::abort_session_tasks`], while `cancel` only
    /// stops the children that are still running.
    pub(super) fn abort_tasks(&mut self) {
        self.abort_run_task();
        self.abort_compact_task();
        self.bump();
    }

    /// Reclaim a whole session: abort its tasks and empty the sub-agent pool.
    ///
    /// Used when the conversation changes (`clear`/`restore`): a leftover
    /// finished report from the old conversation must never be collected into
    /// the new one. `shutdown` calls `reclaim` directly.
    pub(super) fn abort_session_tasks(&mut self) {
        self.abort_tasks();
        self.services.subagents.reclaim();
    }
}
