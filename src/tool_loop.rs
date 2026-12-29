//! Tool-round budget and stuck-loop guard.
//!
//! Portable, model- and vendor-agnostic logic shared by the primary and
//! escalation routes: how many tool rounds a turn may use, when to ask the
//! model for one final answer with no tools, and when identical failing tool
//! calls mean the loop is stuck and should stop early.

use std::fmt;

/// A repeated failing tool call: tool name, normalized arguments and error
/// text. Two failures match only when all three are equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureSignature {
    pub tool: String,
    pub args: String,
    pub error: String,
}

impl FailureSignature {
    pub fn new(tool: &str, args: &str, error: &str) -> Self {
        Self {
            tool: tool.trim().to_string(),
            args: clip(&normalize_spaces(args.trim()), 512),
            error: clip(&normalize_spaces(error.trim()), 240),
        }
    }
}

impl fmt::Display for FailureSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({}) -> {}", self.tool, self.args, self.error)
    }
}

/// Collapse runs of whitespace to one space so a variably formatted error
/// message still counts as the same failure.
fn normalize_spaces(s: &str) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !out.is_empty() && !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

/// Why the tool loop ended early rather than using the full round budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepeatedFailure {
    pub signature: FailureSignature,
    pub repeats: usize,
}

/// Tracks the recent failing `(tool, args, error)` signatures of one turn and
/// reports when one signature has occurred `max_repeats` times.
#[derive(Clone, Debug)]
pub struct RepeatFailureGuard {
    max_repeats: usize,
    recent: Vec<FailureSignature>,
    window: usize,
}

impl Default for RepeatFailureGuard {
    fn default() -> Self {
        Self::new(3)
    }
}

impl RepeatFailureGuard {
    pub fn new(max_repeats: usize) -> Self {
        Self {
            max_repeats: max_repeats.max(2),
            recent: Vec::new(),
            window: 64,
        }
    }

    /// Keep only the most recent signatures so a very long turn is still
    /// bounded. Returns the stop once a signature reaches the threshold.
    pub fn record(&mut self, signature: FailureSignature) -> Option<RepeatedFailure> {
        let repeats = self.recent.iter().filter(|s| **s == signature).count() + 1;
        self.recent.push(signature.clone());
        if self.recent.len() > self.window {
            let excess = self.recent.len() - self.window;
            self.recent.drain(..excess);
        }
        if repeats >= self.max_repeats {
            Some(RepeatedFailure { signature, repeats })
        } else {
            None
        }
    }

    pub fn max_repeats(&self) -> usize {
        self.max_repeats
    }

    pub fn recent_count(&self) -> usize {
        self.recent.len()
    }
}

/// What the loop should do after the queued tool calls are exhausted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolLoopStep {
    /// The round budget remains: ask the backend to continue (with tools).
    ContinueWithTools,
    /// The budget is spent: make one final request with tools omitted.
    FinalSynthesis,
    /// A synthesis turn already ran: finish without another request.
    Finish,
}

/// Decide the next step from the number of completed tool rounds, the
/// configured cap and whether the current request is already the final
/// synthesis turn.
pub fn after_tool_queue_empty(
    rounds_used: usize,
    max_rounds: usize,
    synthesis_turn: bool,
) -> ToolLoopStep {
    if synthesis_turn {
        return ToolLoopStep::Finish;
    }
    if rounds_used >= max_rounds.max(1) {
        ToolLoopStep::FinalSynthesis
    } else {
        ToolLoopStep::ContinueWithTools
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, FunctionCall, Role, ToolCall};
    use crate::fastpath::RequestTemplate;
    use crate::provider::ChatParams;
    use serde_json::Value;

    #[test]
    fn raised_cap_triggers_one_final_no_tool_synthesis_turn() {
        let max = crate::config::ToolsConfig::default().max_tool_rounds;
        assert_eq!(max, 12, "the shipped tool-round cap must be raised to 12");
        assert_eq!(after_tool_queue_empty(0, max, false), ToolLoopStep::ContinueWithTools);
        assert_eq!(after_tool_queue_empty(max - 1, max, false), ToolLoopStep::ContinueWithTools);
        assert_eq!(after_tool_queue_empty(max, max, false), ToolLoopStep::FinalSynthesis);
        assert_eq!(after_tool_queue_empty(max, max, true), ToolLoopStep::Finish);

        // The final request is built with tools disabled and a synthesis
        // instruction appended to the system prompt.
        let mut call = ChatMessage::assistant("");
        call.tool_calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "calculator".into(), arguments: "{\"expression\":\"2+2\"}".into() },
        }];
        let messages = vec![
            ChatMessage::user("compute 2+2 and check it"),
            call,
            ChatMessage::tool("c1", "4"),
        ];
        let params = ChatParams {
            model: "m".into(),
            temperature: 0.0,
            max_tokens: 512,
            reasoning_param: String::new(),
            reasoning_on_value: String::new(),
            reasoning_off_value: String::new(),
            reasoning: false,
            tools: false,
            image_max_tokens: 0,
        };
        let system = format!("sys\n\n{}", crate::chat::FINAL_SYNTHESIS_PROMPT);
        let tpl = RequestTemplate::new(&params, &system, None);
        let payload = tpl.build_payload(&messages, "now");
        assert!(payload.get("tools").is_none(), "final synthesis request must omit tools");
        assert!(payload.get("tool_choice").is_none());
        let json = serde_json::to_string(&payload["messages"][0]).unwrap();
        assert!(json.contains("Do not request any more tools"));
        assert!(json.contains("could not verify"));
        assert!(Role::Tool == messages[2].role);
        let _: Value = payload;
    }

    #[test]
    fn repeated_identical_failures_stop_early_but_different_ones_do_not() {
        let mut guard = RepeatFailureGuard::new(3);
        let sig = FailureSignature::new("open_path", "{\"path\":\"missing/item\"}", "Tool error: path does not exist");
        assert!(guard.record(sig.clone()).is_none());
        assert!(guard.record(sig.clone()).is_none());
        let stop = guard.record(sig.clone()).expect("third identical failure stops the loop");
        assert_eq!(stop.repeats, 3);
        assert_eq!(stop.signature, sig);

        // Whitespace differences in the error text are the same signature.
        let spaced = FailureSignature::new("open_path", "{\"path\":\"missing/item\"}", "  Tool   error: path does not exist ");
        assert_eq!(spaced, sig);

        // A different argument, error or tool does not count as the same call.
        let mut guard = RepeatFailureGuard::new(3);
        let a = FailureSignature::new("open_url", "{\"url\":\"http://a\"}", "blocked");
        let b = FailureSignature::new("open_url", "{\"url\":\"http://b\"}", "blocked");
        let c = FailureSignature::new("open_path", "{\"path\":\"x\"}", "blocked");
        let d = FailureSignature::new("open_url", "{\"url\":\"http://a\"}", "timed out");
        for s in [a.clone(), b.clone(), a.clone(), c, d, b] {
            assert!(guard.record(s).is_none());
        }
        // Third occurrence of `a` now stops.
        let stop = guard.record(a).expect("repeated signature reaches the threshold");
        assert_eq!(stop.repeats, 3);
    }

    #[test]
    fn guard_threshold_never_triggers_on_a_single_failure() {
        let mut guard = RepeatFailureGuard::new(1);
        assert_eq!(guard.max_repeats(), 2);
        let sig = FailureSignature::new("t", "{}", "err");
        assert!(guard.record(sig.clone()).is_none());
        assert!(guard.record(sig).is_some());
    }
}
