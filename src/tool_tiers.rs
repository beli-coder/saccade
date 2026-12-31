//! Static primary tool tiers and tool-call argument sanitization.
//!
//! Three fixed tool-schema blobs (`none`, `basic`, `full`) are built once per
//! config reload, pre-serialized to `bytes::Bytes`, and reused byte-for-byte so
//! the primary backend's prefix cache stays valid. Each blob also carries its
//! built-in escape hatches: `request_more_tools` (widen the tier) and
//! `escalate_reasoning` (hand the turn to the escalation backend).

use std::sync::Arc;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::config::{DecisionConfig, RoutingConfig, TierTools};
use crate::decision::ToolTier;

/// Configurable escape-hatch tool names (fixed protocol names, not models).
pub const REQUEST_MORE_TOOLS_TOOL: &str = "request_more_tools";

/// One tier's cached schemas.
#[derive(Clone, Debug)]
pub struct TierBlob {
    pub tier: ToolTier,
    pub specs: Arc<Vec<Value>>,
    /// Pre-serialized JSON array of `specs` (built once).
    pub bytes: Bytes,
}

/// All three primary tiers plus their escape-hatch policy.
#[derive(Clone, Debug)]
pub struct ToolTiers {
    none: TierBlob,
    basic: TierBlob,
    full: TierBlob,
    /// Same tiers with the escalation escape hatch stripped (used on fallback
    /// turns so the primary backend cannot bounce back to a down endpoint).
    none_stripped: TierBlob,
    basic_stripped: TierBlob,
    full_stripped: TierBlob,
    pub max_upgrades: u32,
    pub escalate_available: bool,
    /// Every registered tool for this configuration (all tiers, including
    /// research tools when the research mode is on). Used only to recognize
    /// exact plaintext tool calls from a narrower tier.
    registered: Arc<Vec<Value>>,
}

fn spec_name(v: &Value) -> Option<&str> {
    v.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str())
}

/// Filter `all` by a configured tier tool list (order = configured order).
fn pick(all: &[Value], names: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        if let Some(s) = all.iter().find(|s| spec_name(s) == Some(n)) {
            if !out.iter().any(|o| spec_name(o) == Some(n)) {
                out.push(s.clone());
            }
        }
    }
    out
}

/// `request_more_tools(tier, reason)` schema: widen the primary tool tier.
pub fn request_more_tools_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": REQUEST_MORE_TOOLS_TOOL,
            "description": "Request a wider set of local tools for this turn when the current tool set is not enough. Returns control to the assistant with the wider tools attached; never invent tool output.",
            "parameters": {
                "type": "object",
                "properties": {
                    "tier": {"type": "string", "enum": ["basic", "full"]},
                    "reason": {"type": "string"}
                },
                "required": ["tier"]
            }
        }
    })
}

fn serialize_blob(specs: Vec<Value>) -> (Arc<Vec<Value>>, Bytes) {
    let bytes = serde_json::to_vec(&specs).map(Bytes::from).unwrap_or_default();
    (Arc::new(specs), bytes)
}

