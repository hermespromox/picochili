//! In-process tests for pico-mcp (no network, no external binaries).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use pico_agent::ToolSpec;
use pico_mcp::{
    check_notification_response, decode_message, encode_message, error_code, extract_tool_text,
    parse_http_response, parse_sse_rpc, prefixed_specs, prefixed_tool_name, read_line_bounded,
    response_from_value, ClientTransport, McpClient, McpError, McpServer, McpTool, Notification,
    Request, Response, StdioClient, StdioTransport, DEFAULT_TIMEOUT, MAX_MESSAGE_BYTES,
};
use pico_wire::HttpError;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader};

async fn send_line<R, W>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    writer: &mut W,
    payload: &[u8],
) -> Response
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer.write_all(payload).await.unwrap();
    writer.flush().await.unwrap();
    let line = read_line_bounded(reader, pending, MAX_MESSAGE_BYTES)
        .await
        .unwrap()
        .unwrap();
    serde_json::from_slice::<Response>(&line).unwrap()
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn jsonrpc_round_trip_and_error_codes() {
    let request = Request::new(json!(7), "tools/call", Some(json!({"name": "x"})));
    let encoded = encode_message(&request).unwrap();
    assert!(!encoded.contains('\n'));
    let decoded: Request =
        serde_json::from_value(decode_message(encoded.as_bytes()).unwrap()).unwrap();
    assert_eq!(decoded, request);
    assert_eq!(decoded.jsonrpc, "2.0");

    let notification = Notification::new("notifications/initialized", None);
    let encoded = encode_message(&notification).unwrap();
    assert!(encoded.contains("\"method\""));
    assert!(!encoded.contains("\"id\""));
    let decoded: Notification =
        serde_json::from_value(decode_message(encoded.as_bytes()).unwrap()).unwrap();
    assert_eq!(decoded, notification);

    let ok = Response::success(json!(7), json!({"ok": true}));
    let encoded = encode_message(&ok).unwrap();
    let parsed = response_from_value(decode_message(encoded.as_bytes()).unwrap()).unwrap();
    assert_eq!(parsed, ok);
    assert_eq!(parsed.into_result().unwrap(), json!({"ok": true}));

    for code in [
        error_code::PARSE_ERROR,
        error_code::INVALID_REQUEST,
        error_code::METHOD_NOT_FOUND,
        error_code::INVALID_PARAMS,
        error_code::INTERNAL_ERROR,
    ] {
        let err = Response::error(json!(9), code, "boom");
        let encoded = encode_message(&err).unwrap();
        let parsed = response_from_value(decode_message(encoded.as_bytes()).unwrap()).unwrap();
        assert_eq!(parsed.error.as_ref().unwrap().code, code);
        assert!(matches!(
            parsed.into_result(),
            Err(McpError::Rpc { code: got, .. }) if got == code
        ));
    }
    assert_eq!(error_code::PARSE_ERROR, -32700);
    assert_eq!(error_code::INVALID_REQUEST, -32600);
    assert_eq!(error_code::METHOD_NOT_FOUND, -32601);
    assert_eq!(error_code::INVALID_PARAMS, -32602);
    assert_eq!(error_code::INTERNAL_ERROR, -32603);
}

#[test]
fn oversized_message_rejected() {
    let huge = Notification::new("x", Some(json!({"blob": "a".repeat(MAX_MESSAGE_BYTES)})));
    match encode_message(&huge) {
        Err(McpError::MessageTooLarge(len)) => assert!(len > MAX_MESSAGE_BYTES),
        other => panic!("expected MessageTooLarge, got ok={}", other.is_ok()),
    }
    assert!(matches!(
        decode_message(&vec![b' '; MAX_MESSAGE_BYTES + 1]),
        Err(McpError::MessageTooLarge(_))
    ));
}

#[test]
fn bounded_line_reader_rejects_oversized_and_stays_synced() {
    block_on(async {
        let (mut writer, reader) = tokio::io::duplex(1024 * 1024);
        let mut payload = vec![b'a'; 5000];
        payload.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
        writer.write_all(&payload).await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);

        let mut reader = BufReader::new(reader);
        let mut pending = Vec::new();
        let err = read_line_bounded(&mut reader, &mut pending, 4096)
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::MessageTooLarge(_)));
        let next = read_line_bounded(&mut reader, &mut pending, 4096)
            .await
            .unwrap()
            .unwrap();
        let next = String::from_utf8(next).unwrap();
        assert!(next.starts_with("{\"jsonrpc\":\"2.0\""));
        assert!(read_line_bounded(&mut reader, &mut pending, 4096)
            .await
            .unwrap()
            .is_none());
    });
}

