//! Bounded UTF-8 Server-Sent Events (SSE) line and frame parser shared across
//! Responses, Messages, and Chat Completions streams.

/// Defensive local ceilings on a single streaming provider response.
/// Far above any valid decision JSON or normal SSE stream, while stopping
/// runaway output or reasoning repetition locally instead of waiting for
/// remote gateway timeouts.
pub(super) const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SseEvent {
    pub(super) event: Option<String>,
    pub(super) data: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SseEventRef<'b> {
    pub(super) event: Option<&'b str>,
    pub(super) data: &'b str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SseFrameError {
    StreamByteCountOverflow,
    StreamLimitExceeded,
    FrameLimitExceeded,
    InvalidUtf8,
    UnsupportedField,
    EventWithoutData,
}

pub(super) struct SseFrameParser {
    line: Vec<u8>,
    data: String,
    event_name: Option<String>,
    ready_data: String,
    ready_event: Option<String>,
    saw_data: bool,
    first_line: bool,
    frame_bytes: usize,
    observed_bytes: usize,
    comment_count: u64,
    max_stream_bytes: usize,
    max_frame_bytes: usize,
}

impl SseFrameParser {
    pub(super) fn new() -> Self {
        Self {
            line: Vec::new(),
            data: String::new(),
            event_name: None,
            ready_data: String::new(),
            ready_event: None,
            saw_data: false,
            first_line: true,
            frame_bytes: 0,
            observed_bytes: 0,
            comment_count: 0,
            max_stream_bytes: MAX_STREAM_BYTES,
            max_frame_bytes: MAX_FRAME_BYTES,
        }
    }

    pub(super) fn observed_bytes(&self) -> usize {
        self.observed_bytes
    }

    pub(super) fn comment_count(&self) -> u64 {
        self.comment_count
    }

    pub(super) fn buffered_line_bytes(&self) -> usize {
        self.line.len()
    }

    pub(super) fn buffered_data_bytes(&self) -> usize {
        self.data.len()
    }

    pub(super) fn pending_event_name(&self) -> Option<&str> {
        self.event_name.as_deref()
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.line.is_empty() || self.saw_data || self.event_name.is_some()
    }

    /// Account for an incoming transport chunk before draining frames with `next_event`.
    pub(super) fn observe_chunk(&mut self, len: usize) -> Result<(), SseFrameError> {
        self.observed_bytes = self
            .observed_bytes
            .checked_add(len)
            .ok_or(SseFrameError::StreamByteCountOverflow)?;
        if self.observed_bytes > self.max_stream_bytes {
            return Err(SseFrameError::StreamLimitExceeded);
        }
        Ok(())
    }

