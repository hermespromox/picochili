use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::stream::{Completion, StreamEvent};
use pico_agent::turn::{bound_tool_output, terminal};
use pico_agent::{
    run_turn, CancelToken, ModelClient, ModelError, ModelFuture, ToolExecutor, ToolOutcome,
    ToolSpec, TurnConfig, TurnInput,
};
use serde_json::{json, Value};

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

#[derive(Clone)]
enum Script {
    Events(Vec<StreamEvent>),
    Error(ModelError),
    ErrorAfterText { text: String, error: ModelError },
    EventsThenHang(Vec<StreamEvent>),
    Hang,
}

#[derive(Clone)]
struct CallRecord {
    messages: Vec<Value>,
    tools: Vec<Value>,
}

struct FakeModel {
    scripts: RefCell<VecDeque<Script>>,
    calls: RefCell<Vec<CallRecord>>,
    cancel: Option<CancelToken>,
}

impl FakeModel {
    fn new(scripts: Vec<Script>) -> Self {
        Self {
            scripts: RefCell::new(scripts.into()),
            calls: RefCell::new(Vec::new()),
            cancel: None,
        }
    }

    fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn call_count(&self) -> usize {
        self.calls.borrow().len()
    }

    fn last_messages(&self) -> Vec<Value> {
        self.calls.borrow().last().unwrap().messages.clone()
    }

    fn last_tools(&self) -> Vec<Value> {
        self.calls.borrow().last().unwrap().tools.clone()
    }
}

impl ModelClient for FakeModel {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [Value],
        tools: &'a [Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        self.calls.borrow_mut().push(CallRecord {
            messages: messages.to_vec(),
            tools: tools.to_vec(),
        });
        let script = self
            .scripts
            .borrow_mut()
            .pop_front()
            .expect("fake model script exhausted");
        let cancel = self.cancel.clone();
        Box::pin(async move {
            match script {
                Script::Events(events) => {
                    for event in events {
                        on_event(event);
                    }
                    Ok(())
                }
                Script::Error(error) => Err(error),
                Script::ErrorAfterText { text, error } => {
                    on_event(StreamEvent::TextDelta(text));
                    Err(error)
                }
                Script::EventsThenHang(events) => {
                    for event in events {
                        on_event(event);
                    }
                    if let Some(token) = &cancel {
                        token.cancel();
                    }
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(())
                }
                Script::Hang => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(())
                }
            }
        })
    }
}

struct FakeExecutor {
    specs: Vec<ToolSpec>,
    outcomes: HashMap<String, ToolOutcome>,
    calls: Vec<(String, String)>,
    cancel_token: Option<CancelToken>,
    cancel_on_call: Option<usize>,
}

impl FakeExecutor {
    fn new() -> Self {
        Self {
            specs: vec![
                ToolSpec::new(
                    "read_file",
                    "read a file",
                    json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                ),
                ToolSpec::new("status", "status", json!({"type": "object"})),
            ],
            outcomes: HashMap::new(),
            calls: Vec::new(),
            cancel_token: None,
            cancel_on_call: None,
        }
    }

    fn with_outcome(mut self, name: &str, outcome: ToolOutcome) -> Self {
        self.outcomes.insert(name.to_string(), outcome);
        self
    }

    fn cancelling_on_call(mut self, call_index: usize, token: CancelToken) -> Self {
        self.cancel_on_call = Some(call_index);
        self.cancel_token = Some(token);
        self
    }
}

impl ToolExecutor for FakeExecutor {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        self.calls
            .push((name.to_string(), arguments_json.to_string()));
        let index = self.calls.len();
        if self.cancel_on_call == Some(index) {
            if let Some(token) = &self.cancel_token {
                token.cancel();
            }
        }
        if let Some(outcome) = self.outcomes.get(name) {
            return outcome.clone();
        }
        ToolOutcome::Ok(format!("result:{name}:{arguments_json}"))
    }
}

fn text_events(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::Completion(Completion {
            finish_reason: Some("stop".to_string()),
        }),
    ]
}