impl ToolTiers {
    /// Build all three blobs. `all_specs` is the registered tool list for this
    /// configuration (including optional research tools when enabled).
    pub fn build(
        routing: &RoutingConfig,
        all_specs: &[Value],
        tools_enabled: bool,
        escalate_available: bool,
    ) -> Self {
        let max_upgrades = routing.max_tier_upgrades_per_turn;
        if !tools_enabled {
            let empty = |tier: ToolTier| {
                let (specs, bytes) = serialize_blob(Vec::new());
                TierBlob { tier, specs, bytes }
            };
            return Self {
                none: empty(ToolTier::None),
                basic: empty(ToolTier::Basic),
                full: empty(ToolTier::Full),
                none_stripped: empty(ToolTier::None),
                basic_stripped: empty(ToolTier::Basic),
                full_stripped: empty(ToolTier::Full),
                max_upgrades,
                escalate_available,
                registered: Arc::new(Vec::new()),
            };
        }
        let tiers = &routing.tool_tiers;
        let mut none = pick(all_specs, &tiers.none);
        let mut basic = pick(all_specs, &tiers.basic);
        let mut full = match &tiers.full {
            TierTools::All => all_specs.to_vec(),
            TierTools::Only(names) => pick(all_specs, names),
        };
        // Escape hatches (never duplicated if a tier explicitly listed them).
        let add_unique = |v: &mut Vec<Value>, s: Value| {
            if let Some(n) = spec_name(&s) {
                if !v.iter().any(|x| spec_name(x) == Some(n)) {
                    v.push(s);
                }
            }
        };
        if max_upgrades > 0 {
            add_unique(&mut none, request_more_tools_spec());
            add_unique(&mut basic, request_more_tools_spec());
        }
        if escalate_available {
            add_unique(&mut none, crate::escalation::tool_spec());
            add_unique(&mut basic, crate::escalation::tool_spec());
            add_unique(&mut full, crate::escalation::tool_spec());
        }
        let strip = |v: &Vec<Value>| -> Vec<Value> {
            v.iter()
                .filter(|s| spec_name(s) != Some(crate::escalation::ESCALATE_TOOL_NAME))
                .cloned()
                .collect()
        };
        let (n_strip_specs, n_strip_bytes) = serialize_blob(strip(&none));
        let (b_strip_specs, b_strip_bytes) = serialize_blob(strip(&basic));
        let (f_strip_specs, f_strip_bytes) = serialize_blob(strip(&full));
        let (n_specs, n_bytes) = serialize_blob(none);
        let (b_specs, b_bytes) = serialize_blob(basic);
        let (f_specs, f_bytes) = serialize_blob(full);
        Self {
            none: TierBlob { tier: ToolTier::None, specs: n_specs, bytes: n_bytes },
            basic: TierBlob { tier: ToolTier::Basic, specs: b_specs, bytes: b_bytes },
            full: TierBlob { tier: ToolTier::Full, specs: f_specs, bytes: f_bytes },
            none_stripped: TierBlob { tier: ToolTier::None, specs: n_strip_specs, bytes: n_strip_bytes },
            basic_stripped: TierBlob { tier: ToolTier::Basic, specs: b_strip_specs, bytes: b_strip_bytes },
            full_stripped: TierBlob { tier: ToolTier::Full, specs: f_strip_specs, bytes: f_strip_bytes },
            max_upgrades,
            escalate_available,
            registered: Arc::new(all_specs.to_vec()),
        }
    }

    pub fn blob(&self, tier: ToolTier) -> &TierBlob {
        match tier {
            ToolTier::None => &self.none,
            ToolTier::Basic => &self.basic,
            ToolTier::Full => &self.full,
        }
    }

    pub fn specs(&self, tier: ToolTier) -> Arc<Vec<Value>> {
        Arc::clone(&self.blob(tier).specs)
    }

    /// O(1) spec attach for one turn: when `include_escalate` is false the
    /// pre-built stripped blob is returned (no per-turn filtering or cloning).
    pub fn specs_for_turn(&self, tier: ToolTier, include_escalate: bool) -> Arc<Vec<Value>> {
        let blob = if include_escalate {
            self.blob(tier)
        } else {
            match tier {
                ToolTier::None => &self.none_stripped,
                ToolTier::Basic => &self.basic_stripped,
                ToolTier::Full => &self.full_stripped,
            }
        };
        Arc::clone(&blob.specs)
    }

    /// Specs a plaintext-recovery pass may accept: the turn's advertised tier
    /// specs plus every registered tool for this configuration. A local model
    /// can write `web_search{...}` even when the decision gate picked a tier
    /// that did not carry that spec (the system prompt still mentions research
    /// tools); the call names a real, enabled tool with valid arguments, so it
    /// is safe to run it through the normal tool path. Not pre-serialized
    /// because recovery only runs on a rare text-only reply.
    pub fn recovery_specs(&self, tier: ToolTier, include_escalate: bool) -> Vec<Value> {
        let mut out: Vec<Value> = (*self.specs_for_turn(tier, include_escalate)).clone();
        for spec in self.registered.iter() {
            let dup = match spec_name(spec) {
                Some(name) => out.iter().any(|s| spec_name(s) == Some(name)),
                None => false,
            };
            if !dup {
                out.push(spec.clone());
            }
        }
        out
    }

