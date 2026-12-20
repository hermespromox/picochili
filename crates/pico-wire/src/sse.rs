//! Incremental Server-Sent Events decoder with hard byte bounds.
//!
//! The decoder consumes arbitrary byte chunks (including chunks that split a
//! multi-byte UTF-8 character, a CRLF pair or a single line) and emits complete
//! events only when an empty line terminates them. It never retains more than
//! [`MAX_LINE_BYTES`] for a line or [`MAX_EVENT_BYTES`] for an assembled event.
//!
//! This is a strict decoder: invalid UTF-8, NUL bytes, lines without a colon,
//! non-numeric `retry` values and oversized lines/events are rejected instead
//! of being silently ignored. Unknown field names that are well-formed are
//! ignored, as SSE extensions require.

use std::fmt;

/// Maximum size of one line, excluding the line terminator (32 KiB).
pub const MAX_LINE_BYTES: usize = 32 * 1024;
/// Maximum size of an assembled event: data, event type and id combined (64 KiB).
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

/// A complete SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` field for this event, if present.
    pub event: Option<String>,
    /// Joined `data:` lines (`\n` between lines).
    pub data: String,
    /// Last `id:` field observed on the stream.
    pub id: Option<String>,
    /// `retry:` value observed for this event, if any.
    pub retry: Option<u32>,
}

/// Decoder failure. Once an error is returned the decoder is poisoned and must
/// be discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseError {
    /// A line exceeded [`MAX_LINE_BYTES`].
    LineTooLarge,
    /// The assembled event exceeded [`MAX_EVENT_BYTES`].
    EventTooLarge,
    /// A completed line was not valid UTF-8.
    InvalidUtf8,
    /// A NUL byte appeared in the stream.
    NulByte,
    /// A non-empty line had no `:` separator.
    MalformedLine,
    /// A `retry` field was not a decimal `u32`.
    MalformedRetry,
    /// The stream ended before a line or event was complete.
    Incomplete,
}

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            SseError::LineTooLarge => "SSE line exceeds 32 KiB",
            SseError::EventTooLarge => "SSE event exceeds 64 KiB",
            SseError::InvalidUtf8 => "SSE line is not valid UTF-8",
            SseError::NulByte => "SSE stream contains a NUL byte",
            SseError::MalformedLine => "SSE line has no field separator",
            SseError::MalformedRetry => "SSE retry field is not a u32",
            SseError::Incomplete => "SSE stream ended with an incomplete event",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for SseError {}

/// Incremental SSE decoder.
#[derive(Debug)]
pub struct SseDecoder {
    line: Vec<u8>,
    data: String,
    event_name: Option<String>,
    last_id: Option<String>,
    pending_id: Option<String>,
    pending_retry: Option<u32>,
    // Pending field lines since the last blank line.
    pending_fields: bool,
    // True immediately after CR so an immediately following LF is swallowed.
    skip_lf: bool,
    // UTF-8 BOM prefix probing at the very start of the stream.
    started: bool,
    bom_probe: Vec<u8>,
    failed: bool,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SseDecoder {
    /// Create an empty decoder.
    pub fn new() -> Self {
        Self {
            line: Vec::new(),
            data: String::new(),
            event_name: None,
            last_id: None,
            pending_id: None,
            pending_retry: None,
            pending_fields: false,
            skip_lf: false,
            started: false,
            bom_probe: Vec::with_capacity(3),
            failed: false,
        }
    }

    /// Feed a chunk of bytes and return all events completed by this chunk.
    ///
    /// If an error occurs, events completed before the bad byte are lost from
    /// the return value; use [`Self::feed_into`] when that matters.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut out = Vec::new();
        self.feed_into(chunk, &mut out)?;
        Ok(out)
    }

