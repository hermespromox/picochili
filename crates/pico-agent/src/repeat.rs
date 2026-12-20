//! Repeated identical tool-call detection.
//!
//! A call is identical when its name, canonicalized JSON arguments digest and
//! result digest all match. If the same call with the same result repeats three
//! times consecutively the turn must stop rather than looping.

use crate::stream::AcceptedToolCall;
use crate::tool_calls::ToolOutcome;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const STOP_AFTER_CONSECUTIVE_REPETITIONS: usize = 3;

/// Canonical JSON: object keys sorted lexicographically at every level, no
/// insignificant whitespace. Array order is preserved.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                out.push_str(&canonical_json(&map[key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Digest binding name and canonical arguments.
pub fn call_digest(name: &str, arguments: &Value) -> String {
    let canonical = canonical_json(arguments);
    let mut input = Vec::with_capacity(name.len() + 1 + canonical.len());
    input.extend_from_slice(name.as_bytes());
    input.push(0);
    input.extend_from_slice(canonical.as_bytes());
    sha256_hex(&input)
}

/// Digest of a result, preserving outcome kind so success and denial differ.
pub fn outcome_digest(outcome: &ToolOutcome) -> String {
    let (kind, body) = match outcome {
        ToolOutcome::Success { output } => ("success", output),
        ToolOutcome::Denied { reason } => ("denied", reason),
        ToolOutcome::Error { message } => ("error", message),
    };
    let mut input = Vec::with_capacity(kind.len() + 1 + body.len());
    input.extend_from_slice(kind.as_bytes());
    input.push(0);
    input.extend_from_slice(body.as_bytes());
    sha256_hex(&input)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    name: String,
    call_digest: String,
    outcome_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatDecision {
    Continue { consecutive: usize },
    Stop { consecutive: usize },
}

#[derive(Debug)]
pub struct RepeatDetector {
    threshold: usize,
    last: Option<Fingerprint>,
    consecutive: usize,
}

impl Default for RepeatDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl RepeatDetector {
    pub fn new() -> Self {
        Self {
            threshold: STOP_AFTER_CONSECUTIVE_REPETITIONS,
            last: None,
            consecutive: 0,
        }
    }

    pub fn consecutive_count(&self) -> usize {
        self.consecutive
    }

    /// Observe one completed (call, result) pair.
    pub fn observe(&mut self, call: &AcceptedToolCall, outcome: &ToolOutcome) -> RepeatDecision {
        let fingerprint = Fingerprint {
            name: call.name.clone(),
            call_digest: call_digest(&call.name, &call.arguments),
            outcome_digest: outcome_digest(outcome),
        };
        if self.last.as_ref() == Some(&fingerprint) {
            self.consecutive += 1;
        } else {
            self.last = Some(fingerprint);
            self.consecutive = 1;
        }
        if self.consecutive >= self.threshold {
            RepeatDecision::Stop {
                consecutive: self.consecutive,
            }
        } else {
            RepeatDecision::Continue {
                consecutive: self.consecutive,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: Value) -> AcceptedToolCall {
        AcceptedToolCall {
            index: 0,
            id: "id".into(),
            name: name.into(),
            arguments_json: canonical_json(&args),
            arguments: args,
        }
    }

    fn ok(text: &str) -> ToolOutcome {
        ToolOutcome::Success {
            output: text.into(),
        }
    }

    #[test]
    fn stops_on_third_consecutive_identical_call_and_result() {
        let mut detector = RepeatDetector::new();
        let c = call("status", json!({"host": "lab"}));
        let r = ok("down");
        assert_eq!(
            detector.observe(&c, &r),
            RepeatDecision::Continue { consecutive: 1 }
        );
        assert_eq!(
            detector.observe(&c, &r),
            RepeatDecision::Continue { consecutive: 2 }
        );
        assert_eq!(
            detector.observe(&c, &r),
            RepeatDecision::Stop { consecutive: 3 }
        );
    }

    #[test]
    fn canonical_arguments_are_order_independent() {
        let mut detector = RepeatDetector::new();
        let a = call("status", json!({"host": "lab", "detail": true}));
        let b = call("status", json!({"detail": true, "host": "lab"}));
        let r = ok("down");
        detector.observe(&a, &r);
        detector.observe(&b, &r);
        assert_eq!(
            detector.observe(&a, &r),
            RepeatDecision::Stop { consecutive: 3 }
        );
        assert_eq!(
            canonical_json(&json!({"b": 1, "a": {"d": 2, "c": 3}})),
            "{\"a\":{\"c\":3,\"d\":2},\"b\":1}"
        );
    }

    #[test]
    fn differing_result_or_call_resets_streak() {
        let mut detector = RepeatDetector::new();
        let c = call("status", json!({"host": "lab"}));
        detector.observe(&c, &ok("down"));
        detector.observe(&c, &ok("down"));
        // Different result breaks the consecutive streak.
        assert_eq!(
            detector.observe(&c, &ok("up")),
            RepeatDecision::Continue { consecutive: 1 }
        );
        detector.observe(&c, &ok("up"));
        // Different arguments break it too.
        let other = call("status", json!({"host": "other"}));
        assert_eq!(
            detector.observe(&other, &ok("up")),
            RepeatDecision::Continue { consecutive: 1 }
        );
        // Denial and success with same text are distinct outcomes.
        let denial = ToolOutcome::Denied {
            reason: "no".into(),
        };
        detector.observe(&c, &denial);
        detector.observe(&c, &denial);
        assert_eq!(
            detector.observe(&c, &denial),
            RepeatDecision::Stop { consecutive: 3 }
        );
    }
}