fn tool_events(calls: &[(&str, &str, &str)]) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    for (index, (id, name, args)) in calls.iter().enumerate() {
        events.push(StreamEvent::ToolCallDelta {
            index,
            id: Some((*id).to_string()),
            name: Some((*name).to_string()),
            arguments_fragment: (*args).to_string(),
        });
    }
    events.push(StreamEvent::Completion(Completion {
        finish_reason: Some("tool_calls".to_string()),
    }));
    events
}

fn run(
    model: &FakeModel,
    executor: &mut FakeExecutor,
    input: TurnInput,
    events: &mut Vec<StreamEvent>,
) -> pico_agent::TurnOutcome {
    block_on(run_turn(model, executor, input, &mut |event| {
        events.push(event)
    }))
}

// ------------------------------------------------------------------ basics ---

#[test]
fn text_only_turn_completes_and_builds_openai_messages() {
    let model = FakeModel::new(vec![Script::Events(text_events("Hello owner"))]);
    let mut exec = FakeExecutor::new();
    let mut events = Vec::new();
    let input =
        TurnInput::new("hi").with_messages(vec![json!({"role": "system", "content": "sys"})]);
    let outcome = run(&model, &mut exec, input, &mut events);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert_eq!(outcome.final_text, "Hello owner");
    assert!(outcome.tool_calls.is_empty());
    assert!(outcome.limit_explanation.is_none());
    assert_eq!(outcome.messages.len(), 3);
    assert_eq!(outcome.messages[0]["role"], "system");
    assert_eq!(outcome.messages[1]["role"], "user");
    assert_eq!(outcome.messages[1]["content"], "hi");
    assert_eq!(outcome.messages[2]["role"], "assistant");
    assert_eq!(outcome.messages[2]["content"], "Hello owner");
    assert!(!outcome.messages[2]
        .as_object()
        .unwrap()
        .contains_key("tool_calls"));
    assert_eq!(events.len(), 2);
    assert_eq!(model.call_count(), 1);

    // Tools passed to the provider are OpenAI function schemas.
    let tools = model.last_tools();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["function"]["name"], "read_file");
    assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
}

#[test]
fn one_tool_call_round_trip_pairs_result_with_call_id() {
    let model = FakeModel::new(vec![
        Script::Events(tool_events(&[(
            "call_1",
            "read_file",
            r#"{"path":"a.txt"}"#,
        )])),
        Script::Events(text_events("The file says hi.")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut events = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("read a.txt"), &mut events);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert_eq!(outcome.final_text, "The file says hi.");
    assert_eq!(outcome.tool_calls.len(), 1);
    assert_eq!(
        outcome.tool_calls[0],
        ("read_file".to_string(), r#"{"path":"a.txt"}"#.to_string())
    );
    assert_eq!(exec.calls.len(), 1);
    assert_eq!(model.call_count(), 2);

    // user, assistant(tool_calls), tool(result), assistant(final)
    let roles: Vec<_> = outcome
        .messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    let assistant = &outcome.messages[1];
    assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    assert_eq!(assistant["tool_calls"][0]["type"], "function");
    assert_eq!(assistant["tool_calls"][0]["function"]["name"], "read_file");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"a.txt"}"#
    );
    assert_eq!(outcome.messages[2]["tool_call_id"], "call_1");
    assert_eq!(
        outcome.messages[2]["content"],
        "result:read_file:{\"path\":\"a.txt\"}"
    );
}

#[test]
fn two_tool_calls_in_order_with_interleaved_fragmented_arguments() {
    let events = vec![
        StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("call_a".into()),
            name: Some("read_file".into()),
            arguments_fragment: r#"{"pa"#.into(),
        },
        StreamEvent::ToolCallDelta {
            index: 1,
            id: Some("call_b".into()),
            name: Some("status".into()),
            arguments_fragment: r#"{"#.into(),
        },
        StreamEvent::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments_fragment: r#"th":"one.txt"}"#.into(),
        },
        StreamEvent::ToolCallDelta {
            index: 1,
            id: None,
            name: None,
            arguments_fragment: r#"}"#.into(),
        },
        StreamEvent::Completion(Completion {
            finish_reason: Some("tool_calls".into()),
        }),
    ];
    let model = FakeModel::new(vec![
        Script::Events(events),
        Script::Events(text_events("both done")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("go"), &mut sink);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert_eq!(exec.calls.len(), 2);
    assert_eq!(exec.calls[0].0, "read_file");
    assert_eq!(exec.calls[0].1, r#"{"path":"one.txt"}"#);
    assert_eq!(exec.calls[1].0, "status");
    assert_eq!(exec.calls[1].1, "{}");
    assert_eq!(outcome.tool_calls.len(), 2);
    assert_eq!(outcome.tool_calls[0].0, "read_file");
    assert_eq!(outcome.tool_calls[1].0, "status");

    let tool_messages: Vec<_> = outcome
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2);
    assert_eq!(tool_messages[0]["tool_call_id"], "call_a");
    assert_eq!(tool_messages[1]["tool_call_id"], "call_b");
    // Second model request carries the whole conversation including both pairs.
    let second = model.last_messages();
    let roles: Vec<_> = second.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "tool"]);
}

