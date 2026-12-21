//! Error type shared by the MCP client, server and codecs.

use std::fmt;

use pico_wire::HttpError;

/// Classified MCP failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpError {
    /// Spawn, pipe or stream I/O failure.
    Io(String),
    /// Malformed JSON-RPC / MCP framing or payload.
    Protocol(String),
    /// JSON-RPC error response.
    Rpc { code: i32, message: String },
    /// Per-request timeout expired.
    Timeout,
    /// Peer closed the connection / stream.
    Closed,
    /// Message exceeded [`crate::jsonrpc::MAX_MESSAGE_BYTES`].
    MessageTooLarge(usize),
    /// Tool reported `isError: true` or the executor returned an error.
    Tool(String),
    /// Underlying HTTP transport error (non-2xx status, TLS, timeout, ...).
    Http(HttpError),
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpError::Io(msg) => write!(f, "MCP I/O error: {msg}"),
            McpError::Protocol(msg) => write!(f, "MCP protocol error: {msg}"),
            McpError::Rpc { code, message } => {
                write!(f, "MCP JSON-RPC error {code}: {message}")
            }
            McpError::Timeout => f.write_str("MCP request timed out"),
            McpError::Closed => f.write_str("MCP transport closed"),
            McpError::MessageTooLarge(len) => {
                write!(f, "MCP message of {len} bytes exceeds the size limit")
            }
            McpError::Tool(msg) => write!(f, "MCP tool error: {msg}"),
            McpError::Http(err) => write!(f, "MCP HTTP error: {err}"),
        }
    }
}

impl std::error::Error for McpError {}

impl From<std::io::Error> for McpError {
    fn from(value: std::io::Error) -> Self {
        McpError::Io(value.to_string())
    }
}

impl From<HttpError> for McpError {
    fn from(value: HttpError) -> Self {
        McpError::Http(value)
    }
}