    /// Zero-allocation fast-path for complete single-line `data: ...\n\n` and
    /// two-line `event: ...\ndata: ...\n\n` (LF or CRLF) frames. Returns
    /// `Ok(Some(SseEventRef))` tied directly to `'b` (releasing `&mut self`
    /// immediately), or `Ok(None)` when the caller should fall back to
    /// `next_event` (preserving exact error diagnostics, BOM handling, and
    /// multi-line `data:` concatenation).
    pub(super) fn try_next_direct_frame<'b>(
        &mut self,
        remaining: &mut &'b [u8],
    ) -> Result<Option<SseEventRef<'b>>, SseFrameError> {
        if !self.line.is_empty() || self.saw_data || self.event_name.is_some() {
            return Ok(None);
        }
        if remaining.starts_with(b"data:") {
            let Some(nl) = remaining.iter().position(|&b| b == b'\n') else {
                return Ok(None);
            };
            let advance = if remaining.get(nl + 1) == Some(&b'\n') {
                nl + 2
            } else if remaining.get(nl + 1) == Some(&b'\r') && remaining.get(nl + 2) == Some(&b'\n')
            {
                nl + 3
            } else {
                return Ok(None);
            };
            if self.frame_bytes.saturating_add(advance) > self.max_frame_bytes {
                return Ok(None);
            }
            let line_end = if remaining[nl - 1] == b'\r' {
                nl - 1
            } else {
                nl
            };
            let mut val_bytes = &remaining[5..line_end];
            if val_bytes.first() == Some(&b' ') {
                val_bytes = &val_bytes[1..];
            }
            let Ok(data) = std::str::from_utf8(val_bytes) else {
                return Ok(None);
            };
            *remaining = &remaining[advance..];
            self.first_line = false;
            self.frame_bytes = 0;
            return Ok(Some(SseEventRef { event: None, data }));
        }
        if remaining.starts_with(b"event:") {
            let Some(nl1) = remaining.iter().position(|&b| b == b'\n') else {
                return Ok(None);
            };
            let line2_start = nl1 + 1;
            if !remaining[line2_start..].starts_with(b"data:") {
                return Ok(None);
            }
            let Some(rel_nl2) = remaining[line2_start..].iter().position(|&b| b == b'\n') else {
                return Ok(None);
            };
            let nl2 = line2_start + rel_nl2;
            let advance = if remaining.get(nl2 + 1) == Some(&b'\n') {
                nl2 + 2
            } else if remaining.get(nl2 + 1) == Some(&b'\r')
                && remaining.get(nl2 + 2) == Some(&b'\n')
            {
                nl2 + 3
            } else {
                return Ok(None);
            };
            if self.frame_bytes.saturating_add(advance) > self.max_frame_bytes {
                return Ok(None);
            }
            let ev_end = if remaining[nl1 - 1] == b'\r' {
                nl1 - 1
            } else {
                nl1
            };
            let mut ev_bytes = &remaining[6..ev_end];
            if ev_bytes.first() == Some(&b' ') {
                ev_bytes = &ev_bytes[1..];
            }
            let Ok(event) = std::str::from_utf8(ev_bytes) else {
                return Ok(None);
            };
            let data_end = if remaining[nl2 - 1] == b'\r' {
                nl2 - 1
            } else {
                nl2
            };
            let mut data_bytes = &remaining[line2_start + 5..data_end];
            if data_bytes.first() == Some(&b' ') {
                data_bytes = &data_bytes[1..];
            }
            let Ok(data) = std::str::from_utf8(data_bytes) else {
                return Ok(None);
            };
            *remaining = &remaining[advance..];
            self.first_line = false;
            self.frame_bytes = 0;
            return Ok(Some(SseEventRef {
                event: Some(event),
                data,
            }));
        }
        Ok(None)
    }

    /// Zero-allocation fast-path for complete single-line `data: ...\n\n` (or `\r\n\r\n`)
    /// frames. Returns `Ok(Some(borrowed_data))` tied directly to `'b` (releasing `&mut self`
    /// immediately), or `Ok(None)` when the caller should fall back to `next_event`.
    pub(super) fn try_next_direct_data<'b>(
        &mut self,
        remaining: &mut &'b [u8],
    ) -> Result<Option<&'b str>, SseFrameError> {
        if !self.line.is_empty()
            || self.saw_data
            || self.event_name.is_some()
            || !remaining.starts_with(b"data:")
        {
            return Ok(None);
        }
        let Some(nl) = remaining.iter().position(|&b| b == b'\n') else {
            return Ok(None);
        };
        let advance = if remaining.get(nl + 1) == Some(&b'\n') {
            nl + 2
        } else if remaining.get(nl + 1) == Some(&b'\r') && remaining.get(nl + 2) == Some(&b'\n') {
            nl + 3
        } else {
            return Ok(None);
        };
        let new_frame_bytes = self.frame_bytes.saturating_add(advance);
        if new_frame_bytes > self.max_frame_bytes {
            let allowed = self.max_frame_bytes.saturating_sub(self.frame_bytes);
            *remaining = &remaining[allowed.saturating_add(1).min(remaining.len())..];
            self.frame_bytes = self.max_frame_bytes + 1;
            return Err(SseFrameError::FrameLimitExceeded);
        }
        let line_end = if nl > 0 && remaining[nl - 1] == b'\r' {
            nl - 1
        } else {
            nl
        };
        let mut val_bytes = &remaining[5..line_end];
        if val_bytes.first() == Some(&b' ') {
            val_bytes = &val_bytes[1..];
        }
        let data = std::str::from_utf8(val_bytes).map_err(|_| SseFrameError::InvalidUtf8)?;
        *remaining = &remaining[advance..];
        self.first_line = false;
        self.frame_bytes = 0;
        Ok(Some(data))
    }

    fn step_to_ready(&mut self, remaining: &mut &[u8]) -> Result<bool, SseFrameError> {
        while !remaining.is_empty() {
            if let Some(nl) = remaining.iter().position(|&b| b == b'\n') {
                let consumed = nl + 1;
                let new_frame_bytes = self.frame_bytes.saturating_add(consumed);
                if new_frame_bytes > self.max_frame_bytes {
                    let allowed = self.max_frame_bytes.saturating_sub(self.frame_bytes);
                    *remaining = &remaining[allowed.saturating_add(1).min(remaining.len())..];
                    self.frame_bytes = self.max_frame_bytes + 1;
                    return Err(SseFrameError::FrameLimitExceeded);
                }
                self.frame_bytes = new_frame_bytes;
                let chunk_line = &remaining[..nl];
                *remaining = &remaining[consumed..];

                let yielded = if self.line.is_empty() {
                    let trimmed_cr = chunk_line.strip_suffix(b"\r").unwrap_or(chunk_line);
                    self.process_complete_line(trimmed_cr)?
                } else {
                    self.line.extend_from_slice(chunk_line);
                    if self.line.last() == Some(&b'\r') {
                        self.line.pop();
                    }
                    let mut tmp = std::mem::take(&mut self.line);
                    let res = self.process_complete_line(&tmp);
                    tmp.clear();
                    self.line = tmp;
                    res?
                };
                if yielded {
                    return Ok(true);
                }
            } else {
                let consumed = remaining.len();
                let new_frame_bytes = self.frame_bytes.saturating_add(consumed);
                if new_frame_bytes > self.max_frame_bytes {
                    let allowed = self.max_frame_bytes.saturating_sub(self.frame_bytes);
                    *remaining = &remaining[allowed.saturating_add(1).min(remaining.len())..];
                    self.frame_bytes = self.max_frame_bytes + 1;
                    return Err(SseFrameError::FrameLimitExceeded);
                }
                self.frame_bytes = new_frame_bytes;
                self.line.extend_from_slice(remaining);
                *remaining = &[];
                break;
            }
        }
        Ok(false)
    }

    fn process_complete_line(&mut self, line: &[u8]) -> Result<bool, SseFrameError> {
        if line.is_empty() {
            if self.saw_data {
                std::mem::swap(&mut self.ready_data, &mut self.data);
                self.data.clear();
                self.ready_event = self.event_name.take();
                self.saw_data = false;
                self.frame_bytes = 0;
                return Ok(true);
            }
            if self.event_name.is_some() {
                return Err(SseFrameError::EventWithoutData);
            }
            self.frame_bytes = 0;
            return Ok(false);
        }
        self.parse_field_line(line)?;
        Ok(false)
    }

    /// Advance through `*remaining` until a blank-line-terminated SSE event is
    /// ready (`Ok(Some(event))`), `*remaining` is exhausted (`Ok(None)`), or a
    /// framing/limit violation occurs (`Err(err)`).
    pub(super) fn next_event(
        &mut self,
        remaining: &mut &[u8],
    ) -> Result<Option<SseEvent>, SseFrameError> {
        if let Some(frame) = self.try_next_direct_frame(remaining)? {
            return Ok(Some(SseEvent {
                event: frame.event.map(str::to_owned),
                data: frame.data.to_owned(),
            }));
        }
        if self.step_to_ready(remaining)? {
            return Ok(Some(SseEvent {
                event: self.ready_event.take(),
                data: std::mem::take(&mut self.ready_data),
            }));
        }
        Ok(None)
    }

    /// Flush any trailing non-empty line and pending frame at EOF.
    /// Streams requiring a terminating blank line before EOF should check
    /// `has_pending()` instead of calling `finish()`.
    pub(super) fn finish(&mut self) -> Result<Option<SseEvent>, SseFrameError> {
        if !self.line.is_empty() {
            let mut line = std::mem::take(&mut self.line);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if !line.is_empty() {
                self.parse_field_line(&line)?;
            }
            line.clear();
            self.line = line;
        }
        self.frame_bytes = 0;
        if self.saw_data {
            let event = SseEvent {
                event: self.event_name.take(),
                data: std::mem::take(&mut self.data),
            };
            self.saw_data = false;
            Ok(Some(event))
        } else if self.event_name.is_some() {
            Err(SseFrameError::EventWithoutData)
        } else {
            Ok(None)
        }
    }

    fn parse_field_line(&mut self, raw: &[u8]) -> Result<(), SseFrameError> {
        let mut line = std::str::from_utf8(raw).map_err(|_| SseFrameError::InvalidUtf8)?;
        if self.first_line {
            self.first_line = false;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.starts_with(':') {
            self.comment_count = self.comment_count.saturating_add(1);
            if !self.saw_data && self.event_name.is_none() {
                self.frame_bytes = 0;
            }
            return Ok(());
        }
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match name {
            "data" => {
                if self.saw_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.saw_data = true;
                Ok(())
            }
            "event" => {
                self.event_name = Some(value.to_owned());
                Ok(())
            }
            // SSE transport IDs and retry hints do not authorize a replay.
            "id" | "retry" => Ok(()),
            _ => Err(SseFrameError::UnsupportedField),
        }
    }
}