    /// Tier names in widening order; `ok` when `to` is wider than `from`.
    pub fn is_upgrade(from: ToolTier, to: ToolTier) -> bool {
        let rank = |t: ToolTier| match t {
            ToolTier::None => 0,
            ToolTier::Basic => 1,
            ToolTier::Full => 2,
        };
        rank(to) > rank(from)
    }

    /// Fixed per-tier prefix bytes (cheap attach: O(1) shared `Bytes`).
    pub fn bytes(&self, tier: ToolTier) -> Bytes {
        self.blob(tier).bytes.clone()
    }
}

/// Parse the `tier` argument of a `request_more_tools` call.
pub fn parse_request_more_tier(arguments: &str) -> Option<ToolTier> {
    let v: Value = serde_json::from_str(arguments.trim()).ok()?;
    match v.get("tier")?.as_str()?.trim() {
        "basic" => Some(ToolTier::Basic),
        "full" => Some(ToolTier::Full),
        "none" => Some(ToolTier::None),
        _ => None,
    }
}

/// Intercept `request_more_tools`: remove the call from `tool_calls` (no
/// synthetic `tool` result is ever sent back for it) and return the requested
/// tier plus its optional `reason`.
pub fn intercept_request_more_tools(
    tool_calls: &mut Vec<crate::chat::ToolCall>,
) -> Option<(ToolTier, String)> {
    let mut found: Option<(ToolTier, String)> = None;
    tool_calls.retain(|call| {
        if call.function.name == REQUEST_MORE_TOOLS_TOOL {
            if found.is_none() {
                if let Some(tier) = parse_request_more_tier(&call.function.arguments) {
                    let reason = serde_json::from_str::<Value>(&call.function.arguments)
                        .ok()
                        .and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(str::to_string))
                        .unwrap_or_default();
                    found = Some((tier, reason));
                }
            }
            false
        } else {
            true
        }
    });
    found
}

/// Validate/normalize one tool-call `arguments` string into a JSON object
/// string: fix double-encoded JSON strings and malformed text (`"{}"`).
pub fn sanitize_arguments(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".into();
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        match v {
            Value::Object(_) => return serde_json::to_string(&v).unwrap_or_else(|_| "{}".into()),
            // Double-encoded: the arguments string itself holds a JSON string
            // that parses to an object.
            Value::String(inner) => {
                if let Ok(Value::Object(_)) = serde_json::from_str::<Value>(inner.trim()) {
                    return sanitize_arguments(&inner);
                }
            }
            _ => {}
        }
        return "{}".into();
    }
    "{}".into()
}

/// Sanitize every historical `assistant.tool_calls[i].function.arguments`
/// in place when a backend has `sanitize_tool_call_args` enabled.
pub fn sanitize_history(messages: &mut [crate::chat::ChatMessage]) -> usize {
    let mut fixed = 0;
    for m in messages.iter_mut() {
        for call in m.tool_calls.iter_mut() {
            let before = call.function.arguments.clone();
            let after = sanitize_arguments(&before);
            if after != before {
                call.function.arguments = after;
                fixed += 1;
            }
        }
    }
    fixed
}

