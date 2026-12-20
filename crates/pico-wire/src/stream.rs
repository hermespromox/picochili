//! Incremental bounded HTTP response body streaming.

use crate::body::{BoxRead, Core};
use crate::error::{HttpError, HttpLimits};
use crate::http::ResponseHead;

/// Streaming HTTP response: status/headers plus bounded body chunks.
pub struct HttpStream {
    status: u16,
    headers: Vec<(String, String)>,
    core: Core,
    state: Body,
    line_max: usize,
}

enum Body {
    Length(usize),
    Chunked(Chunk),
    Close,
    Done,
}

enum Chunk {
    Size,
    Data(usize),
    Crlf,
    Trailers,
}

impl HttpStream {
    pub(crate) fn new(
        status: u16,
        headers: Vec<(String, String)>,
        inner: BoxRead,
        leftover: Vec<u8>,
        head: &ResponseHead,
        limits: HttpLimits,
    ) -> Self {
        let state = if matches!(status, 204 | 304) || head.content_length() == Some(0) {
            Body::Done
        } else if head.is_chunked() {
            Body::Chunked(Chunk::Size)
        } else if let Some(len) = head.content_length() {
            Body::Length(len)
        } else {
            Body::Close
        };
        let line_max = crate::http::MAX_CHUNK_LINE_BYTES.min(limits.stream_line_max.max(8));
        Self {
            status,
            headers,
            core: Core {
                inner,
                buf: leftover,
                idle: limits.stream_idle,
                max: limits.response_max.min(crate::http::MAX_RESPONSE_BYTES),
                total: 0,
            },
            state,
            line_max,
        }
    }

    /// Response status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Response headers (names lowercase, as parsed).
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// First header matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Next decoded body chunk, or `None` at a clean end of body.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        loop {
            match std::mem::replace(&mut self.state, Body::Done) {
                Body::Done => return Ok(None),
                Body::Length(remaining) => {
                    if remaining == 0 {
                        return Ok(None);
                    }
                    let want = remaining.min(4096);
                    let mut out = Vec::with_capacity(want);
                    let read = self.core.read_into(&mut out, want).await?;
                    let left = remaining - read;
                    self.state = if left == 0 {
                        Body::Done
                    } else {
                        Body::Length(left)
                    };
                    return Ok(Some(out));
                }
                Body::Close => {
                    if self.core.buf.is_empty() && !self.core.fill().await? {
                        return Ok(None);
                    }
                    let want = self.core.buf.len().min(4096);
                    let mut out = Vec::with_capacity(want);
                    self.core.take_buffered(&mut out, want)?;
                    self.state = Body::Close;
                    return Ok(Some(out));
                }
                Body::Chunked(phase) => match phase {
                    Chunk::Size => {
                        let line = self.core.read_line(self.line_max).await?;
                        let size_part = match line.iter().position(|&b| b == b';') {
                            Some(index) => &line[..index],
                            None => &line[..],
                        };
                        if size_part.is_empty()
                            || size_part.len() > 16
                            || !size_part.iter().all(u8::is_ascii_hexdigit)
                        {
                            return Err(HttpError::Protocol(
                                "invalid chunk size in streamed response".to_owned(),
                            ));
                        }
                        let size_text = std::str::from_utf8(size_part).map_err(|_| {
                            HttpError::Protocol("chunk size is not UTF-8".to_owned())
                        })?;
                        let size =
                            usize::try_from(u64::from_str_radix(size_text, 16).map_err(|_| {
                                HttpError::Protocol("chunk size overflow".to_owned())
                            })?)
                            .map_err(|_| HttpError::Protocol("chunk size overflow".to_owned()))?;
                        if size == 0 {
                            self.state = Body::Chunked(Chunk::Trailers);
                        } else {
                            if size > self.core.max.saturating_sub(self.core.total) {
                                return Err(HttpError::TooLarge(format!(
                                    "response body exceeds {} bytes",
                                    self.core.max
                                )));
                            }
                            self.state = Body::Chunked(Chunk::Data(size));
                        }
                    }
                    Chunk::Data(remaining) => {
                        let want = remaining.min(4096);
                        let mut out = Vec::with_capacity(want);
                        let read = self.core.read_into(&mut out, want).await?;
                        self.state = if read < remaining {
                            Body::Chunked(Chunk::Data(remaining - read))
                        } else {
                            Body::Chunked(Chunk::Crlf)
                        };
                        return Ok(Some(out));
                    }
                    Chunk::Crlf => {
                        let mut crlf = [0u8; 2];
                        self.core.read_exact(&mut crlf).await?;
                        if &crlf != b"\r\n" {
                            return Err(HttpError::Protocol(
                                "chunk data not followed by CRLF".to_owned(),
                            ));
                        }
                        self.state = Body::Chunked(Chunk::Size);
                    }
                    Chunk::Trailers => {
                        let mut bytes = 0usize;
                        let mut count = 0usize;
                        loop {
                            let line = self.core.read_line(self.line_max).await?;
                            bytes += line.len() + 2;
                            if bytes > crate::http::MAX_HEAD_BYTES {
                                return Err(HttpError::TooLarge(
                                    "chunk trailers exceed 16 KiB".to_owned(),
                                ));
                            }
                            if line.is_empty() {
                                break;
                            }
                            count += 1;
                            if count > crate::http::MAX_HEADERS {
                                return Err(HttpError::TooLarge(
                                    "too many chunk trailers".to_owned(),
                                ));
                            }
                        }
                        self.state = Body::Done;
                        return Ok(None);
                    }
                },
            }
        }
    }

    /// Alias for [`Self::next_chunk`].
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        self.next_chunk().await
    }
}
