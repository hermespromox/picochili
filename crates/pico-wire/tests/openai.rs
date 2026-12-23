mod common;

use common::{block_on, MockResponse, TestServer};
use pico_wire::openai::{ChatRequest, OpenAiClient, ProviderEvent};
use pico_wire::HttpError;

const SSE_STREAM: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",",
    "\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
    "\"function\":{\"arguments\":\"th\\\":\\\"x\\\"}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",",
    "\"function\":{\"name\":\"list_dir\",\"arguments\":\"\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,",
    "\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/\\\"}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);

fn request() -> ChatRequest {
    ChatRequest {
        model: "test-model".to_owned(),
        messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
        tools: vec![serde_json::json!({
            "type": "function",
            "function": {"name": "read_file", "parameters": {"type": "object"}}
        })],
        max_tokens: Some(64),
        user_content: None,
        reasoning_effort: None,
    }
}

#[test]
fn streams_text_two_tool_calls_and_usage_through_mock_completions() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/proxy/v1/chat/completions");
            assert_eq!(req.header("authorization"), Some("Bearer test-key"));
            assert_eq!(req.header("content-type"), Some("application/json"));
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["max_tokens"], 64);
            assert!(body["tools"].is_array());
            MockResponse::text(200, "text/event-stream", SSE_STREAM.as_bytes().to_vec()).chunked(41)
        })
        .await;
        let client = server.client();
        let openai = OpenAiClient::new(client, server.url("/proxy/v1/"), "test-key".to_owned());
        let mut events = Vec::new();
        openai
            .stream_chat(request(), &mut |event| events.push(event))
            .await
            .expect("stream_chat");

        assert_eq!(events[0], ProviderEvent::TextDelta("Hel".to_owned()));
        assert_eq!(events[1], ProviderEvent::TextDelta("lo".to_owned()));
        let mut text = String::new();
        let mut calls: Vec<(Option<String>, Option<String>, String)> =
            vec![(None, None, String::new()); 2];
        let mut usage = None;
        let mut completion = None;
        for event in &events {
            match event {
                ProviderEvent::TextDelta(delta) => text.push_str(delta),
                ProviderEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_fragment,
                } => {
                    let slot = &mut calls[*index];
                    if id.is_some() {
                        slot.0 = id.clone();
                    }
                    if name.is_some() {
                        slot.1 = name.clone();
                    }
                    slot.2.push_str(arguments_fragment);
                }
                ProviderEvent::Usage {
                    input_tokens,
                    output_tokens,
                } => usage = Some((*input_tokens, *output_tokens)),
                ProviderEvent::Completion { finish_reason } => {
                    completion = Some(finish_reason.clone())
                }
            }
        }
        assert_eq!(text, "Hello");
        assert_eq!(calls[0].0.as_deref(), Some("call_a"));
        assert_eq!(calls[0].1.as_deref(), Some("read_file"));
        assert_eq!(calls[0].2, "{\"path\":\"x\"}");
        assert_eq!(calls[1].0.as_deref(), Some("call_b"));
        assert_eq!(calls[1].1.as_deref(), Some("list_dir"));
        assert_eq!(calls[1].2, "{\"path\":\"/\"}");
        assert_eq!(usage, Some((10, 5)));
        assert_eq!(completion, Some(Some("tool_calls".to_owned())));
        assert_eq!(server.requests().len(), 1);
    });
}

#[test]
fn sends_reasoning_effort_only_when_requested() {
    block_on(async {
        let server = TestServer::start(|req| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["reasoning_effort"], "high");
            MockResponse::text(200, "text/event-stream", SSE_STREAM.as_bytes().to_vec())
        })
        .await;
        let openai = OpenAiClient::new(server.client(), server.url("/v1"), "test-key".to_owned());
        let mut req = request();
        req.reasoning_effort = Some("high".to_owned());
        openai
            .stream_chat(req, &mut |_| {})
            .await
            .expect("stream_chat");
        assert_eq!(server.requests().len(), 1);
    });
}

#[test]
fn maps_unauthorized_to_auth() {
    block_on(async {
        let server =
            TestServer::start(|_| MockResponse::json(401, br#"{"error":"bad key"}"#.to_vec()))
                .await;
        let openai = OpenAiClient::new(server.client(), server.url("/v1"), "bad".to_owned());
        let error = openai
            .stream_chat(request(), &mut |_| {})
            .await
            .expect_err("401 must fail");
        assert!(
            matches!(error, HttpError::Auth(_)),
            "unexpected error: {error:?}"
        );
    });
}

#[test]
fn maps_rate_limit_to_transient_with_retry_after() {
    block_on(async {
        let server = TestServer::start(|_| {
            MockResponse::json(429, br#"{"error":"slow down"}"#.to_vec())
                .with_header("Retry-After", "7")
        })
        .await;
        let openai = OpenAiClient::new(server.client(), server.url("/v1"), "key".to_owned());
        let error = openai
            .stream_chat(request(), &mut |_| {})
            .await
            .expect_err("429 must fail");
        assert!(
            matches!(error, HttpError::Transient(_)),
            "unexpected error: {error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("429"), "missing status: {text}");
        assert!(
            text.contains("Retry-After: 7"),
            "missing retry-after: {text}"
        );
    });
}

#[test]
fn malformed_sse_json_is_protocol_error() {
    block_on(async {
        let server = TestServer::start(|_| {
            MockResponse::text(200, "text/event-stream", b"data: {not json}\n\n".to_vec())
        })
        .await;
        let openai = OpenAiClient::new(server.client(), server.url("/v1"), "key".to_owned());
        let error = openai
            .stream_chat(request(), &mut |_| {})
            .await
            .expect_err("malformed event must fail");
        assert!(
            matches!(error, HttpError::Protocol(_)),
            "unexpected error: {error:?}"
        );
    });
}