/// Should a decision-result tier be applied to a primary turn? (Small helper
/// shared by app and tests.)
pub fn tier_from_decision(
    cfg: &DecisionConfig,
    result: &crate::decision::DecisionResult,
) -> ToolTier {
    let _ = cfg;
    result.tool_tier.unwrap_or(ToolTier::Full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RoutingConfig, TierTools};
    use std::time::Instant;

    fn all() -> Vec<Value> {
        vec![
            json!({"type":"function","function":{"name":"calculator","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"sympy","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"read_webpage","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"capture_screen","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"open_url","parameters":{"type":"object"}}}),
        ]
    }

    fn names(specs: &[Value]) -> Vec<&str> {
        specs.iter().filter_map(spec_name).collect()
    }

    #[test]
    fn none_tier_plaintext_web_search_recovers_with_registered_specs() {
        // The exact Nemotron leak: decision gate picked tier none, the prompt
        // still said research tools were available, and the model wrote the
        // call as text. Tier specs alone reject it; recovery specs accept it.
        let mut all_real = crate::tools::specs_for(&crate::config::ToolsConfig::default());
        all_real.extend(crate::research::specs());
        let t = ToolTiers::build(&RoutingConfig::default(), &all_real, true, true);
        let content =
            r#"web_search{query: "why do not all ai companies use npus for power efficiency"}"#;
        let tier_specs = t.specs_for_turn(ToolTier::None, true);
        assert!(crate::fastpath::recover_plaintext_tool_call(content, &tier_specs).is_none());
        let rec = t.recovery_specs(ToolTier::None, true);
        let call = crate::fastpath::recover_plaintext_tool_call(content, &rec).unwrap();
        assert_eq!(call.function.name, "web_search");
        assert!(call.function.arguments.contains("why do not all ai companies use npus"));
        // A tool outside the registered set still never matches.
        assert!(crate::fastpath::recover_plaintext_tool_call(
            r#"delete_everything{path: "C:/"}"#,
            &rec
        )
        .is_none());
    }

    #[test]
    fn tiers_are_built_from_config_with_escape_hatches() {
        let mut routing = RoutingConfig::default();
        routing.tool_tiers.none = vec![];
        routing.tool_tiers.basic = vec!["calculator".into(), "web_search".into()];
        routing.tool_tiers.full = TierTools::All;
        let t = ToolTiers::build(&routing, &all(), true, true);
        let n = names(&t.blob(ToolTier::None).specs);
        assert_eq!(n, vec![REQUEST_MORE_TOOLS_TOOL, "escalate_reasoning"]);
        let b = names(&t.blob(ToolTier::Basic).specs);
        assert_eq!(b, vec!["calculator", "web_search", REQUEST_MORE_TOOLS_TOOL, "escalate_reasoning"]);
        let f = names(&t.blob(ToolTier::Full).specs);
        assert_eq!(f, vec!["calculator", "sympy", "web_search", "read_webpage", "capture_screen", "open_url", "escalate_reasoning"]);

        // Custom explicit full list and disabled escalation / upgrades.
        routing.tool_tiers.full = TierTools::Only(vec!["open_url".into(), "calculator".into()]);
        routing.max_tier_upgrades_per_turn = 0;
        let t2 = ToolTiers::build(&routing, &all(), true, false);
        assert_eq!(names(&t2.blob(ToolTier::Full).specs), vec!["open_url", "calculator"]);
        assert!(!names(&t2.blob(ToolTier::None).specs).contains(&REQUEST_MORE_TOOLS_TOOL));
        assert!(!names(&t2.blob(ToolTier::Basic).specs).contains(&"escalate_reasoning"));

        // Plaintext recovery recognizes registered tools a narrow tier did
        // not advertise (Nemotron wrote web_search{...} on a none-tier turn).
        let t4 = ToolTiers::build(&RoutingConfig::default(), &all(), true, true);
        let none_specs = t4.specs_for_turn(ToolTier::None, true);
        let none_names = names(&none_specs);
        assert!(!none_names.contains(&"web_search"));
        let rec = t4.recovery_specs(ToolTier::None, true);
        let rec_names = names(&rec);
        assert!(rec_names.contains(&"web_search"), "{rec_names:?}");
        assert!(rec_names.contains(&"calculator"));
        assert!(rec_names.contains(&REQUEST_MORE_TOOLS_TOOL));
        // No duplicate specs, and tools disabled -> nothing to recover.
        let mut sorted = rec_names.clone();
        sorted.sort_unstable();
        let total = sorted.len();
        sorted.dedup();
        assert_eq!(sorted.len(), total);
        let t5 = ToolTiers::build(&RoutingConfig::default(), &all(), false, true);
        assert!(t5.recovery_specs(ToolTier::Full, true).is_empty());

        // Tools disabled -> every tier empty.
        let t3 = ToolTiers::build(&routing, &all(), false, true);
        assert!(t3.blob(ToolTier::Full).specs.is_empty());
        assert!(t3.blob(ToolTier::Basic).specs.is_empty());
    }

    #[test]
    fn blob_bytes_are_pre_serialized_json_arrays() {
        let routing = RoutingConfig::default();
        let t = ToolTiers::build(&routing, &all(), true, true);
        for tier in [ToolTier::None, ToolTier::Basic, ToolTier::Full] {
            let parsed: Value = serde_json::from_slice(&t.blob(tier).bytes).unwrap();
            assert_eq!(parsed.as_array().unwrap().len(), t.blob(tier).specs.len());
        }
    }

    #[test]
    fn request_more_tools_call_is_consumed_and_parsed() {
        use crate::chat::{FunctionCall, ToolCall};
        let call = |name: &str, args: &str| ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: args.into() },
        };
        let mut calls = vec![
            call(REQUEST_MORE_TOOLS_TOOL, r#"{"tier":"full","reason":"needs files"}"#),
            call("sympy", "{}"),
        ];
        let got = intercept_request_more_tools(&mut calls);
        assert_eq!(got, Some((ToolTier::Full, "needs files".into())));
        // The control call is removed; ordinary calls survive untouched.
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "sympy");

        // Unknown/absent tier: consumed with no upgrade request.
        let mut bad = vec![call(REQUEST_MORE_TOOLS_TOOL, r#"{"tier":"huge"}"#)];
        assert_eq!(intercept_request_more_tools(&mut bad), None);
        assert!(bad.is_empty());
        let mut empty = Vec::new();
        assert_eq!(intercept_request_more_tools(&mut empty), None);

        // Nothing to do when the model did not call it.
        let mut plain = vec![call("calculator", "{}")];
        assert_eq!(intercept_request_more_tools(&mut plain), None);
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn tier_upgrade_direction() {
        assert!(ToolTiers::is_upgrade(ToolTier::None, ToolTier::Basic));
        assert!(ToolTiers::is_upgrade(ToolTier::Basic, ToolTier::Full));
        assert!(!ToolTiers::is_upgrade(ToolTier::Full, ToolTier::Basic));
        assert!(!ToolTiers::is_upgrade(ToolTier::Basic, ToolTier::Basic));
    }

    #[test]
    fn arguments_sanitizer_repairs_malformed_and_double_encoded_values() {
        assert_eq!(sanitize_arguments(r#"{"x": 1}"#), r#"{"x":1}"#);
        assert_eq!(sanitize_arguments(r#""{\"x\": 1}""#), r#"{"x":1}"#);
        assert_eq!(sanitize_arguments("not json"), "{}");
        assert_eq!(sanitize_arguments(""), "{}");
        assert_eq!(sanitize_arguments("[1,2]"), "{}");
        assert_eq!(sanitize_arguments("42"), "{}");
        assert_eq!(sanitize_arguments(r#""""#), "{}");

        let mut assistant = crate::chat::ChatMessage::assistant("");
        assistant.tool_calls.push(crate::chat::ToolCall {
            id: "id1".into(),
            kind: "function".into(),
            function: crate::chat::FunctionCall { name: "calculator".into(), arguments: "oops".into() },
        });
        let mut msgs = vec![crate::chat::ChatMessage::user("hi"), assistant];
        assert_eq!(sanitize_history(&mut msgs), 1);
        assert_eq!(msgs[1].tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn cached_schema_attach_and_blob_are_within_harness_budget() {
        // Harness budget: schema lookup & attach < 5 us p50 / < 50 us ceiling.
        let routing = RoutingConfig::default();
        let t = ToolTiers::build(&routing, &all(), true, true);
        let start = Instant::now();
        let mut n = 0usize;
        for _ in 0..10_000 {
            let s = t.specs(ToolTier::Basic);
            n += s.len();
        }
        let per = start.elapsed() / 10_000;
        assert!(n > 0);
        assert!(per.as_micros() < 50, "attach too slow: {per:?}");
    }
}
