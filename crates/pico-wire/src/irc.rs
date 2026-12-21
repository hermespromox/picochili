//! Minimal IRC client and pure line parser.
//!
//! Plain TCP only (optionally with `PASS`), no SASL. The read side enforces a
//! 1024-byte line ceiling and returns at most 512 lines per batch. `PING` is
//! answered with `PONG` automatically and `PRIVMSG` lines from other nicks are
//! translated to [`ChannelMessage`] values.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Mutex;

use crate::channel::ChannelMessage;
use crate::tls::{self, TlsError};

/// Maximum IRC line length (including CRLF), per contract.
pub const MAX_IRC_LINE: usize = 1024;
/// Maximum lines processed by one [`IrcClient::read_batch`] call.
pub const MAX_IRC_BATCH: usize = 512;
/// Maximum size of a password file read at construction.
pub const MAX_SECRET_BYTES: usize = 8 * 1024;
/// Default connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default per-operation I/O idle timeout.
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for additional buffered lines after the first one.
const BATCH_GRACE: Duration = Duration::from_millis(50);

/// IRC client error.
#[derive(Debug)]
pub enum IrcError {
    /// Invalid configuration, password file or outgoing field.
    Config(String),
    /// Network I/O error.
    Io(std::io::Error),
    /// Connect or TLS handshake timeout.
    Timeout,
    /// Malformed server data, oversized line or closed connection.
    Protocol(String),
    /// Outgoing line or password exceeds a bound.
    TooLarge(String),
    /// TLS helper failure.
    Tls(String),
}

impl fmt::Display for IrcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IrcError::Config(s) => write!(f, "invalid IRC configuration: {s}"),
            IrcError::Io(e) => write!(f, "IRC network I/O error: {e}"),
            IrcError::Timeout => f.write_str("IRC operation timed out"),
            IrcError::Protocol(s) => write!(f, "IRC protocol error: {s}"),
            IrcError::TooLarge(s) => write!(f, "IRC line too large: {s}"),
            IrcError::Tls(s) => write!(f, "IRC TLS error: {s}"),
        }
    }
}

impl std::error::Error for IrcError {}

impl From<std::io::Error> for IrcError {
    fn from(value: std::io::Error) -> Self {
        IrcError::Io(value)
    }
}

impl From<TlsError> for IrcError {
    fn from(value: TlsError) -> Self {
        match value {
            TlsError::Timeout => IrcError::Timeout,
            TlsError::Io(e) => IrcError::Io(e),
            other => IrcError::Tls(other.to_string()),
        }
    }
}

/// IRC connection configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrcConfig {
    pub host: String,
    pub port: u16,
    pub nick: String,
    pub channels: Vec<String>,
    /// Optional file containing the server `PASS` value. Read once at
    /// construction and never logged.
    pub password_file: Option<PathBuf>,
}

impl IrcConfig {
    /// Build a configuration without a server password.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        nick: impl Into<String>,
        channels: Vec<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            nick: nick.into(),
            channels,
            password_file: None,
        }
    }

    /// Attach a password file path.
    pub fn with_password_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.password_file = Some(path.into());
        self
    }
}

/// Parsed IRC line, reduced to the events the channel adapter handles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrcLine {
    /// `PING` with its token (without the leading colon).
    Ping(String),
    /// `PRIVMSG` from a nickname into a channel or private conversation.
    Privmsg {
        nick: String,
        chan: String,
        text: String,
    },
    /// Any other line, including empty or malformed input.
    Other,
}

/// Pure IRC line parser.
///
/// Handles `:nick!user@host PRIVMSG #chan :text` with trailing text that may
/// itself contain colons, `PING :token` / `PING token`, empty lines and other
/// commands. Newlines are stripped from the end if present.
pub fn parse_line(line: &str) -> IrcLine {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return IrcLine::Other;
    }
    let (prefix, rest) = if let Some(after) = line.strip_prefix(':') {
        let Some(space) = after.find(' ') else {
            return IrcLine::Other;
        };
        let prefix = &after[..space];
        let rest = after[space + 1..].trim_start_matches(' ');
        if rest.is_empty() {
            return IrcLine::Other;
        }
        (prefix, rest)
    } else {
        ("", line)
    };
    let Some(space) = rest.find(' ') else {
        return IrcLine::Other;
    };
    let command = &rest[..space];
    let params = &rest[space + 1..];
    if command.eq_ignore_ascii_case("PING") {
        return IrcLine::Ping(first_param(params).to_owned());
    }
    if !command.eq_ignore_ascii_case("PRIVMSG") {
        return IrcLine::Other;
    }
    let nick = prefix.split(['!', '@']).next().unwrap_or(prefix).trim();
    if nick.is_empty() || params.is_empty() || params.starts_with(':') {
        return IrcLine::Other;
    }
    let Some(space) = params.find(' ') else {
        return IrcLine::Other;
    };
    let chan = &params[..space];
    if chan.is_empty() {
        return IrcLine::Other;
    }
    let remainder = params[space + 1..].trim_start_matches(' ');
    let text = remainder.strip_prefix(':').unwrap_or(remainder);
    IrcLine::Privmsg {
        nick: nick.to_owned(),
        chan: chan.to_owned(),
        text: text.to_owned(),
    }
}

