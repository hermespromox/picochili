//! MCP (Model Context Protocol) client and server.
//!
//! * JSON-RPC 2.0 core types and bounded line framing ([`jsonrpc`]).
//! * stdio and Streamable HTTP clients ([`client`], [`http`]).
//! * stdio server with injected tool specs and executor ([`server`]).
#![forbid(unsafe_code)]

pub mod client;
pub mod error;
pub mod http;
pub mod jsonrpc;
pub mod server;

pub use client::{
    extract_tool_text, prefixed_specs, prefixed_tool_name, sanitize_tool_name, ClientTransport,
    HttpClient, HttpTransport, McpClient, McpTool, StdioClient, StdioTransport, CLIENT_NAME,
    DEFAULT_TIMEOUT, PROTOCOL_VERSION,
};
pub use error::McpError;
pub use http::{
    check_notification_response, parse_http_response, parse_rpc_body, parse_sse_rpc, status_error,
};
pub use jsonrpc::{
    decode_message, encode_message, error_code, read_line_bounded, response_from_value,
    Notification, Request, Response, RpcError, JSONRPC_VERSION, MAX_MESSAGE_BYTES,
};
pub use server::McpServer;
