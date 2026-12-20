//! Shared bounded buffered reader used by the HTTP response stream.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::HttpError;

pub(crate) type BoxRead = Box<dyn AsyncRead + Unpin + Send>;

pub(crate) struct Core {
    pub(crate) inner: BoxRead,
    pub(crate) buf: Vec<u8>,
    pub(crate) idle: Duration,
    pub(crate) max: usize,
    pub(crate) total: usize,
}

impl Core {
    pub(crate) async fn fill(&mut self) -> Result<bool, HttpError> {
        let mut tmp = [0u8; 4096];
        let read = tokio::time::timeout(self.idle, self.inner.read(&mut tmp))
            .await
            .map_err(|_| HttpError::Timeout)?
            .map_err(|e| HttpError::Transient(format!("response read failed: {e}")))?;
        if read > 0 {
            self.buf.extend_from_slice(&tmp[..read]);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) async fn read_line(&mut self, max: usize) -> Result<Vec<u8>, HttpError> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|window| window == b"\r\n") {
                if pos > max {
                    return Err(HttpError::Protocol("chunk line too long".to_owned()));
                }
                let line = self.buf[..pos].to_vec();
                self.buf.drain(..pos + 2);
                return Ok(line);
            }
            if self.buf.len() > max + 1 {
                return Err(HttpError::Protocol("chunk line too long".to_owned()));
            }
            if !self.fill().await? {
                return Err(HttpError::Protocol(
                    "unexpected EOF in chunked response".to_owned(),
                ));
            }
        }
    }

    pub(crate) async fn read_into(
        &mut self,
        out: &mut Vec<u8>,
        want: usize,
    ) -> Result<usize, HttpError> {
        let start = out.len();
        while out.len() - start < want {
            if self.buf.is_empty() && !self.fill().await? {
                return Err(HttpError::Protocol(
                    "unexpected EOF in response body".to_owned(),
                ));
            }
            let remaining = want - (out.len() - start);
            let take = remaining.min(self.buf.len());
            if self.total + take > self.max {
                return Err(HttpError::TooLarge(format!(
                    "response body exceeds {} bytes",
                    self.max
                )));
            }
            out.extend_from_slice(&self.buf[..take]);
            self.buf.drain(..take);
            self.total += take;
        }
        Ok(out.len() - start)
    }

    pub(crate) fn take_buffered(
        &mut self,
        out: &mut Vec<u8>,
        want: usize,
    ) -> Result<(), HttpError> {
        let take = want.min(self.buf.len());
        if self.total + take > self.max {
            return Err(HttpError::TooLarge(format!(
                "response body exceeds {} bytes",
                self.max
            )));
        }
        out.extend_from_slice(&self.buf[..take]);
        self.buf.drain(..take);
        self.total += take;
        Ok(())
    }

    pub(crate) async fn read_exact(&mut self, out: &mut [u8]) -> Result<(), HttpError> {
        let mut pos = 0usize;
        while pos < out.len() {
            if self.buf.is_empty() && !self.fill().await? {
                return Err(HttpError::Protocol(
                    "unexpected EOF in chunked response".to_owned(),
                ));
            }
            let take = (out.len() - pos).min(self.buf.len());
            out[pos..pos + take].copy_from_slice(&self.buf[..take]);
            self.buf.drain(..take);
            pos += take;
        }
        Ok(())
    }
}