fn first_param(params: &str) -> &str {
    let params = params.trim_start_matches(' ');
    if let Some(rest) = params.strip_prefix(':') {
        rest
    } else {
        params.split(' ').next().unwrap_or("")
    }
}

/// Build a `PRIVMSG` line, rejecting CR/LF in the target or text.
pub fn build_privmsg(chan: &str, text: &str) -> Result<String, IrcError> {
    validate_irc_token("channel", chan)?;
    if text.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(IrcError::Config(
            "IRC message text must not contain CR, LF or NUL".to_owned(),
        ));
    }
    Ok(format!("PRIVMSG {chan} :{text}"))
}

fn validate_irc_token(name: &str, value: &str) -> Result<(), IrcError> {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0 || b.is_ascii_whitespace())
    {
        return Err(IrcError::Config(format!(
            "IRC {name} must be non-empty and contain no whitespace or controls"
        )));
    }
    Ok(())
}

fn read_secret(path: &Path) -> Result<String, IrcError> {
    let file = std::fs::File::open(path)
        .map_err(|e| IrcError::Config(format!("cannot open IRC password file: {e}")))?;
    let mut buf = Vec::new();
    file.take((MAX_SECRET_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| IrcError::Config(format!("cannot read IRC password file: {e}")))?;
    if buf.len() > MAX_SECRET_BYTES {
        return Err(IrcError::TooLarge(format!(
            "IRC password file exceeds {MAX_SECRET_BYTES} bytes"
        )));
    }
    while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        buf.pop();
    }
    let secret = String::from_utf8(buf)
        .map_err(|_| IrcError::Config("IRC password file is not UTF-8".to_owned()))?;
    if secret.is_empty() {
        return Err(IrcError::Config("IRC password file is empty".to_owned()));
    }
    if secret.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(IrcError::Config(
            "IRC password must not contain CR, LF or NUL".to_owned(),
        ));
    }
    Ok(secret)
}

/// IRC client bound to one connection.
pub struct IrcClient {
    nick: String,
    reader: BufReader<OwnedReadHalf>,
    writer: Mutex<OwnedWriteHalf>,
    counter: u64,
    io_timeout: Duration,
}