#[test]
fn denied_tool_still_receives_result_and_turn_continues() {
    let model = FakeModel::new(vec![
        Script::Events(tool_events(&[(
            "call_d",
            "read_file",
            r#"{"path":"secret"}"#,
        )])),
        Script::Events(text_events("It was denied.")),
    ]);
    let mut exec = FakeExecutor::new().with_outcome(
        "read_file",
        ToolOutcome::Denied("path is outside the workspace".into()),
    );
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("read secret"), &mut sink);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert_eq!(outcome.tool_calls.len(), 1);
    let tool_msg = outcome
        .messages
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert_eq!(tool_msg["tool_call_id"], "call_d");
    assert_eq!(tool_msg["content"], "denied: path is outside the workspace");
}

#[test]
fn malformed_partial_json_is_never_executed() {
    let model = FakeModel::new(vec![Script::Events(vec![
        StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("call_bad".into()),
            name: Some("read_file".into()),
            arguments_fragment: r#"{"path": "a.txt"#.into(),
        },
        StreamEvent::Completion(Completion {
            finish_reason: Some("tool_calls".into()),
        }),
    ])]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("read"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert!(exec.calls.is_empty());
    assert!(!outcome.final_text.is_empty());
    assert!(outcome
        .limit_explanation
        .as_deref()
        .unwrap()
        .contains("invalid JSON"));
    assert_eq!(model.call_count(), 1);
}

#[test]
fn incomplete_stream_without_completion_is_rejected() {
    let model = FakeModel::new(vec![Script::Events(vec![StreamEvent::ToolCallDelta {
        index: 0,
        id: Some("call_x".into()),
        name: Some("status".into()),
        arguments_fragment: "{}".into(),
    }])]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("status"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert!(exec.calls.is_empty());
}

#[test]
fn duplicate_call_ids_in_one_response_are_rejected() {
    let events = vec![
        StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("same".into()),
            name: Some("read_file".into()),
            arguments_fragment: r#"{"path":"a"}"#.into(),
        },
        StreamEvent::ToolCallDelta {
            index: 1,
            id: Some("same".into()),
            name: Some("status".into()),
            arguments_fragment: "{}".into(),
        },
        StreamEvent::Completion(Completion {
            finish_reason: Some("tool_calls".into()),
        }),
    ];
    let model = FakeModel::new(vec![Script::Events(events)]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("go"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert!(exec.calls.is_empty());
    assert!(outcome.final_text.contains("duplicate tool call id"));
}

// ----------------------------------------------------------- repeat/limits ---

#[test]
fn repeated_identical_call_and_result_stops_after_three() {
    let scripts = (0..5)
        .map(|i| {
            Script::Events(tool_events(&[(
                &format!("call_{i}"),
                "status",
                r#"{"host":"lab"}"#,
            )]))
        })
        .collect();
    let model = FakeModel::new(scripts);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("check"), &mut sink);

    assert_eq!(exec.calls.len(), 3);
    assert_eq!(model.call_count(), 3);
    assert_eq!(outcome.terminal, terminal::FAILED);
    let explanation = outcome.limit_explanation.as_deref().unwrap();
    assert!(explanation.contains("3 consecutive identical tool calls"));
    // Every accepted call has a paired tool result in the persisted messages.
    let tool_messages = outcome
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .count();
    assert_eq!(tool_messages, 3);
}

#[test]
fn round_limit_stops_with_visible_explanation() {
    let scripts = vec![
        Script::Events(tool_events(&[("c1", "status", r#"{"n":1}"#)])),
        Script::Events(tool_events(&[("c2", "status", r#"{"n":2}"#)])),
        Script::Events(tool_events(&[("c3", "status", r#"{"n":3}"#)])),
    ];
    let model = FakeModel::new(scripts);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("loop").with_config(TurnConfig {
        max_tool_rounds: 2,
        max_calls: 16,
        max_text_bytes: 4096,
    });
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::BUDGET_EXHAUSTED);
    assert_eq!(exec.calls.len(), 2);
    let explanation = outcome.limit_explanation.as_deref().unwrap();
    assert!(explanation.contains("tool limit reached"));
    assert!(explanation.contains("2"));
    assert!(outcome.final_text.contains("tool limit reached"));
    // Rejected round is not persisted as dangling tool calls.
    assert!(!outcome
        .messages
        .iter()
        .any(|m| m.get("tool_calls").is_some()
            && m["tool_calls"].as_array().unwrap().len() == 1
            && m["tool_calls"][0]["id"] == "c3"));
}

#[test]
fn total_call_limit_rejects_whole_round_with_explanation() {
    let model = FakeModel::new(vec![Script::Events(tool_events(&[
        ("c1", "status", r#"{"n":1}"#),
        ("c2", "status", r#"{"n":2}"#),
        ("c3", "status", r#"{"n":3}"#),
    ]))]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("loop").with_config(TurnConfig {
        max_tool_rounds: 8,
        max_calls: 2,
        max_text_bytes: 4096,
    });
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::BUDGET_EXHAUSTED);
    assert!(exec.calls.is_empty());
    let explanation = outcome.limit_explanation.as_deref().unwrap();
    assert!(explanation.contains("total tool calls"));
    assert!(explanation.contains("of 2 total tool calls"));
}

// ------------------------------------------------------------------ retries ---

#[test]
fn transient_error_retries_once_then_succeeds() {
    let model = FakeModel::new(vec![
        Script::Error(ModelError::transient("connection reset")),
        Script::Events(text_events("recovered")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("hi"), &mut sink);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert_eq!(outcome.final_text, "recovered");
    assert_eq!(model.call_count(), 2);
    assert!(sink
        .iter()
        .any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "recovered")));
}

#[test]
fn transient_errors_retry_at_most_twice_then_fail() {
    let model = FakeModel::new(vec![
        Script::Error(ModelError::transient("e1")),
        Script::Error(ModelError::transient("e2")),
        Script::Error(ModelError::transient("e3")),
        Script::Events(text_events("should not reach")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("hi"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 3);
    let explanation = outcome.limit_explanation.as_deref().unwrap();
    assert!(explanation.contains("2 retries"));
    assert!(explanation.contains("e3"));
}

#[test]
fn auth_error_is_not_retried() {
    let model = FakeModel::new(vec![
        Script::Error(ModelError::auth("bad key")),
        Script::Events(text_events("never")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("hi"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 1);
    assert!(outcome.final_text.contains("auth error"));
    assert!(outcome.final_text.contains("bad key"));
}

#[test]
fn protocol_error_is_not_retried() {
    let model = FakeModel::new(vec![
        Script::Error(ModelError::protocol("malformed SSE")),
        Script::Events(text_events("never")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("hi"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 1);
    assert!(outcome.final_text.contains("protocol error"));
}

#[test]
fn transient_error_after_visible_text_is_not_retried() {
    let model = FakeModel::new(vec![Script::ErrorAfterText {
        text: "partial answer".into(),
        error: ModelError::transient("dropped"),
    }]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("hi"), &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 1);
    assert_eq!(outcome.final_text, "partial answer");
    assert!(sink
        .iter()
        .any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "partial answer")));
}

#[test]
fn retry_wait_is_cancelled_promptly() {
    let cancel = CancelToken::new();
    let model = FakeModel::new(vec![Script::Error(ModelError::transient_with_retry_after(
        "later",
        Duration::from_secs(30),
    ))])
    .with_cancel(cancel.clone());
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("hi").with_cancel(cancel.clone());
    let outcome = block_on(async {
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token.cancel();
        });
        let outcome = run_turn(&model, &mut exec, input, &mut |event| sink.push(event)).await;
        let _ = handle.await;
        outcome
    });

    assert_eq!(outcome.terminal, terminal::CANCELLED);
    assert_eq!(model.call_count(), 1);
}

// -------------------------------------------------------------- cancellation ---

#[test]
fn cancellation_during_model_stream_returns_cancelled() {
    let cancel = CancelToken::new();
    let model = FakeModel::new(vec![Script::EventsThenHang(vec![StreamEvent::TextDelta(
        "thinking...".into(),
    )])])
    .with_cancel(cancel.clone());
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("hi").with_cancel(cancel);
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::CANCELLED);
    assert_eq!(outcome.final_text, "thinking...");
    assert_eq!(model.call_count(), 1);
    // No assistant message was committed for the interrupted stream.
    assert!(outcome.messages.iter().all(|m| m["role"] != "assistant"));
}

#[test]
fn cancellation_during_tool_stops_further_dispatch_and_pairs_results() {
    let cancel = CancelToken::new();
    let model = FakeModel::new(vec![Script::Events(tool_events(&[
        ("call_1", "read_file", r#"{"path":"a"}"#),
        ("call_2", "status", "{}"),
    ]))]);
    let mut exec = FakeExecutor::new().cancelling_on_call(1, cancel.clone());
    let mut sink = Vec::new();
    let input = TurnInput::new("go").with_cancel(cancel);
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::CANCELLED);
    assert_eq!(exec.calls.len(), 1);
    assert_eq!(model.call_count(), 1);
    assert_eq!(outcome.tool_calls.len(), 1);
    let tool_messages: Vec<_> = outcome
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2);
    assert_eq!(tool_messages[0]["tool_call_id"], "call_1");
    assert_eq!(tool_messages[1]["tool_call_id"], "call_2");
    assert!(tool_messages[1]["content"]
        .as_str()
        .unwrap()
        .contains("cancelled before dispatch"));
}

#[test]
fn deadline_exceeded_during_stream_fails_bounded() {
    let model = FakeModel::new(vec![Script::Hang]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("hi").with_deadline(Duration::from_millis(25));
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 1);
    assert!(outcome
        .limit_explanation
        .as_deref()
        .unwrap()
        .contains("deadline"));
}

// ------------------------------------------------------------------- limits ---

#[test]
fn oversized_user_input_is_rejected_before_model_call() {
    let model = FakeModel::new(vec![Script::Events(text_events("never"))]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let input = TurnInput::new("x".repeat(16 * 1024 + 1));
    let outcome = run(&model, &mut exec, input, &mut sink);

    assert_eq!(outcome.terminal, terminal::FAILED);
    assert_eq!(model.call_count(), 0);
    assert!(outcome
        .limit_explanation
        .as_deref()
        .unwrap()
        .contains("user input"));
}

#[test]
fn oversized_tool_argument_json_is_rejected_before_dispatch() {
    let big = "a".repeat(17 * 1024);
    let args = format!(r#"{{"path":"a","content":"{big}"}}"#);
    assert!(args.len() > 16 * 1024);
    let model = FakeModel::new(vec![
        Script::Events(tool_events(&[("call_big", "write_file", &args)])),
        Script::Events(text_events("ok")),
    ]);
    let mut exec = FakeExecutor::new();
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("write"), &mut sink);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert!(exec.calls.is_empty());
    let tool_msg = outcome
        .messages
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert!(tool_msg["content"]
        .as_str()
        .unwrap()
        .contains("limit is 16384"));
}

#[test]
fn large_tool_output_is_truncated_to_16k_with_marker() {
    let big = "z".repeat(20 * 1024);
    let model = FakeModel::new(vec![
        Script::Events(tool_events(&[("call_1", "read_file", r#"{"path":"big"}"#)])),
        Script::Events(text_events("done")),
    ]);
    let mut exec = FakeExecutor::new().with_outcome("read_file", ToolOutcome::Ok(big));
    let mut sink = Vec::new();
    let outcome = run(&model, &mut exec, TurnInput::new("read"), &mut sink);

    assert_eq!(outcome.terminal, terminal::COMPLETED);
    let tool_msg = outcome
        .messages
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.len() <= 16 * 1024);
    assert!(content.contains("[truncated:"));
    assert!(content.contains("bytes omitted]"));
    // The second model call saw the bounded tool result.
    let second = model.last_messages();
    let sent = second.iter().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap();
    assert_eq!(sent, content);
}

#[test]
fn truncation_marker_respects_utf8_boundaries_and_limit() {
    let text = "é".repeat(2000); // 4000 bytes
    let bounded = bound_tool_output(&text, 100);
    assert!(bounded.len() <= 100);
    assert!(bounded.contains("[truncated:"));
    assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
    assert_eq!(bound_tool_output("short", 100), "short");
}

// --------------------------------------------------------------- steering ---

struct SteeringModel {
    calls: RefCell<usize>,
    steering: Arc<Mutex<Vec<String>>>,
    second_call_messages: RefCell<Vec<Value>>,
}

impl ModelClient for SteeringModel {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [Value],
        _tools: &'a [Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        let call = *self.calls.borrow();
        *self.calls.borrow_mut() += 1;
        if call > 0 {
            *self.second_call_messages.borrow_mut() = messages.to_vec();
        }
        let steering = self.steering.clone();
        Box::pin(async move {
            if call == 0 {
                // Owner steers while the first model round is in flight.
                steering.lock().unwrap().push("prefer logs".to_string());
                for event in tool_events(&[("c1", "read_file", "{\"path\":\"a\"}")]) {
                    on_event(event);
                }
            } else {
                for event in text_events("done") {
                    on_event(event);
                }
            }
            Ok(())
        })
    }
}

#[test]
fn steer_lands_at_next_safe_boundary_without_replacing_prior_input() {
    let steering = Arc::new(Mutex::new(Vec::new()));
    let model = SteeringModel {
        calls: RefCell::new(0),
        steering: steering.clone(),
        second_call_messages: RefCell::new(Vec::new()),
    };
    let mut exec = FakeExecutor::new();
    let input = TurnInput::new("original prompt").with_steering(steering.clone());
    let outcome = block_on(run_turn(&model, &mut exec, input, &mut |_| {}));
    assert_eq!(outcome.terminal, terminal::COMPLETED);
    assert!(
        steering.lock().unwrap().is_empty(),
        "steering consumed once"
    );
    let second = model.second_call_messages.borrow();
    let user_messages: Vec<&str> = second
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(user_messages[0], "original prompt");
    assert!(user_messages
        .iter()
        .any(|m| m.contains("[steering] prefer logs")));
    // Persisted outcome contains the original prompt and steering exactly once.
    let persisted_steer = outcome
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("[steering] prefer logs"))
        })
        .count();
    assert_eq!(persisted_steer, 1);
    let persisted_original = outcome
        .messages
        .iter()
        .filter(|m| m["content"] == "original prompt")
        .count();
    assert_eq!(persisted_original, 1);
    assert_eq!(exec.calls.len(), 1);
}
