//! Ordering rules for the tool calls of one round.
//!
//! A model may ask for several calls in one turn, and the agent loop starts
//! each one as soon as its arguments are final. What may overlap is decided by
//! the call's access set (`crate::tools::plan`): independent reads and writes
//! run together, calls that touch the same path or store take turns, and a
//! shell command (exclusive) waits for everything in flight and blocks what is
//! queued behind it.
//!
//! The scheduler only decides *when* a call may start; the agent loop owns the
//! tasks and the permission gate.

use std::collections::VecDeque;

use crate::tools::plan::Step;

#[derive(Debug)]
struct Queued {
    /// Position of the call in the round's call list.
    index: usize,
    step: Step,
}

/// Queue of calls waiting for their turn.
///
/// Calls start in model order unless an earlier one is blocked: an independent
/// read may overtake a write waiting for its file, but nothing overtakes an
/// exclusive call (that would make a shell command run beside another tool).
#[derive(Debug, Default)]
pub(crate) struct ToolSchedule {
    queue: VecDeque<Queued>,
    running: Vec<(usize, Step)>,
}

impl ToolSchedule {
    /// Add one call and return the indices that may start immediately.
    pub(crate) fn enqueue(&mut self, index: usize, step: Step) -> Vec<usize> {
        self.queue.push_back(Queued { index, step });
        self.pump()
    }

    /// Mark one running call as finished and return newly runnable indices.
    pub(crate) fn finished(&mut self, index: usize) -> Vec<usize> {
        self.running.retain(|(running, _)| *running != index);
        self.pump()
    }

    /// Start whatever the current state allows.
    pub(crate) fn pump(&mut self) -> Vec<usize> {
        let mut ready = Vec::new();
        let mut waiting: VecDeque<Queued> = VecDeque::new();
        while let Some(queued) = self.queue.pop_front() {
            let blocked = self
                .running
                .iter()
                .any(|(_, step)| !queued.step.can_overlap(step));
            if blocked {
                let exclusive = queued.step.exclusive;
                waiting.push_back(queued);
                if exclusive {
                    // A command that owns the machine is a barrier: calls the
                    // model emitted after it must not run before it.
                    waiting.extend(self.queue.drain(..));
                    break;
                }
                continue;
            }
            self.running.push((queued.index, queued.step));
            ready.push(queued.index);
        }
        self.queue = waiting;
        ready
    }

    /// Number of calls currently in flight (tests).
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        self.running.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{plan, registry};
    use harness_llm::ToolCall;

    fn step(name: &str, arguments: &str) -> Step {
        plan::plan(&ToolCall::new("call", name, arguments.to_string()), false)
    }

    fn read(path: &str) -> Step {
        step("read", &format!(r#"{{"path":"{path}"}}"#))
    }

    fn write(path: &str) -> Step {
        step("write", &format!(r#"{{"path":"{path}"}}"#))
    }

    fn bash() -> Step {
        step("bash", r#"{"command":"make"}"#)
    }

    #[test]
    fn independent_calls_start_together() {
        let mut schedule = ToolSchedule::default();
        assert_eq!(schedule.enqueue(0, read("a.md")), vec![0]);
        assert_eq!(schedule.enqueue(1, read("b.md")), vec![1]);
        assert_eq!(schedule.enqueue(2, write("c.md")), vec![2]);
        assert_eq!(schedule.running(), 3);
    }

    #[test]
    fn a_write_waits_for_its_own_path_but_not_others() {
        let mut schedule = ToolSchedule::default();
        assert_eq!(schedule.enqueue(0, write("a.md")), vec![0]);
        assert!(
            schedule.enqueue(1, write("a.md")).is_empty(),
            "the same file must not be written twice at once"
        );
        assert_eq!(
            schedule.enqueue(2, write("b.md")),
            vec![2],
            "an independent file may proceed"
        );
        assert_eq!(
            schedule.finished(0),
            vec![1],
            "the queued write starts when the first one finishes"
        );
    }

    #[test]
    fn a_read_waits_for_a_write_of_the_same_path() {
        let mut schedule = ToolSchedule::default();
        schedule.enqueue(0, write("a.md"));
        assert!(schedule.enqueue(1, read("a.md")).is_empty());
        assert_eq!(schedule.finished(0), vec![1]);
    }

    #[test]
    fn a_shell_command_runs_alone() {
        let mut schedule = ToolSchedule::default();
        schedule.enqueue(0, read("a.md"));
        assert!(
            schedule.enqueue(1, bash()).is_empty(),
            "a command waits for running calls"
        );
        assert_eq!(schedule.finished(0), vec![1]);
        assert!(schedule.enqueue(2, read("b.md")).is_empty());
        assert_eq!(
            schedule.finished(1),
            vec![2],
            "nothing runs beside the command"
        );
    }

    #[test]
    fn calls_after_an_exclusive_one_do_not_overtake_it() {
        let mut schedule = ToolSchedule::default();
        schedule.enqueue(0, read("a.md"));
        assert!(schedule.enqueue(1, bash()).is_empty());
        assert!(
            schedule.enqueue(2, read("b.md")).is_empty(),
            "a read queued behind the command must wait for it"
        );
        assert_eq!(schedule.finished(0), vec![1]);
        assert_eq!(schedule.finished(1), vec![2]);
    }

    #[test]
    fn a_blocked_call_does_not_block_an_independent_one() {
        let mut schedule = ToolSchedule::default();
        schedule.enqueue(0, write("a.md"));
        assert!(schedule.enqueue(1, write("a.md")).is_empty());
        assert_eq!(
            schedule.enqueue(2, read("b.md")),
            vec![2],
            "an unrelated read may overtake the blocked write"
        );
    }

    #[test]
    fn finishing_an_unknown_index_is_harmless() {
        let mut schedule = ToolSchedule::default();
        schedule.enqueue(0, read("a.md"));
        assert!(schedule.finished(99).is_empty());
        assert_eq!(schedule.running(), 1);
    }

    #[test]
    fn every_registered_tool_has_a_plan() {
        for name in registry::names() {
            let plan = plan::plan(&ToolCall::new("call", name, "{}"), false);
            // A path tool with no path is exclusive; stores and shells too.
            assert!(
                plan.exclusive
                    || !plan.reads.is_empty()
                    || !plan.writes.is_empty()
                    || name == "web_fetch"
                    || name == "web_search",
                "{name} has no access classification: {plan:?}"
            );
        }
    }
}