    /// Feed a chunk of bytes, appending completed events to `out`.
    pub fn feed_into(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.failed {
            return Err(SseError::Incomplete);
        }
        let result = self.feed_inner(chunk, out);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn feed_inner(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        for &byte in chunk {
            if !self.started {
                self.bom_probe.push(byte);
                const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
                if self.bom_probe == BOM {
                    self.started = true;
                    self.bom_probe.clear();
                    continue;
                }
                if !BOM.starts_with(&self.bom_probe) {
                    self.started = true;
                    let probe = std::mem::take(&mut self.bom_probe);
                    for p in probe {
                        self.consume_byte(p, out)?;
                    }
                }
                continue;
            }
            self.consume_byte(byte, out)?;
        }
        Ok(())
    }

    fn consume_byte(&mut self, byte: u8, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.skip_lf {
            self.skip_lf = false;
            if byte == b'\n' {
                return Ok(());
            }
        }
        match byte {
            b'\r' => {
                self.commit_line(out)?;
                self.skip_lf = true;
                Ok(())
            }
            b'\n' => {
                self.commit_line(out)?;
                Ok(())
            }
            0 => Err(SseError::NulByte),
            _ => {
                if self.line.len() >= MAX_LINE_BYTES {
                    return Err(SseError::LineTooLarge);
                }
                self.line.push(byte);
                Ok(())
            }
        }
    }

    fn event_bytes(&self, extra_data: usize, extra_meta: usize) -> usize {
        let data = if self.data.is_empty() {
            extra_data
        } else {
            self.data.len() + 1 + extra_data
        };
        let event = self.event_name.as_ref().map_or(0, String::len);
        let id = self.last_id.as_ref().map_or(0, String::len);
        let pending_id = self.pending_id.as_ref().map_or(0, String::len);
        data + event + id + pending_id + extra_meta
    }

    fn check_event_budget(&self, extra_data: usize, extra_meta: usize) -> Result<(), SseError> {
        if self.event_bytes(extra_data, extra_meta) > MAX_EVENT_BYTES {
            Err(SseError::EventTooLarge)
        } else {
            Ok(())
        }
    }

    fn commit_line(&mut self, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.line.is_empty() {
            return self.dispatch(out);
        }
        let text = std::str::from_utf8(&self.line).map_err(|_| SseError::InvalidUtf8)?;
        if text.starts_with(':') {
            // Comment / keepalive line. It does not start or change an event.
            self.line.clear();
            return Ok(());
        }
        let Some((field, raw_value)) = text.split_once(':') else {
            return Err(SseError::MalformedLine);
        };
        if field.is_empty() {
            return Err(SseError::MalformedLine);
        }
        let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
        match field {
            "data" => {
                self.check_event_budget(value.len(), 0)?;
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.pending_fields = true;
            }
            "event" => {
                // Replacing an event type releases the old budget.
                let old = self.event_name.as_ref().map_or(0, String::len);
                let new_len = value.len();
                let current = self.event_bytes(0, 0).saturating_sub(old);
                if current + new_len > MAX_EVENT_BYTES {
                    return Err(SseError::EventTooLarge);
                }
                self.event_name = Some(value.to_owned());
                self.pending_fields = true;
            }
            "id" => {
                let old = self.pending_id.as_ref().map_or(0, String::len);
                let current = self.event_bytes(0, 0).saturating_sub(old);
                if current + value.len() > MAX_EVENT_BYTES {
                    return Err(SseError::EventTooLarge);
                }
                self.pending_id = Some(value.to_owned());
                self.pending_fields = true;
            }
            "retry" => {
                if value.is_empty()
                    || value.len() > 10
                    || !value.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(SseError::MalformedRetry);
                }
                let retry = value.parse::<u32>().map_err(|_| SseError::MalformedRetry)?;
                self.pending_retry = Some(retry);
                self.pending_fields = true;
            }
            _ => {
                // Unknown field: well-formed extension, ignore.
            }
        }
        self.line.clear();
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        // A blank line ends the current event even when it has no data.
        self.line.clear();
        if self.data.is_empty() {
            self.event_name = None;
            self.pending_id = None;
            self.pending_retry = None;
            self.pending_fields = false;
            return Ok(());
        }
        if let Some(id) = self.pending_id.take() {
            self.last_id = Some(id);
        }
        let data = std::mem::take(&mut self.data);
        let event = self.event_name.take();
        let retry = self.pending_retry.take();
        self.pending_fields = false;
        out.push(SseEvent {
            event,
            data,
            id: self.last_id.clone(),
            retry,
        });
        Ok(())
    }

