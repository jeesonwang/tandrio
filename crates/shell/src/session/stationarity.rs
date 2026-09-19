use protocol::ToolCall;

pub(crate) const MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS: u32 = 16;
pub(crate) const NUDGE_AFTER_IDENTICAL_TOOL_CALLS: u32 = 8;
pub(crate) const MAX_CONSECUTIVE_TRUE_NOOPS: u32 = 4;

const _: () = assert!(NUDGE_AFTER_IDENTICAL_TOOL_CALLS < MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
const _: () = assert!(MAX_CONSECUTIVE_TRUE_NOOPS < NUDGE_AFTER_IDENTICAL_TOOL_CALLS);

#[derive(Default)]
pub(crate) struct IdenticalToolCallRun {
    // Hash of the previous tool-call step signature.
    last_signature_hash: Option<u64>,
    // Name of the tool in the current repeated run.
    pub tool_name: String,
    // Number of consecutive matching tool-call steps.
    pub run_len: u32,
    // Whether the current run consists of true no-op steps.
    is_true_noop_run: bool,
    // Whether the stationarity nudge has already been sent for this run.
    nudged: bool,
}

impl IdenticalToolCallRun {
    pub fn observe(&mut self, signature: &str, tool_name: &str, is_true_noop: bool) -> u32 {
        let hash = hash_step_signature(if is_true_noop {
            "\0true_noop"
        } else {
            signature
        });
        if self.last_signature_hash == Some(hash) {
            self.run_len += 1;
        } else {
            self.run_len = 1;
            self.last_signature_hash = Some(hash);
            self.is_true_noop_run = is_true_noop;
            self.nudged = false;
        }
        self.tool_name = tool_name.to_string();
        self.run_len
    }

    pub fn take_nudge(&mut self) -> bool {
        let fire = self.run_len >= NUDGE_AFTER_IDENTICAL_TOOL_CALLS && !self.nudged;
        self.nudged |= fire;
        fire
    }

    pub fn hard_stop_threshold(&self) -> u32 {
        if self.is_true_noop_run {
            MAX_CONSECUTIVE_TRUE_NOOPS
        } else {
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(crate) fn step_signature(calls: &[ToolCall]) -> String {
    calls
        .iter()
        .map(|call| format!("{}\u{1f}{}", call.name, call.arguments))
        .collect::<Vec<_>>()
        .join("\u{1e}")
}

pub(crate) fn is_true_noop_step(calls: &[ToolCall]) -> bool {
    let [call] = calls else {
        return false;
    };
    if call.name != "bash" {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
        return false;
    };
    value
        .get("command")
        .and_then(|command| command.as_str())
        .is_some_and(command_is_true)
}

pub(crate) fn stationarity_nudge(tool_name: &str, run_len: u32) -> String {
    format!(
        "You have called the same tool (`{tool_name}`) with the exact same arguments {run_len} times in a row — you appear to be stuck in a polling loop. Stop repeating this call. If you cannot make progress, stop and tell the user what you are waiting for. This turn will be halted automatically if the identical call keeps repeating."
    )
}

fn hash_step_signature(signature: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    signature.hash(&mut hasher);
    hasher.finish()
}

fn command_is_true(cmd: &str) -> bool {
    cmd.trim().eq_ignore_ascii_case("true")
}

#[cfg(test)]
mod tests {
    use super::{
        command_is_true, is_true_noop_step, IdenticalToolCallRun,
        MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS, MAX_CONSECUTIVE_TRUE_NOOPS,
        NUDGE_AFTER_IDENTICAL_TOOL_CALLS,
    };
    use protocol::ToolCall;

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    #[test]
    fn identical_non_true_resets_and_caps_at_16() {
        let mut run = IdenticalToolCallRun::default();
        assert_eq!(run.observe("a", "a", false), 1);
        assert_eq!(run.observe("a", "a", false), 2);
        assert_eq!(run.observe("b", "b", false), 1);
        let mut last = 0;
        for _ in 0..MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS {
            last = run.observe("same", "same", false);
        }
        assert_eq!(last, MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
        assert_eq!(
            run.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }

    #[test]
    fn true_noops_chain_across_args_and_stop_at_4() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..=4 {
            assert_eq!(run.observe(&format!("sig{i}"), "bash", true), i);
        }
        assert!(run.is_true_noop_run);
        assert_eq!(run.hard_stop_threshold(), MAX_CONSECUTIVE_TRUE_NOOPS);
        assert_eq!(run.observe("squeue", "bash", false), 1);
        assert!(!run.is_true_noop_run);
    }

    #[test]
    fn command_is_true_trim_and_case() {
        assert!(command_is_true("true"));
        assert!(command_is_true(" TRUE "));
        assert!(!command_is_true("true && echo hi"));
        assert!(!command_is_true("lisa status"));
    }

    #[test]
    fn nudge_latch_fires_once_per_run_after_threshold() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            assert_eq!(run.observe("poll", "get_task_output", false), i);
            assert!(
                !run.take_nudge(),
                "must not nudge before threshold; run_len={i}"
            );
        }
        assert_eq!(
            run.observe("poll", "get_task_output", false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        );
        assert!(run.take_nudge());
        assert!(!run.take_nudge());
    }

    #[test]
    fn only_single_true_bash_is_a_true_noop_step() {
        assert!(is_true_noop_step(&[call("bash", r#"{"command":"true"}"#)]));
        assert!(is_true_noop_step(&[call(
            "bash",
            r#"{"command":" TRUE "}"#
        )]));
        assert!(!is_true_noop_step(&[call(
            "bash",
            r#"{"command":"true && echo hi"}"#
        )]));
        assert!(!is_true_noop_step(&[call(
            "read_file",
            r#"{"target_file":"README"}"#
        )]));
        assert!(!is_true_noop_step(&[
            call("bash", r#"{"command":"true"}"#),
            call("bash", r#"{"command":"true"}"#),
        ]));
    }
}