#[test]
fn prefixed_specs_sanitize_names() {
    let tools = vec![McpTool {
        name: "read.file".into(),
        description: "d".into(),
        input_schema: json!({"type": "object"}),
    }];
    let specs = prefixed_specs("my server!", &tools);
    let name = &specs[0].name;
    assert!(name.starts_with("mcp__"));
    assert!(name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    assert!(name.contains("read_file"));
    assert_eq!(specs[0].description, "d");
    assert_eq!(specs[0].parameters, json!({"type": "object"}));
    assert_eq!(
        prefixed_tool_name("srv", "tool-name"),
        "mcp__srv__tool-name"
    );
}

#[test]
fn in_process_stdio_initialize_list_call_and_errors() {
    block_on(async {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let specs = vec![
                    ToolSpec::new(
                        "echo",
                        "Echo text",
                        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
                    ),
                    ToolSpec::new(
                        "fail",
                        "Always fails",
                        json!({"type": "object", "properties": {}}),
                    ),
                ];
                let executor = |name: &str, args: &str| -> Result<String, String> {
                    match name {
                        "echo" => {
                            let value: Value =
                                serde_json::from_str(args).map_err(|e| e.to_string())?;
                            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
                            Ok(format!("echo: {text}"))
                        }
                        "fail" => Err("boom".to_string()),
                        other => Err(format!("unknown tool: {other}")),
                    }
                };
                let mut server = McpServer::new(specs.clone(), executor);
                let (server_side, client_side) = tokio::io::duplex(64 * 1024);
                let (server_read, mut server_write) = tokio::io::split(server_side);
                let server_task = tokio::task::spawn_local(async move {
                    let mut reader = BufReader::new(server_read);
                    server.serve_lines(&mut reader, &mut server_write).await
                });

                let (client_read, client_write) = tokio::io::split(client_side);
                let client = McpClient::from_transport(StdioTransport::from_io(
                    BufReader::new(client_read),
                    client_write,
                ));
                assert_eq!(client.timeout(), DEFAULT_TIMEOUT);

                let init = client.initialize().await.unwrap();
                assert_eq!(init["protocolVersion"], "2025-06-18");
                assert_eq!(init["serverInfo"]["name"], "picohermes");
                assert!(init["capabilities"]["tools"].is_object());

                let tools = client.list_tools().await.unwrap();
                assert_eq!(tools.len(), 2);
                assert_eq!(tools[0].name, "echo");
                assert_eq!(tools[0].description, "Echo text");
                assert_eq!(tools[0].input_schema["type"], "object");

                let converted = prefixed_specs("srv", &tools);
                assert_eq!(converted[0].name, "mcp__srv__echo");
                assert_eq!(converted[0].parameters, specs[0].parameters);

                assert_eq!(
                    client.call_tool("echo", r#"{"text":"hi"}"#).await.unwrap(),
                    "echo: hi"
                );
                let failed = client.call_tool("fail", "{}").await.unwrap_err();
                assert!(matches!(failed, McpError::Tool(message) if message == "boom"));
                let unknown = client.call_tool("nope", "{}").await.unwrap_err();
                assert!(matches!(
                    unknown,
                    McpError::Rpc { code, .. } if code == error_code::INVALID_PARAMS
                ));
                let missing = client.send_request("no/such", None).await.unwrap_err();
                assert!(matches!(
                    missing,
                    McpError::Rpc { code, .. } if code == error_code::METHOD_NOT_FOUND
                ));
                let bad_args = client.call_tool("echo", "[1,2]").await.unwrap_err();
                assert!(matches!(bad_args, McpError::Protocol(_)));
                client.ping().await.unwrap();

                drop(client);
                server_task.await.unwrap().unwrap();
            })
            .await;
    });
}

#[test]
fn server_rejects_malformed_and_unknown_requests() {
    block_on(async {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut server = McpServer::new(Vec::new(), |_, _| Ok("unused".to_string()));
                let (server_side, client_side) = tokio::io::duplex(64 * 1024);
                let (server_read, mut server_write) = tokio::io::split(server_side);
                let task = tokio::task::spawn_local(async move {
                    let mut reader = BufReader::new(server_read);
                    server.serve_lines(&mut reader, &mut server_write).await
                });
                let (client_read, mut client_write) = tokio::io::split(client_side);
                let mut reader = BufReader::new(client_read);
                let mut pending = Vec::new();

                let response = send_line(
                    &mut reader,
                    &mut pending,
                    &mut client_write,
                    b"{not json\n",
                )
                .await;
                assert!(response.id.is_null());
                assert_eq!(response.error.unwrap().code, error_code::PARSE_ERROR);

                let response = send_line(
                    &mut reader,
                    &mut pending,
                    &mut client_write,
                    b"{\"jsonrpc\":\"1.0\",\"id\":3,\"method\":\"ping\"}\n",
                )
                .await;
                assert_eq!(response.id, json!(3));
                assert_eq!(response.error.unwrap().code, error_code::INVALID_REQUEST);

                let response = send_line(
                    &mut reader,
                    &mut pending,
                    &mut client_write,
                    b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"nope\"}\n",
                )
                .await;
                assert_eq!(response.id, json!(4));
                assert_eq!(response.error.unwrap().code, error_code::METHOD_NOT_FOUND);

                let response = send_line(
                    &mut reader,
                    &mut pending,
                    &mut client_write,
                    b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"ghost\",\"arguments\":{}}}\n",
                )
                .await;
                assert_eq!(response.id, json!(5));
                assert_eq!(response.error.unwrap().code, error_code::INVALID_PARAMS);

                // notifications produce no response; the following ping does.
                client_write
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                    .await
                    .unwrap();
                let response = send_line(
                    &mut reader,
                    &mut pending,
                    &mut client_write,
                    b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"ping\"}\n",
                )
                .await;
                assert_eq!(response.id, json!(6));
                assert_eq!(response.error, None);
                assert_eq!(response.result, Some(json!({})));

                drop(client_write);
                drop(reader);
                task.await.unwrap().unwrap();
            })
            .await;
    });
}