    /// Signal end of stream.
    ///
    /// Returns `Ok(())` only when no partial line or unterminated event is
    /// buffered. An event that has data but no terminating blank line is
    /// reported as [`SseError::Incomplete`] and is never emitted as complete.
    pub fn finish(self) -> Result<(), SseError> {
        if self.failed {
            return Err(SseError::Incomplete);
        }
        if !self.started && !self.bom_probe.is_empty() {
            // The stream ended in the middle of a possible BOM; treat as a
            // partial (and invalid) line rather than a complete event.
            return Err(SseError::Incomplete);
        }
        if !self.line.is_empty() || self.pending_fields {
            return Err(SseError::Incomplete);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(decoder: &mut SseDecoder, chunks: &[&[u8]]) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        for chunk in chunks {
            decoder.feed_into(chunk, &mut events)?;
        }
        Ok(events)
    }

    #[test]
    fn simple_lf_event() {
        let mut d = SseDecoder::new();
        let events = d.feed(b"data: hello\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[0].event, None);
        d.finish().unwrap();
    }

    #[test]
    fn crlf_and_cr_terminators() {
        let mut d = SseDecoder::new();
        let events = feed_all(
            &mut d,
            &[b"data: one\r\n\r\ndata: two\r\rdata: three\n", b"\n"],
        )
        .unwrap();
        assert_eq!(
            events.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(),
            vec!["one", "two", "three"]
        );
        d.finish().unwrap();
    }

    #[test]
    fn crlf_split_across_chunks() {
        let mut d = SseDecoder::new();
        let events = feed_all(
            &mut d,
            &[
                b"data: a\r",
                b"\n",
                b"\r",
                b"\n",
                b"data: b\r",
                b"\ndata: c\r",
                b"\n\r",
                b"\n",
            ],
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b\nc");
        d.finish().unwrap();
    }

    #[test]
    fn fragmented_utf8_multibyte() {
        let text = "data: é😀\n\n";
        let mut d = SseDecoder::new();
        let mut events = Vec::new();
        for byte in text.as_bytes() {
            d.feed_into(&[*byte], &mut events).unwrap();
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "é😀");
        d.finish().unwrap();
    }

    #[test]
    fn multiple_data_lines_join_with_newline() {
        let mut d = SseDecoder::new();
        let events = d.feed(b"data: a\ndata: b\ndata:  c\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "a\nb\n c");
        d.finish().unwrap();
    }

    #[test]
    fn comments_and_keepalive_ignored() {
        let mut d = SseDecoder::new();
        let events = d.feed(b": keepalive\n\ndata: x\n:comment\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
        d.finish().unwrap();
    }

    #[test]
    fn split_json_across_chunks_and_data_lines() {
        let mut d = SseDecoder::new();
        let events = feed_all(
            &mut d,
            &[
                b"data: {\"a\":\n",
                b"data: 1,\"s\":\"caf",
                b"\xC3\xA9\"}\n\n",
            ],
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        let value: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(value["a"], 1);
        assert_eq!(value["s"], "café");
        assert!(events[0].data.contains('\n'));
        d.finish().unwrap();
    }

    #[test]
    fn json_fragments_across_separate_events_are_preserved() {
        // Some providers emit a JSON document in pieces even across SSE event
        // boundaries. The decoder must not interpret or corrupt the payload;
        // consumers reassemble it themselves.
        let mut d = SseDecoder::new();
        let events = d
            .feed(b"data: {\"a\":\ndata: 1}\n\ndata: {\"b\":2}\n\n")
            .unwrap();
        assert_eq!(events.len(), 2);
        let joined = format!("{}{}", events[0].data, events[1].data);
        assert_eq!(joined, "{\"a\":\n1}{\"b\":2}");
        assert_eq!(events[0].data, "{\"a\":\n1}");
        d.finish().unwrap();
    }

    #[test]
    fn event_id_and_retry_fields() {
        let mut d = SseDecoder::new();
        let events = d
            .feed(b"event: delta\nid: 7\nretry: 1500\ndata: x\n\ndata: y\n\n")
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("delta"));
        assert_eq!(events[0].id.as_deref(), Some("7"));
        assert_eq!(events[0].retry, Some(1500));
        assert_eq!(events[1].event, None);
        assert_eq!(events[1].id.as_deref(), Some("7"));
        assert_eq!(events[1].retry, None);
        d.finish().unwrap();
    }

    #[test]
    fn event_type_resets_when_blank_line_has_no_data() {
        let mut d = SseDecoder::new();
        let events = d
            .feed(b"event: stale\n\n: keepalive\n\ndata: fresh\n\n")
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, None);
        assert_eq!(events[0].data, "fresh");
        d.finish().unwrap();
    }

    #[test]
    fn line_at_limit_is_accepted_and_over_limit_rejected() {
        let prefix = b"data: ";
        let payload_len = MAX_LINE_BYTES - prefix.len();
        let mut line = Vec::with_capacity(MAX_LINE_BYTES);
        line.extend_from_slice(prefix);
        line.extend(std::iter::repeat(b'a').take(payload_len));
        assert_eq!(line.len(), MAX_LINE_BYTES);
        let mut input = line.clone();
        input.extend_from_slice(b"\n\n");
        let mut d = SseDecoder::new();
        let events = d.feed(&input).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.len(), payload_len);

        let mut over = line;
        over.push(b'a');
        let mut d = SseDecoder::new();
        assert_eq!(d.feed(&over), Err(SseError::LineTooLarge));
    }

    #[test]
    fn assembled_event_over_limit_rejected() {
        let chunk = vec![b'x'; 30_000];
        let mut line = b"data: ".to_vec();
        line.extend_from_slice(&chunk);
        line.push(b'\n');
        let mut d = SseDecoder::new();
        let mut out = Vec::new();
        d.feed_into(&line, &mut out).unwrap();
        d.feed_into(&line, &mut out).unwrap();
        assert!(out.is_empty());
        // Third line would exceed 64 KiB assembled.
        let err = d.feed_into(&line, &mut out).unwrap_err();
        assert_eq!(err, SseError::EventTooLarge);
    }

    #[test]
    fn invalid_utf8_rejected() {
        let mut d = SseDecoder::new();
        let err = d.feed(b"data: \xFF\n\n").unwrap_err();
        assert_eq!(err, SseError::InvalidUtf8);
    }

    #[test]
    fn nul_byte_rejected() {
        let mut d = SseDecoder::new();
        let err = d.feed(b"data: a\0b\n\n").unwrap_err();
        assert_eq!(err, SseError::NulByte);
    }

    #[test]
    fn malformed_line_without_colon_rejected() {
        let mut d = SseDecoder::new();
        let err = d.feed(b"garbage\n\n").unwrap_err();
        assert_eq!(err, SseError::MalformedLine);
    }

    #[test]
    fn bad_retry_rejected() {
        let mut d = SseDecoder::new();
        assert_eq!(d.feed(b"retry: nope\n\n"), Err(SseError::MalformedRetry));
        let mut d = SseDecoder::new();
        assert_eq!(
            d.feed(b"retry: 999999999999\n\n"),
            Err(SseError::MalformedRetry)
        );
    }

    #[test]
    fn early_eof_never_completes_event() {
        let mut d = SseDecoder::new();
        let events = d.feed(b"data: partial\n").unwrap();
        assert!(events.is_empty());
        assert_eq!(d.finish(), Err(SseError::Incomplete));

        let mut d = SseDecoder::new();
        assert!(d.feed(b"data: no-terminator").unwrap().is_empty());
        assert_eq!(d.finish(), Err(SseError::Incomplete));

        let mut d = SseDecoder::new();
        assert_eq!(d.feed(b"data: x\n").unwrap().len(), 0);
        assert_eq!(d.finish(), Err(SseError::Incomplete));
    }

    #[test]
    fn clean_eof_after_complete_event_is_ok() {
        let mut d = SseDecoder::new();
        let events = d.feed(b"data: ok\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(d.finish(), Ok(()));

        let empty = SseDecoder::new();
        assert_eq!(empty.finish(), Ok(()));
    }

    #[test]
    fn utf8_bom_is_stripped_even_when_fragmented() {
        let mut d = SseDecoder::new();
        let events = feed_all(&mut d, &[b"\xEF", b"\xBB", b"\xBFdata: bom\n\n"]).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "bom");
        d.finish().unwrap();
    }

    #[test]
    fn partial_bom_at_eof_is_incomplete() {
        let mut d = SseDecoder::new();
        d.feed(b"\xEF\xBB").unwrap();
        assert_eq!(d.finish(), Err(SseError::Incomplete));
    }
}