impl fmt::Debug for IrcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrcClient")
            .field("nick", &self.nick)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl IrcClient {
    /// Connect, optionally send `PASS`, then `NICK`, `USER` and `JOIN`.
    pub async fn connect(config: IrcConfig) -> Result<Self, IrcError> {
        Self::connect_with_timeout(config, CONNECT_TIMEOUT, IO_TIMEOUT).await
    }

    /// Connect with explicit timeouts.
    pub async fn connect_with_timeout(
        config: IrcConfig,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self, IrcError> {
        validate_irc_token("host", &config.host)?;
        validate_irc_token("nick", &config.nick)?;
        for channel in &config.channels {
            validate_irc_token("channel", channel)?;
        }
        let password = match &config.password_file {
            Some(path) => Some(read_secret(path)?),
            None => None,
        };
        let tcp = tls::connect_raw_tcp(&config.host, config.port, connect_timeout).await?;
        let (read_half, write_half) = tcp.into_split();
        let client = Self {
            nick: config.nick.clone(),
            reader: BufReader::new(read_half),
            writer: Mutex::new(write_half),
            counter: 0,
            io_timeout,
        };
        if let Some(password) = password {
            client.send_raw_line(&format!("PASS {password}")).await?;
        }
        client
            .send_raw_line(&format!("NICK {}", config.nick))
            .await?;
        client
            .send_raw_line(&format!("USER {} 0 * :picohermes", config.nick))
            .await?;
        for channel in &config.channels {
            client.send_raw_line(&format!("JOIN {channel}")).await?;
        }
        Ok(client)
    }

    /// Send a `PRIVMSG` to `chan`, rejecting CR/LF in either field.
    pub async fn send(&self, chan: &str, text: &str) -> Result<(), IrcError> {
        let line = build_privmsg(chan, text)?;
        self.write_line(&line).await
    }

    /// Read one bounded batch of events.
    ///
    /// Reads at most [`MAX_IRC_BATCH`] lines, each at most [`MAX_IRC_LINE`]
    /// bytes. `PING` lines are answered with `PONG`; `PRIVMSG` lines from the
    /// client's own nickname are ignored.
    pub async fn read_batch(&mut self) -> Result<Vec<ChannelMessage>, IrcError> {
        let mut messages = Vec::new();
        let mut lines = 0usize;
        while lines < MAX_IRC_BATCH {
            let line_result = if lines == 0 {
                tokio::time::timeout(
                    self.io_timeout,
                    read_line_bounded(&mut self.reader, MAX_IRC_LINE),
                )
                .await
                .map_err(|_| IrcError::Timeout)?
            } else {
                match tokio::time::timeout(
                    BATCH_GRACE,
                    read_line_bounded(&mut self.reader, MAX_IRC_LINE),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => break,
                }
            };
            let Some(line_bytes) = line_result? else {
                if lines == 0 {
                    return Err(IrcError::Protocol("IRC connection closed".to_owned()));
                }
                break;
            };
            lines += 1;
            let line = String::from_utf8_lossy(&line_bytes);
            match parse_line(&line) {
                IrcLine::Ping(token) => {
                    let token = token.replace(['\r', '\n', '\0'], "");
                    self.send_raw_line(&format!("PONG :{token}")).await?;
                }
                IrcLine::Privmsg { nick, chan, text } => {
                    if nick.eq_ignore_ascii_case(&self.nick) {
                        continue;
                    }
                    self.counter = self.counter.wrapping_add(1);
                    let ts = unix_secs();
                    let id = format!("irc:{chan}:{}@unix:{ts}", self.counter);
                    messages.push(ChannelMessage {
                        id,
                        sender_id: nick,
                        chat_id: chan,
                        text,
                        edited: false,
                    });
                }
                IrcLine::Other => {}
            }
        }
        Ok(messages)
    }

    async fn send_raw_line(&self, line: &str) -> Result<(), IrcError> {
        if line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(IrcError::Config(
                "outgoing IRC line must not contain CR, LF or NUL".to_owned(),
            ));
        }
        self.write_line(line).await
    }

    async fn write_line(&self, line: &str) -> Result<(), IrcError> {
        let mut writer = self.writer.lock().await;
        tokio::time::timeout(self.io_timeout, async {
            writer.write_all(line.as_bytes()).await?;
            writer.write_all(b"\r\n").await?;
            writer.flush().await
        })
        .await
        .map_err(|_| IrcError::Timeout)?
        .map_err(IrcError::Io)
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, IrcError> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Ok(Some(line));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len() + take > max {
                return Err(IrcError::TooLarge(format!("IRC line exceeds {max} bytes")));
            }
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(line));
        }
        let len = available.len();
        if line.len() + len > max {
            return Err(IrcError::TooLarge(format!("IRC line exceeds {max} bytes")));
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ping_with_and_without_colon() {
        assert_eq!(
            parse_line("PING :irc.example.org"),
            IrcLine::Ping("irc.example.org".to_owned())
        );
        assert_eq!(
            parse_line("PING tok123"),
            IrcLine::Ping("tok123".to_owned())
        );
        assert_eq!(
            parse_line(":server PING :abc:def"),
            IrcLine::Ping("abc:def".to_owned())
        );
        assert_eq!(parse_line("PING"), IrcLine::Other);
    }

    #[test]
    fn parses_privmsg_with_prefix_and_trailing_colons() {
        assert_eq!(
            parse_line(":alice!user@host PRIVMSG #rust :hello: world: test"),
            IrcLine::Privmsg {
                nick: "alice".to_owned(),
                chan: "#rust".to_owned(),
                text: "hello: world: test".to_owned(),
            }
        );
        assert_eq!(
            parse_line(":bob!~b@10.0.0.1 PRIVMSG #chan :"),
            IrcLine::Privmsg {
                nick: "bob".to_owned(),
                chan: "#chan".to_owned(),
                text: String::new(),
            }
        );
        assert_eq!(
            parse_line(":carol PRIVMSG hermes :hi there\r\n"),
            IrcLine::Privmsg {
                nick: "carol".to_owned(),
                chan: "hermes".to_owned(),
                text: "hi there".to_owned(),
            }
        );
    }

    #[test]
    fn ignores_empty_and_unrelated_lines() {
        assert_eq!(parse_line(""), IrcLine::Other);
        assert_eq!(parse_line("\r\n"), IrcLine::Other);
        assert_eq!(parse_line(":server 001 hermes :Welcome"), IrcLine::Other);
        assert_eq!(parse_line(":alice!u@h JOIN #chan"), IrcLine::Other);
        assert_eq!(parse_line(":alice!u@h PRIVMSG #chan"), IrcLine::Other);
        assert_eq!(parse_line("PRIVMSG #chan :no prefix"), IrcLine::Other);
    }

    #[test]
    fn builds_privmsg_and_rejects_crlf() {
        assert_eq!(
            build_privmsg("#chan", "hi: there").unwrap(),
            "PRIVMSG #chan :hi: there"
        );
        assert!(build_privmsg("#chan", "bad\r\ntext").is_err());
        assert!(build_privmsg("#chan", "bad\nline").is_err());
        assert!(build_privmsg("#bad chan", "hi").is_err());
        assert!(build_privmsg("", "hi").is_err());
    }
}