#[test]
fn http_response_parsing_json_and_sse() {
    let expected = json!(1);
    let headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Mcp-Session-Id".to_string(), "sess-1".to_string()),
    ];
    let body = br#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object"}}]}}"#;
    let (response, session) = parse_http_response(200, &headers, body, &expected).unwrap();
    assert_eq!(session.as_deref(), Some("sess-1"));
    let result = response.into_result().unwrap();
    let tools: Vec<McpTool> = serde_json::from_value(result["tools"].clone()).unwrap();
    assert_eq!(tools[0].name, "t");
    assert_eq!(tools[0].description, "d");
    assert_eq!(tools[0].input_schema, json!({"type": "object"}));

    let sse_body = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"hello\"},{\"type\":\"text\",\"text\":\"world\"}]}}\n\n";
    let sse_headers = vec![(
        "content-type".to_string(),
        "text/event-stream; charset=utf-8".to_string(),
    )];
    let (response, session) = parse_http_response(200, &sse_headers, sse_body, &expected).unwrap();
    assert!(session.is_none());
    let result = response.into_result().unwrap();
    assert_eq!(extract_tool_text(&result).unwrap(), "hello\nworld");

    // SSE data split across multiple data: lines.
    let split = b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\ndata: \"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n";
    let response = parse_sse_rpc(split, &expected).unwrap();
    assert_eq!(
        extract_tool_text(&response.into_result().unwrap()).unwrap(),
        "ok"
    );
}

#[test]
fn http_error_status_mapping() {
    let expected = json!(1);
    let auth = parse_http_response(401, &[], b"unauthorized", &expected).unwrap_err();
    assert!(matches!(auth, McpError::Http(HttpError::Auth(_))));

    let headers = vec![("Retry-After".to_string(), "2".to_string())];
    let transient = parse_http_response(500, &headers, b"oops", &expected).unwrap_err();
    match transient {
        McpError::Http(HttpError::Transient(message)) => {
            assert!(message.contains("500"));
            assert!(message.contains("Retry-After: 2"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let not_found = parse_http_response(404, &[], b"nope", &expected).unwrap_err();
    assert!(matches!(not_found, McpError::Http(HttpError::Protocol(_))));

    let headers = vec![("content-type".to_string(), "application/json".to_string())];
    let mismatch = parse_http_response(
        200,
        &headers,
        br#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
        &expected,
    )
    .unwrap_err();
    assert!(matches!(mismatch, McpError::Protocol(_)));

    let session = check_notification_response(
        202,
        &[("mcp-session-id".to_string(), "abc".to_string())],
        b"",
    )
    .unwrap();
    assert_eq!(session.as_deref(), Some("abc"));
    assert!(check_notification_response(500, &[], b"fail").is_err());
}

struct HangingTransport;

impl ClientTransport for HangingTransport {
    fn exchange<'a>(&'a self, _request: Request) -> BoxFuture<'a, Result<Response, McpError>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(Response::success(json!(1), json!({})))
        })
    }

    fn notify<'a>(&'a self, _notification: Notification) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async { Ok(()) })
    }
}

#[test]
fn request_timeout_is_enforced() {
    block_on(async {
        let client =
            McpClient::from_transport(HangingTransport).with_timeout(Duration::from_millis(20));
        let err = client.send_request("ping", None).await.unwrap_err();
        assert_eq!(err, McpError::Timeout);
    });
}

#[test]
fn stdio_start_nonexistent_command_errors() {
    block_on(async {
        let result = StdioClient::start("/nonexistent/pico-mcp-test-binary", &[], &[]).await;
        assert!(matches!(result, Err(McpError::Io(_))));
    });
}
