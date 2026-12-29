//! Ephemeral projection of the requester-facing field of an ordinary decision.
//! The collector establishes the carrier. This parser streams `"reply"` live as
//! soon as it arrives while validating `version` in `{4, 5}`, `invocation == expected`,
//! and JSON structure whenever those fields appear (immediately withdrawing on
//! any mismatch or invalid completion). It never returns a decision or
//! participates in transport, validation, or adoption.
use std::collections::{hash_map::RandomState, HashSet};
use std::hash::{BuildHasher, DefaultHasher, Hasher};
use std::time::{Duration, Instant};

const EXCERPT_BYTES: usize = 4096;
const EXCERPT_COMPACT_THRESHOLD: usize = EXCERPT_BYTES * 2;
// Scratch budgets apply only to this optional preview. Total decision length,
// strings, arrays and the number of sequential containers have no such limit.
const OPEN_CONTAINERS: usize = 512;
const OPEN_OBJECT_KEYS: usize = 16_384;

pub(super) struct PublicReply {
    invocation: Box<str>,
    invocation_bytes: usize,
    invocation_seen: bool,
    version_seen: bool,
    cursor: Cursor,
    frames: Vec<Frame>,
    token: Token,
    field: Field,
    root_key: String,
    hash_builder: RandomState,
    key_hash: DefaultHasher,
    open_keys: usize,
    excerpt: String,
    excerpt_revision: u64,
    truncated: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Cursor {
    Root,
    FirstKey,
    Key,
    Colon,
    FirstItem,
    Value,
    AfterValue,
    Done,
    Invalid,
}

enum Frame {
    Object(HashSet<u64>),
    Array,
}

enum Token {
    None,
    String(Text, Decoder),
    Literal(&'static [u8]),
    Number(Number),
    Version,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Other,
    Version,
    Invocation,
    Reply,
}

#[derive(Clone, Copy)]
enum Text {
    Ignored,
    Key,
    Invocation,
    Reply,
}

impl PublicReply {
    pub(super) fn new(invocation: &str) -> Self {
        let hash_builder = RandomState::new();
        Self {
            invocation: invocation.into(),
            invocation_bytes: 0,
            invocation_seen: false,
            version_seen: false,
            cursor: if invocation.is_empty() {
                Cursor::Invalid
            } else {
                Cursor::Root
            },
            frames: Vec::new(),
            token: Token::None,
            field: Field::Other,
            root_key: String::new(),
            key_hash: hash_builder.build_hasher(),
            hash_builder,
            open_keys: 0,
            excerpt: String::new(),
            excerpt_revision: 0,
            truncated: false,
        }
    }

    pub(super) fn current(&self) -> Option<(&str, bool)> {
        (self.cursor != Cursor::Invalid && !self.excerpt.is_empty())
            .then_some((&self.excerpt, self.truncated))
    }

    fn visible_state(&self) -> Option<(u64, bool)> {
        self.current()
            .map(|(_, truncated)| (self.excerpt_revision, truncated))
    }

    pub(super) fn push(&mut self, fragment: impl AsRef<[u8]>) -> bool {
        if self.cursor == Cursor::Invalid {
            return false;
        }
        let before = self.visible_state();
        for &byte in fragment.as_ref() {
            if self.consume(byte).is_err() {
                self.invalidate();
                break;
            }
        }
        if self.cursor != Cursor::Invalid && self.excerpt.len() > EXCERPT_BYTES {
            self.trim_excerpt_to_tail();
        }
        before != self.visible_state()
    }

    pub(super) fn finish(&mut self) -> bool {
        let before = self.visible_state();
        if self.cursor != Cursor::Done || !self.version_seen || !self.invocation_seen {
            self.invalidate();
        }
        before != self.visible_state()
    }

    fn invalidate(&mut self) {
        self.cursor = Cursor::Invalid;
        self.excerpt.clear();
        self.excerpt_revision = self.excerpt_revision.wrapping_add(1);
        self.frames.clear();
    }

    fn trim_excerpt_to_tail(&mut self) {
        if self.excerpt.len() <= EXCERPT_BYTES {
            return;
        }
        let mut start = self.excerpt.len() - EXCERPT_BYTES;
        while start < self.excerpt.len() && !self.excerpt.is_char_boundary(start) {
            start += 1;
        }
        let bytes = self.excerpt.as_bytes();
        let lookahead_end = (start + 32).min(bytes.len());
        if let Some(rel_ws) = bytes[start..lookahead_end]
            .iter()
            .position(|&b| matches!(b, b' ' | b'\n' | b'\t'))
        {
            let after_ws = start + rel_ws + 1;
            if after_ws < bytes.len() && self.excerpt.is_char_boundary(after_ws) {
                start = after_ws;
            }
        }
        self.excerpt.drain(..start);
    }

    fn consume(&mut self, byte: u8) -> Result<(), ()> {
        match &mut self.token {
            Token::String(purpose, decoder) => {
                let purpose = *purpose;
                return match decoder.push(byte)? {
                    Decoded::More => Ok(()),
                    Decoded::Char(ch) => self.character(purpose, ch),
                    Decoded::End => self.end_string(purpose),
                };
            }
            Token::Literal(rest) => {
                let (&next, tail) = rest.split_first().ok_or(())?;
                if byte != next {
                    return Err(());
                }
                if tail.is_empty() {
                    self.end_value();
                } else {
                    *rest = tail;
                }
                return Ok(());
            }
            Token::Number(number) => {
                if number.advance(byte)? {
                    return Ok(());
                }
                self.end_value();
            }
            Token::Version => {
                // A single '4' or '5' is not the integer 4 or 5 until a delimiter arrives.
                if !delimiter(byte) {
                    return Err(());
                }
                self.version_seen = true;
                self.end_value();
            }
            Token::None => {}
        }
        if whitespace(byte) {
            return Ok(());
        }
        match (self.cursor, byte) {
            (Cursor::Root, b'{') => self.open(true),
            (Cursor::FirstKey | Cursor::Key, b'"') => {
                self.root_key.clear();
                self.key_hash = self.hash_builder.build_hasher();
                self.token = Token::String(Text::Key, Decoder::Plain);
                Ok(())
            }
            (Cursor::Colon, b':') => {
                self.cursor = Cursor::Value;
                Ok(())
            }
            (Cursor::FirstKey | Cursor::AfterValue, b'}')
                if matches!(self.frames.last(), Some(Frame::Object(_))) =>
            {
                self.close()
            }
            (Cursor::FirstItem | Cursor::AfterValue, b']')
                if matches!(self.frames.last(), Some(Frame::Array)) =>
            {
                self.close()
            }
            (Cursor::FirstItem | Cursor::Value, _) => self.start_value(byte),
            (Cursor::AfterValue, b',') => {
                self.cursor = match self.frames.last().ok_or(())? {
                    Frame::Array => Cursor::Value,
                    Frame::Object(_) => Cursor::Key,
                };
                Ok(())
            }
            // Ignore trailing markdown closing backticks (` ``` `) arriving after a complete
            // top-level DecisionV5 JSON object so fenced streams retain their live preview
            // until `finish()` runs `terminal(&normalized)`.
            (Cursor::Done, b'`') => Ok(()),
            _ => Err(()),
        }
    }

    fn open(&mut self, object: bool) -> Result<(), ()> {
        if self.frames.len() == OPEN_CONTAINERS {
            return Err(());
        }
        if object {
            self.frames.push(Frame::Object(HashSet::new()));
            self.cursor = Cursor::FirstKey;
        } else {
            self.frames.push(Frame::Array);
            self.cursor = Cursor::FirstItem;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), ()> {
        if let Frame::Object(keys) = self.frames.pop().ok_or(())? {
            self.open_keys -= keys.len();
        }
        self.end_value();
        Ok(())
    }

    fn end_value(&mut self) {
        self.token = Token::None;
        self.cursor = if self.frames.is_empty() {
            Cursor::Done
        } else {
            Cursor::AfterValue
        };
    }

    fn start_value(&mut self, byte: u8) -> Result<(), ()> {
        let field = if self.frames.len() == 1 {
            self.field
        } else {
            Field::Other
        };
        self.token = match (field, byte) {
            (Field::Version, b'4' | b'5') => Token::Version,
            (Field::Invocation, b'"') => Token::String(Text::Invocation, Decoder::Plain),
            (Field::Reply, b'"') => Token::String(Text::Reply, Decoder::Plain),
            (Field::Reply | Field::Other, b'n') => Token::Literal(b"ull"),
            (Field::Other, b'"') => Token::String(Text::Ignored, Decoder::Plain),
            (Field::Other, b'{') => return self.open(true),
            (Field::Other, b'[') => return self.open(false),
            (Field::Other, b't') => Token::Literal(b"rue"),
            (Field::Other, b'f') => Token::Literal(b"alse"),
            (Field::Other, b'-') => Token::Number(Number::Sign),
            (Field::Other, b'0') => Token::Number(Number::Zero),
            (Field::Other, b'1'..=b'9') => Token::Number(Number::Integer),
            _ => return Err(()),
        };
        Ok(())
    }

    fn character(&mut self, purpose: Text, ch: char) -> Result<(), ()> {
        match purpose {
            Text::Ignored => {}
            Text::Key => {
                let mut encoded = [0; 4];
                self.key_hash.write(ch.encode_utf8(&mut encoded).as_bytes());
                // One character beyond the longest projected key distinguishes
                // a long unrelated name beginning with "invocation".
                if self.frames.len() == 1 && self.root_key.len() <= "invocation".len() {
                    self.root_key.push(ch);
                }
            }
            Text::Invocation => {
                let mut encoded = [0; 4];
                let part = ch.encode_utf8(&mut encoded);
                if !self.invocation.as_bytes()[self.invocation_bytes..].starts_with(part.as_bytes())
                {
                    return Err(());
                }
                self.invocation_bytes += part.len();
            }
            Text::Reply => {
                self.excerpt.push(ch);
                self.excerpt_revision = self.excerpt_revision.wrapping_add(1);
                if self.excerpt.len() > EXCERPT_BYTES {
                    self.truncated = true;
                    if self.excerpt.len() > EXCERPT_COMPACT_THRESHOLD {
                        self.trim_excerpt_to_tail();
                    }
                }
            }
        }
        Ok(())
    }

    fn end_string(&mut self, purpose: Text) -> Result<(), ()> {
        if let Text::Key = purpose {
            let Some(Frame::Object(keys)) = self.frames.last_mut() else {
                return Err(());
            };
            // Hash decoded key characters, so an escaped spelling cannot mask a
            // duplicate. A collision conservatively withdraws only this preview.
            if self.open_keys == OPEN_OBJECT_KEYS || !keys.insert(self.key_hash.finish()) {
                return Err(());
            }
            self.open_keys += 1;
            if self.frames.len() == 1 {
                self.field = match self.root_key.as_str() {
                    "version" => Field::Version,
                    "invocation" => Field::Invocation,
                    "reply" => Field::Reply,
                    _ => Field::Other,
                };
            }
            self.token = Token::None;
            self.cursor = Cursor::Colon;
        } else {
            if let Text::Invocation = purpose {
                if self.invocation_bytes != self.invocation.len() {
                    return Err(());
                }
                self.invocation_seen = true;
            }
            self.end_value();
        }
        Ok(())
    }
}

fn whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}
fn delimiter(byte: u8) -> bool {
    whitespace(byte) || matches!(byte, b',' | b'}' | b']')
}

#[derive(Clone, Copy)]
enum Number {
    Sign,
    Zero,
    Integer,
    Dot,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
}

impl Number {
    // False leaves the terminating separator for the structural parser.
    fn advance(&mut self, byte: u8) -> Result<bool, ()> {
        use Number::*;
        *self = match (*self, byte) {
            (Sign, b'0') => Zero,
            (Sign, b'1'..=b'9') | (Integer, b'0'..=b'9') => Integer,
            (Zero | Integer, b'.') => Dot,
            (Dot | Fraction, b'0'..=b'9') => Fraction,
            (Zero | Integer | Fraction, b'e' | b'E') => Exponent,
            (Exponent, b'-' | b'+') => ExponentSign,
            (Exponent | ExponentSign | ExponentDigits, b'0'..=b'9') => ExponentDigits,
            (Zero | Integer | Fraction | ExponentDigits, b) if delimiter(b) => return Ok(false),
            _ => return Err(()),
        };
        Ok(true)
    }
}

enum Decoded {
    More,
    Char(char),
    End,
}

#[derive(Clone, Copy)]
enum Decoder {
    Plain,
    Escape,
    Hex {
        value: u16,
        digits: u8,
        high: Option<u16>,
    },
    LowSlash(u16),
    LowU(u16),
    Utf8 {
        bytes: [u8; 4],
        len: usize,
    },
}

impl Decoder {
    fn push(&mut self, byte: u8) -> Result<Decoded, ()> {
        use Decoded::*;
        match *self {
            Self::Plain => match byte {
                b'"' => return Ok(End),
                b'\\' => *self = Self::Escape,
                0..=0x1f => return Err(()),
                0x20..=0x7f => return Ok(Char(char::from(byte))),
                0xc2..=0xf4 => {
                    *self = Self::Utf8 {
                        bytes: [byte, 0, 0, 0],
                        len: 1,
                    }
                }
                _ => return Err(()),
            },
            Self::Escape => {
                *self = Self::Plain;
                match byte {
                    b'"' | b'\\' | b'/' => return Ok(Char(char::from(byte))),
                    b'b' => return Ok(Char('\u{8}')),
                    b'f' => return Ok(Char('\u{c}')),
                    b'n' => return Ok(Char('\n')),
                    b'r' => return Ok(Char('\r')),
                    b't' => return Ok(Char('\t')),
                    b'u' => {
                        *self = Self::Hex {
                            value: 0,
                            digits: 0,
                            high: None,
                        }
                    }
                    _ => return Err(()),
                }
            }
            Self::Hex {
                value,
                digits,
                high,
            } => {
                let hex = char::from(byte).to_digit(16).ok_or(())? as u16;
                let value = (value << 4) | hex;
                if digits < 3 {
                    *self = Self::Hex {
                        value,
                        digits: digits + 1,
                        high,
                    };
                } else if let Some(high) = high {
                    if !(0xdc00..=0xdfff).contains(&value) {
                        return Err(());
                    }
                    let scalar =
                        0x10000 + (u32::from(high - 0xd800) << 10) + u32::from(value - 0xdc00);
                    *self = Self::Plain;
                    return Ok(Char(char::from_u32(scalar).ok_or(())?));
                } else if (0xd800..=0xdbff).contains(&value) {
                    *self = Self::LowSlash(value);
                } else {
                    *self = Self::Plain;
                    return Ok(Char(char::from_u32(u32::from(value)).ok_or(())?));
                }
            }
            Self::LowSlash(high) if byte == b'\\' => *self = Self::LowU(high),
            Self::LowU(high) if byte == b'u' => {
                *self = Self::Hex {
                    value: 0,
                    digits: 0,
                    high: Some(high),
                }
            }
            Self::LowSlash(_) | Self::LowU(_) => return Err(()),
            Self::Utf8 { mut bytes, len } => {
                bytes[len] = byte;
                match std::str::from_utf8(&bytes[..=len]) {
                    Ok(s) => {
                        *self = Self::Plain;
                        return Ok(Char(s.chars().next().ok_or(())?));
                    }
                    Err(error) if error.error_len().is_none() && len < 3 => {
                        *self = Self::Utf8 {
                            bytes,
                            len: len + 1,
                        };
                    }
                    Err(_) => return Err(()),
                }
            }
        }
        Ok(More)
    }
}

const LIVE_PREVIEW_MAX_CHARS: usize = 480;
const LIVE_DETAIL_MAX_CHARS: usize = 2400;
const LIVE_PEER_DECODE_TAIL_BYTES: usize = 9600; // >= 2400 multi-byte UTF-8 chars
const LIVE_PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(120);
const LIVE_PREVIEW_MIN_NEW_BYTES: usize = 64;

/// Locate an in-progress (unclosed) inline `<think>` block tail — including
/// chat-template-prefilled reasoning emitted before `</think>` — so models that
/// stream thinking tokens inside `delta.content` still provide live previews.
pub(super) fn streaming_inline_think_tail(raw: &str) -> Option<&str> {
    let s = raw.trim_start();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("<think>") {
        let last_open = s.rfind("<think>")?;
        let tail = &s[last_open + "<think>".len()..];
        return (!tail.contains("</think>")).then_some(tail);
    }
    if "<think>".starts_with(s) {
        return None;
    }
    if !s.starts_with('{') && !s.starts_with('`') && !s.contains("</think>") {
        return Some(s);
    }
    None
}

/// Locate the last completed `<think>...</think>` block inside a pre-JSON prefix
/// so reasoning that finishes in the same chunk as `{` is still captured.
pub(super) fn closed_inline_think_tail(pre_json: &str) -> Option<&str> {
    let end = pre_json.rfind("</think>")?;
    let before = &pre_json[..end];
    let body = match before.rfind("<think>") {
        Some(open) => &before[open + "<think>".len()..],
        None => before,
    };
    let trimmed = body.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Throttled, sanitized live activity preview tracker for reasoning traces,
/// Phase-1 appraisals, causal pre-reply JSON tokens (`work`, `operations`,
/// `maintenance`, `next_model`, `note`), peer dialogue, and tool-only turns.
pub(super) struct LivePreviewTracker {
    last_published_at: Option<Instant>,
    last_source_bytes: usize,
    last_kind: u8,
    last_snippet: String,
    last_emitted_kind: Option<super::LivePreviewKind>,
    last_reasoning_bytes: usize,
    inline_think_flushed_prefix_len: Option<usize>,
    reasoning_tail: Option<String>,
    last_peer_target: Option<String>,
    last_peer_text: Option<String>,
    reply_cleared: bool,
    json_state: JsonPreviewState,
}

impl LivePreviewTracker {
    pub(super) fn new() -> Self {
        Self {
            last_published_at: None,
            last_source_bytes: 0,
            last_kind: 0,
            last_snippet: String::new(),
            last_emitted_kind: None,
            last_reasoning_bytes: 0,
            inline_think_flushed_prefix_len: None,
            reasoning_tail: None,
            last_peer_target: None,
            last_peer_text: None,
            reply_cleared: false,
            json_state: JsonPreviewState::new(),
        }
    }

    fn should_emit(&self, kind: u8, source_bytes: usize) -> bool {
        let Some(last_at) = self.last_published_at else {
            return true;
        };
        if kind != self.last_kind {
            return true;
        }
        source_bytes.abs_diff(self.last_source_bytes) >= LIVE_PREVIEW_MIN_NEW_BYTES
            || last_at.elapsed() >= LIVE_PREVIEW_MIN_INTERVAL
    }

    pub(super) fn note_reply_streaming(&mut self, cancellation: &super::Cancellation) {
        if !self.reply_cleared {
            self.reply_cleared = true;
            if !self.last_snippet.is_empty() || self.last_emitted_kind.is_some() {
                self.last_snippet.clear();
                self.last_emitted_kind = None;
                // Preserves `reasoning`, `peer_target`, and `peer_text` in Cancellation.
                cancellation.withdraw_live_preview_for_reply();
            }
        }
    }

    /// O(1) when unchanged; captures trailing reasoning tokens right as JSON/reply begins.
    pub(super) fn capture_reasoning_tail(
        &mut self,
        cancellation: &super::Cancellation,
        raw_reasoning: &str,
    ) {
        let len = raw_reasoning.len();
        if len == 0 || len == self.last_reasoning_bytes {
            return;
        }
        self.last_reasoning_bytes = len;
        if let Some(tail) = format_multiline_tail(raw_reasoning, LIVE_DETAIL_MAX_CHARS) {
            if self.reasoning_tail.as_deref() != Some(tail.as_str()) {
                cancellation.update_live_reasoning_only(&tail);
                self.reasoning_tail = Some(tail);
            }
        }
    }

    /// O(1) after the first check for a fixed pre-JSON prefix; captures completed
    /// `<think>...</think>` blocks (including trailing tokens closing in the same chunk as `{`).
    pub(super) fn capture_closed_inline_think(
        &mut self,
        cancellation: &super::Cancellation,
        pre_json: &str,
    ) {
        let pre_len = pre_json.len();
        if pre_len == 0 || self.inline_think_flushed_prefix_len == Some(pre_len) {
            return;
        }
        self.inline_think_flushed_prefix_len = Some(pre_len);
        if let Some(think) = closed_inline_think_tail(pre_json) {
            self.capture_reasoning_tail(cancellation, think);
        }
    }

    pub(super) fn observe_reasoning(
        &mut self,
        cancellation: &super::Cancellation,
        raw_reasoning: &str,
    ) {
        let source_bytes = raw_reasoning.len();
        if source_bytes == 0 || !self.should_emit(1, source_bytes) {
            return;
        }
        let snippet = format_tail_preview("Thinking: ", raw_reasoning, LIVE_PREVIEW_MAX_CHARS);
        let tail = format_multiline_tail(raw_reasoning, LIVE_DETAIL_MAX_CHARS);
        let (Some(snippet), Some(tail)) = (snippet, tail) else {
            return;
        };
        if snippet != self.last_snippet
            || self.reasoning_tail.as_deref() != Some(tail.as_str())
            || self.last_emitted_kind != Some(super::LivePreviewKind::Thinking)
        {
            cancellation.record_live_reasoning(&snippet, &tail);
            self.last_snippet = snippet;
            self.reasoning_tail = Some(tail);
            self.last_emitted_kind = Some(super::LivePreviewKind::Thinking);
        }
        self.reply_cleared = false;
        self.last_published_at = Some(Instant::now());
        self.last_source_bytes = source_bytes;
        self.last_reasoning_bytes = source_bytes;
        self.last_kind = 1;
    }

    pub(super) fn observe_json(&mut self, cancellation: &super::Cancellation, json_buf: &str) {
        let source_bytes = json_buf.len();
        if source_bytes == 0 || !self.should_emit(2, source_bytes) {
            return;
        }
        let force_format = self.last_kind != 2 || self.last_snippet.is_empty();
        let Some(snippet) =
            self.json_state
                .advance_and_preview(json_buf, LIVE_PREVIEW_MAX_CHARS, force_format)
        else {
            if self.last_kind == 2 {
                self.last_published_at = Some(Instant::now());
                self.last_source_bytes = source_bytes;
            }
            return;
        };
        let kind = self.json_state.preview_kind();
        let peer_target = self.json_state.peer_target();
        let peer_text = self.json_state.peer_text();
        let changed = snippet != self.last_snippet
            || self.last_emitted_kind != Some(kind)
            || self.last_peer_target.as_deref() != peer_target
            || self.last_peer_text.as_deref() != peer_text;
        if changed {
            cancellation.record_live_json(Some(snippet.as_str()), kind, peer_target, peer_text);
            self.last_snippet = snippet;
            self.last_emitted_kind = Some(kind);
            if self.last_peer_target.as_deref() != peer_target {
                self.last_peer_target = peer_target.map(str::to_owned);
            }
            if self.last_peer_text.as_deref() != peer_text {
                self.last_peer_text = peer_text.map(str::to_owned);
            }
        }
        self.reply_cleared = false;
        self.last_published_at = Some(Instant::now());
        self.last_source_bytes = source_bytes;
        self.last_kind = 2;
    }
}

fn utf8_tail_slice(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn collapse_sanitized(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(512));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn format_tail_preview(prefix: &str, raw: &str, max_chars: usize) -> Option<String> {
    let window = utf8_tail_slice(raw, max_chars * 8);
    let cleaned = collapse_sanitized(window);
    if cleaned.is_empty() {
        return None;
    }
    let prefix_chars = prefix.chars().count();
    let budget = max_chars.saturating_sub(prefix_chars);
    if budget == 0 {
        return None;
    }
    let total_chars = cleaned.chars().count();
    let truncated_front = window.len() < raw.len() || total_chars > budget;
    let mut out = String::with_capacity(prefix.len() + cleaned.len().min(max_chars * 4) + 4);
    out.push_str(prefix);
    if !truncated_front {
        out.push_str(&cleaned);
        return Some(out);
    }
    let tail_budget = budget.saturating_sub(1);
    if tail_budget == 0 {
        return None;
    }
    let skip = total_chars.saturating_sub(tail_budget);
    let mut byte_idx = cleaned
        .char_indices()
        .nth(skip)
        .map_or(cleaned.len(), |(i, _)| i);
    if tail_budget > 32 {
        let remaining_bytes = &cleaned.as_bytes()[byte_idx..];
        let lookahead = remaining_bytes.len().min(20);
        if let Some(ws) = remaining_bytes[..lookahead]
            .iter()
            .position(|&b| b == b' ')
        {
            let next = byte_idx + ws + 1;
            if next < cleaned.len() && cleaned.is_char_boundary(next) {
                byte_idx = next;
            }
        }
    }
    out.push('…');
    out.push_str(&cleaned[byte_idx..]);
    Some(out)
}

fn collapse_sanitized_multiline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(4096));
    let mut prev_space = true;
    let mut newline_run: u8 = 0;
    let mut prev_cr = false;
    for ch in raw.chars() {
        if ch == '\r' {
            if !out.is_empty() && newline_run < 2 {
                if out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                newline_run += 1;
            }
            prev_space = true;
            prev_cr = true;
            continue;
        }
        if ch == '\n' {
            if prev_cr {
                prev_cr = false;
                continue;
            }
            if !out.is_empty() && newline_run < 2 {
                if out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                newline_run += 1;
            }
            prev_space = true;
            continue;
        }
        prev_cr = false;
        if ch.is_whitespace() {
            if !prev_space && newline_run == 0 {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
            newline_run = 0;
        }
    }
    while out.ends_with(' ') || out.ends_with('\n') {
        out.pop();
    }
    out
}

fn format_multiline_tail(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let window = utf8_tail_slice(raw, max_chars.saturating_mul(8));
    let cleaned = collapse_sanitized_multiline(window);
    if cleaned.is_empty() {
        return None;
    }
    let total_chars = cleaned.chars().count();
    let truncated_front = window.len() < raw.len() || total_chars > max_chars;
    if !truncated_front {
        return Some(cleaned);
    }
    let tail_budget = max_chars.saturating_sub(1);
    if tail_budget == 0 {
        return None;
    }
    let skip = total_chars.saturating_sub(tail_budget);
    let mut byte_idx = cleaned
        .char_indices()
        .nth(skip)
        .map_or(cleaned.len(), |(i, _)| i);
    if tail_budget > 32 {
        let rem = &cleaned.as_bytes()[byte_idx..];
        let lookahead = rem.len().min(24);
        if let Some(ws) = rem[..lookahead].iter().position(|&b| b == b' ' || b == b'\n') {
            let mut next = byte_idx + ws + 1;
            while next < cleaned.len() && matches!(cleaned.as_bytes()[next], b' ' | b'\n') {
                next += 1;
            }
            if next < cleaned.len() && cleaned.is_char_boundary(next) {
                byte_idx = next;
            }
        }
    }
    let mut out = String::with_capacity(cleaned.len().saturating_sub(byte_idx) + 4);
    out.push('…');
    out.push_str(&cleaned[byte_idx..]);
    Some(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopSection {
    None,
    Work,
    Operations,
    Maintenance,
    NextModel,
    NextContext,
    Continuation,
    Note,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CurrentOpTool {
    None,
    PeerMessage,
    PeerRespond,
    PeerInvite,
    WorkCommitment,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchedJsonKey {
    Tool,
    Kind,
    Status,
    Note,
    Reply,
    Summary,
    Reason,
    WorkingNote,
    Purpose,
    Interpretation,
    Condition,
    Plan,
    Approach,
    Intent,
    OpenResult,
    Basis,
    PeerTo,
    PeerText,
    PeerPersona,
    PeerContribution,
    Commitment,
}

impl WatchedJsonKey {
    const fn preserve_newlines(self) -> bool {
        matches!(
            self,
            Self::PeerText | Self::PeerContribution | Self::Commitment | Self::Reason
        )
    }

    const fn max_tail_bytes(self) -> usize {
        match self {
            Self::PeerText | Self::PeerContribution | Self::Commitment | Self::Reason => {
                LIVE_PEER_DECODE_TAIL_BYTES
            }
            _ => 1024,
        }
    }
}

fn skip_json_string_state(
    bytes: &[u8],
    mut p: usize,
    mut in_escape: bool,
) -> (usize, bool, bool) {
    while p < bytes.len() {
        if in_escape {
            in_escape = false;
            p += 1;
        } else {
            match bytes[p] {
                b'\\' => {
                    in_escape = true;
                    p += 1;
                }
                b'"' => return (p + 1, true, false),
                _ => p += 1,
            }
        }
    }
    (bytes.len(), false, in_escape)
}

fn decode_json_string_incremental(
    json: &str,
    cursor: &mut usize,
    out: &mut String,
    max_tail_bytes: usize,
    preserve_newlines: bool,
) -> bool {
    let bytes = json.as_bytes();
    let mut p = *cursor;
    let mut closed = false;
    while p < bytes.len() {
        let b = bytes[p];
        if b == b'"' {
            closed = true;
            p += 1;
            break;
        }
        if b == b'\\' {
            if p + 1 >= bytes.len() {
                break;
            }
            match bytes[p + 1] {
                b'"' => {
                    out.push('"');
                    p += 2;
                }
                b'\\' => {
                    out.push('\\');
                    p += 2;
                }
                b'/' => {
                    out.push('/');
                    p += 2;
                }
                b'n' => {
                    out.push(if preserve_newlines { '\n' } else { ' ' });
                    p += 2;
                }
                b'r' => {
                    if !preserve_newlines {
                        out.push(' ');
                    }
                    p += 2;
                }
                b't' => {
                    out.push(' ');
                    p += 2;
                }
                b'b' | b'f' => {
                    p += 2;
                }
                b'u' => {
                    if p + 6 > bytes.len() {
                        break;
                    }
                    if let Ok(hex_str) = std::str::from_utf8(&bytes[p + 2..p + 6]) {
                        if let Ok(code) = u16::from_str_radix(hex_str, 16) {
                            if (0xd800..=0xdbff).contains(&code) {
                                let rem = &bytes[p + 6..];
                                if rem.is_empty()
                                    || (rem.len() < 6
                                        && (rem == b"\\" || rem.starts_with(b"\\u")))
                                {
                                    break;
                                }
                                p += 6;
                                if p + 6 <= bytes.len()
                                    && bytes[p] == b'\\'
                                    && bytes[p + 1] == b'u'
                                {
                                    if let Ok(low_hex) = std::str::from_utf8(&bytes[p + 2..p + 6]) {
                                        if let Ok(low) = u16::from_str_radix(low_hex, 16) {
                                            if (0xdc00..=0xdfff).contains(&low) {
                                                let scalar = 0x10000
                                                    + (u32::from(code - 0xd800) << 10)
                                                    + u32::from(low - 0xdc00);
                                                if let Some(ch) = char::from_u32(scalar) {
                                                    out.push(ch);
                                                }
                                                p += 6;
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            p += 6;
                            if let Some(ch) = char::from_u32(u32::from(code)) {
                                out.push(ch);
                            }
                            continue;
                        }
                    }
                    p += 2;
                }
                _ => {
                    p += 1;
                    if let Some(ch) = json[p..].chars().next() {
                        p += ch.len_utf8();
                    }
                }
            }
        } else if b < 0x80 {
            if b >= 0x20 {
                out.push(b as char);
            }
            p += 1;
        } else if let Some(ch) = json[p..].chars().next() {
            out.push(ch);
            p += ch.len_utf8();
        } else {
            break;
        }
        if out.len() > max_tail_bytes * 2 {
            let mut cut = out.len() - max_tail_bytes;
            while cut < out.len() && !out.is_char_boundary(cut) {
                cut += 1;
            }
            out.drain(..cut);
        }
    }
    *cursor = p;
    closed
}

fn is_safe_tool_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':'))
}

fn is_safe_peer_id(s: &str) -> bool {
    !s.is_empty()
        && s != "*"
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':'))
}

fn format_peer_display_name(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    let mut capitalize = true;
    for ch in id.chars() {
        if matches!(ch, '_' | '-') {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            capitalize = true;
        } else if capitalize {
            for up in ch.to_uppercase() {
                out.push(up);
            }
            capitalize = false;
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        id.to_owned()
    } else {
        out
    }
}

enum ActiveJsonString {
    Skip {
        in_escape: bool,
        reset_top_section_at_depth1: bool,
    },
    Watched {
        key: WatchedJsonKey,
        depth: usize,
        section: TopSection,
        buf: String,
    },
}

/// Incremental O(N) JSON live-preview scanner that resumes from its last byte
/// cursor across streaming chunks so large unwatched payloads (e.g. `asset.save`
/// or `workspace.write` file contents) are scanned strictly once.
struct JsonPreviewState {
    cursor: usize,
    depth: usize,
    top_section: TopSection,
    tools: Vec<String>,
    work_status: Option<String>,
    maintenance_kind: Option<String>,
    next_model_kind: Option<String>,
    note_text: Option<String>,
    reply_text: Option<String>,
    latest_text: Option<String>,
    latest_section: TopSection,
    current_op_tool: CurrentOpTool,
    op_has_path: bool,
    op_to: Option<String>,
    op_persona: Option<String>,
    op_text: Option<String>,
    op_contribution: Option<String>,
    op_commitment: Option<String>,
    op_reason: Option<String>,
    op_accept: Option<bool>,
    last_op_was_peer: bool,
    peer_op_kind: Option<CurrentOpTool>,
    peer_target: Option<String>,
    peer_text: Option<String>,
    peer_accept: Option<bool>,
    scratch_val: String,
    active_string: Option<ActiveJsonString>,
    prefix_tag: [u8; 32],
    prefix_tag_len: usize,
    tail_tag: [u8; 16],
    tail_tag_len: usize,
    dirty: bool,
}

impl JsonPreviewState {
    fn new() -> Self {
        Self {
            cursor: 0,
            depth: 0,
            top_section: TopSection::None,
            tools: Vec::new(),
            work_status: None,
            maintenance_kind: None,
            next_model_kind: None,
            note_text: None,
            reply_text: None,
            latest_text: None,
            latest_section: TopSection::None,
            current_op_tool: CurrentOpTool::None,
            op_has_path: false,
            op_to: None,
            op_persona: None,
            op_text: None,
            op_contribution: None,
            op_commitment: None,
            op_reason: None,
            op_accept: None,
            last_op_was_peer: false,
            peer_op_kind: None,
            peer_target: None,
            peer_text: None,
            peer_accept: None,
            scratch_val: String::new(),
            active_string: None,
            prefix_tag: [0u8; 32],
            prefix_tag_len: 0,
            tail_tag: [0u8; 16],
            tail_tag_len: 0,
            dirty: false,
        }
    }

    fn reset(&mut self) {
        self.cursor = 0;
        self.depth = 0;
        self.top_section = TopSection::None;
        self.tools.clear();
        self.work_status = None;
        self.maintenance_kind = None;
        self.next_model_kind = None;
        self.note_text = None;
        self.reply_text = None;
        self.latest_text = None;
        self.latest_section = TopSection::None;
        self.clear_current_op();
        self.last_op_was_peer = false;
        self.peer_op_kind = None;
        self.peer_target = None;
        self.peer_text = None;
        self.peer_accept = None;
        self.scratch_val.clear();
        self.active_string = None;
        self.prefix_tag_len = 0;
        self.tail_tag_len = 0;
        self.dirty = false;
    }

    fn clear_current_op(&mut self) {
        self.current_op_tool = CurrentOpTool::None;
        self.op_has_path = false;
        self.op_to = None;
        self.op_persona = None;
        self.op_text = None;
        self.op_contribution = None;
        self.op_commitment = None;
        self.op_reason = None;
        self.op_accept = None;
    }

    fn refresh_peer_respond_text(&mut self) {
        let prefix = match self.peer_accept {
            Some(true) => "Accepting — ",
            Some(false) => "Declining — ",
            None => "",
        };
        let body = self
            .op_commitment
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.op_reason.as_deref().filter(|s| !s.is_empty()));
        self.peer_text = match body {
            Some(text) => Some(if prefix.is_empty() {
                text.to_owned()
            } else {
                format!("{prefix}{text}")
            }),
            None => match self.peer_accept {
                Some(true) => Some("Accepting invitation".to_owned()),
                Some(false) => Some("Declining invitation".to_owned()),
                None => None,
            },
        };
    }

    fn set_current_op_tool(&mut self, op_tool: CurrentOpTool) {
        self.current_op_tool = op_tool;
        match op_tool {
            CurrentOpTool::PeerMessage => {
                self.last_op_was_peer = true;
                self.peer_op_kind = Some(CurrentOpTool::PeerMessage);
                self.peer_accept = None;
                self.peer_target = self.op_to.clone();
                self.peer_text = self.op_text.clone();
                self.dirty = true;
            }
            CurrentOpTool::PeerInvite => {
                self.last_op_was_peer = true;
                self.peer_op_kind = Some(CurrentOpTool::PeerInvite);
                self.peer_accept = None;
                self.peer_target = self.op_persona.clone();
                self.peer_text = self.op_contribution.clone();
                self.dirty = true;
            }
            CurrentOpTool::PeerRespond => {
                self.last_op_was_peer = true;
                self.peer_op_kind = Some(CurrentOpTool::PeerRespond);
                self.peer_target = None;
                self.peer_accept = self.op_accept;
                self.refresh_peer_respond_text();
                self.dirty = true;
            }
            CurrentOpTool::WorkCommitment | CurrentOpTool::Other => {
                self.last_op_was_peer = false;
                self.dirty = true;
            }
            CurrentOpTool::None => {}
        }
    }

    fn apply_peer_accept(&mut self, accept: bool) {
        self.op_accept = Some(accept);
        if matches!(
            self.current_op_tool,
            CurrentOpTool::PeerRespond | CurrentOpTool::None
        ) {
            self.last_op_was_peer = true;
            self.peer_op_kind = Some(CurrentOpTool::PeerRespond);
            self.peer_target = None;
            self.peer_accept = Some(accept);
            self.refresh_peer_respond_text();
            self.dirty = true;
        }
    }

    fn preview_kind(&self) -> super::LivePreviewKind {
        if matches!(
            self.current_op_tool,
            CurrentOpTool::PeerMessage | CurrentOpTool::PeerInvite | CurrentOpTool::PeerRespond
        ) {
            return super::LivePreviewKind::PeerMessage;
        }
        if matches!(
            self.current_op_tool,
            CurrentOpTool::Other | CurrentOpTool::WorkCommitment
        ) {
            return super::LivePreviewKind::ToolPlan;
        }
        if self.last_op_was_peer
            && (self.peer_target.is_some()
                || self.peer_text.is_some()
                || self.peer_accept.is_some()
                || self.peer_op_kind.is_some())
        {
            return super::LivePreviewKind::PeerMessage;
        }
        if !self.tools.is_empty() {
            return super::LivePreviewKind::ToolPlan;
        }
        super::LivePreviewKind::Decision
    }

    fn peer_target(&self) -> Option<&str> {
        self.peer_target.as_deref()
    }

    fn peer_text(&self) -> Option<&str> {
        self.peer_text.as_deref()
    }

    fn save_tags(&mut self, bytes: &[u8]) {
        let plen = bytes.len().min(self.prefix_tag.len());
        self.prefix_tag[..plen].copy_from_slice(&bytes[..plen]);
        self.prefix_tag_len = plen;
        let tlen = self.cursor.min(self.tail_tag.len());
        if tlen > 0 {
            self.tail_tag[..tlen].copy_from_slice(&bytes[self.cursor - tlen..self.cursor]);
        }
        self.tail_tag_len = tlen;
    }

    fn apply_watched_value(
        &mut self,
        key: WatchedJsonKey,
        depth: usize,
        section: TopSection,
        val_str: &str,
        val_closed: bool,
    ) {
        match key {
            WatchedJsonKey::Tool => {
                if (section == TopSection::Operations || depth <= 2)
                    && depth <= 3
                    && val_closed
                    && is_safe_tool_name(val_str)
                {
                    let is_peer_tool =
                        matches!(val_str, "peer.message" | "peer.respond" | "peer.invite");
                    if !is_peer_tool && !self.tools.iter().any(|t| t == val_str) {
                        if self.tools.len() >= 4 {
                            self.tools.remove(0);
                        }
                        self.tools.push(val_str.to_owned());
                        self.dirty = true;
                    }
                    if section == TopSection::Operations && depth == 3 {
                        let op_tool = match val_str {
                            "peer.message" => CurrentOpTool::PeerMessage,
                            "peer.respond" => CurrentOpTool::PeerRespond,
                            "peer.invite" => CurrentOpTool::PeerInvite,
                            "work.commitment" => CurrentOpTool::WorkCommitment,
                            _ => CurrentOpTool::Other,
                        };
                        self.set_current_op_tool(op_tool);
                    }
                }
            }
            WatchedJsonKey::Kind => {
                if val_closed {
                    if depth == 2
                        && section == TopSection::Maintenance
                        && !val_str.is_empty()
                        && !matches!(val_str, "no_change" | "none" | "detailed")
                    {
                        self.maintenance_kind = Some(val_str.to_owned());
                        self.dirty = true;
                    } else if depth == 2
                        && section == TopSection::NextModel
                        && !val_str.is_empty()
                        && val_str != "preserve"
                    {
                        self.next_model_kind = Some(val_str.to_owned());
                        self.dirty = true;
                    }
                }
            }
            WatchedJsonKey::Status => {
                if depth == 2
                    && val_closed
                    && section == TopSection::Work
                    && !val_str.is_empty()
                {
                    self.work_status = Some(val_str.to_owned());
                    self.dirty = true;
                }
            }
            WatchedJsonKey::Note => {
                let cleaned = collapse_sanitized(val_str);
                if !cleaned.is_empty() {
                    if depth == 1 {
                        self.note_text = Some(cleaned.clone());
                    }
                    self.latest_text = Some(cleaned);
                    self.latest_section = if depth == 1 {
                        TopSection::Note
                    } else {
                        section
                    };
                    self.dirty = true;
                }
            }
            WatchedJsonKey::Reply => {
                if depth == 1 {
                    let cleaned = collapse_sanitized(val_str);
                    if !cleaned.is_empty() {
                        self.reply_text = Some(cleaned);
                        self.dirty = true;
                    }
                }
            }
            WatchedJsonKey::PeerTo => {
                if depth == 4
                    && section == TopSection::Operations
                    && val_closed
                    && is_safe_peer_id(val_str)
                    && matches!(
                        self.current_op_tool,
                        CurrentOpTool::PeerMessage | CurrentOpTool::None
                    )
                {
                    let target = val_str.to_owned();
                    self.op_to = Some(target.clone());
                    self.last_op_was_peer = true;
                    self.peer_op_kind = Some(CurrentOpTool::PeerMessage);
                    self.peer_accept = None;
                    self.peer_target = Some(target);
                    self.peer_text = self.op_text.clone();
                    self.dirty = true;
                }
            }
            WatchedJsonKey::PeerText => {
                if depth == 4 && section == TopSection::Operations {
                    if self.current_op_tool == CurrentOpTool::PeerMessage
                        || (self.current_op_tool == CurrentOpTool::None
                            && self.op_to.is_some())
                    {
                        if let Some(tail) = format_multiline_tail(val_str, LIVE_DETAIL_MAX_CHARS) {
                            self.op_text = Some(tail.clone());
                            self.last_op_was_peer = true;
                            self.peer_op_kind = Some(CurrentOpTool::PeerMessage);
                            self.peer_accept = None;
                            if self.peer_target.is_none() {
                                self.peer_target = self.op_to.clone();
                            }
                            self.peer_text = Some(tail);
                            self.dirty = true;
                        }
                    } else if self.current_op_tool == CurrentOpTool::None
                        && !self.op_has_path
                        && val_closed
                    {
                        // Alphabetical key order (`input.text` before `input.to` and `tool`):
                        // capture bounded tail tentatively without emitting until confirmed.
                        if let Some(tail) = format_multiline_tail(val_str, LIVE_DETAIL_MAX_CHARS) {
                            self.op_text = Some(tail);
                        }
                    }
                }
            }
            WatchedJsonKey::PeerPersona => {
                if depth == 4
                    && section == TopSection::Operations
                    && val_closed
                    && is_safe_peer_id(val_str)
                    && matches!(
                        self.current_op_tool,
                        CurrentOpTool::PeerInvite | CurrentOpTool::None
                    )
                {
                    let target = val_str.to_owned();
                    self.op_persona = Some(target.clone());
                    self.last_op_was_peer = true;
                    self.peer_op_kind = Some(CurrentOpTool::PeerInvite);
                    self.peer_accept = None;
                    self.peer_target = Some(target);
                    self.peer_text = self.op_contribution.clone();
                    self.dirty = true;
                }
            }
            WatchedJsonKey::PeerContribution => {
                if depth == 4
                    && section == TopSection::Operations
                    && matches!(
                        self.current_op_tool,
                        CurrentOpTool::PeerInvite | CurrentOpTool::None
                    )
                {
                    if let Some(tail) = format_multiline_tail(val_str, LIVE_DETAIL_MAX_CHARS) {
                        self.op_contribution = Some(tail.clone());
                        self.last_op_was_peer = true;
                        self.peer_op_kind = Some(CurrentOpTool::PeerInvite);
                        self.peer_accept = None;
                        if self.peer_target.is_none() {
                            self.peer_target = self.op_persona.clone();
                        }
                        self.peer_text = Some(tail);
                        self.dirty = true;
                    }
                }
            }
            WatchedJsonKey::Commitment => {
                if depth == 4 && section == TopSection::Operations {
                    if let Some(tail) = format_multiline_tail(val_str, LIVE_DETAIL_MAX_CHARS) {
                        self.op_commitment = Some(tail);
                        if self.current_op_tool == CurrentOpTool::PeerRespond
                            || (self.current_op_tool == CurrentOpTool::None
                                && self.op_accept.is_some())
                        {
                            self.last_op_was_peer = true;
                            self.peer_op_kind = Some(CurrentOpTool::PeerRespond);
                            self.peer_target = None;
                            self.refresh_peer_respond_text();
                            self.dirty = true;
                        } else {
                            let cleaned = collapse_sanitized(val_str);
                            if !cleaned.is_empty() {
                                self.latest_text = Some(cleaned);
                                self.latest_section = section;
                                self.dirty = true;
                            }
                        }
                    }
                }
            }
            WatchedJsonKey::Reason => {
                if depth == 4
                    && section == TopSection::Operations
                    && (self.current_op_tool == CurrentOpTool::PeerRespond
                        || (self.current_op_tool == CurrentOpTool::None
                            && self.op_accept.is_some()))
                {
                    if let Some(tail) = format_multiline_tail(val_str, LIVE_DETAIL_MAX_CHARS) {
                        self.op_reason = Some(tail);
                        self.last_op_was_peer = true;
                        self.peer_op_kind = Some(CurrentOpTool::PeerRespond);
                        self.peer_target = None;
                        self.refresh_peer_respond_text();
                        self.dirty = true;
                    }
                }
                let cleaned = collapse_sanitized(val_str);
                if !cleaned.is_empty() {
                    self.latest_text = Some(cleaned);
                    self.latest_section = section;
                    self.dirty = true;
                }
            }
            WatchedJsonKey::Summary
            | WatchedJsonKey::WorkingNote
            | WatchedJsonKey::Purpose
            | WatchedJsonKey::Interpretation
            | WatchedJsonKey::Condition
            | WatchedJsonKey::Plan
            | WatchedJsonKey::Approach
            | WatchedJsonKey::Intent
            | WatchedJsonKey::OpenResult
            | WatchedJsonKey::Basis => {
                let cleaned = collapse_sanitized(val_str);
                if !cleaned.is_empty() {
                    self.latest_text = Some(cleaned);
                    self.latest_section = section;
                    self.dirty = true;
                }
            }
        }
    }

    fn advance(&mut self, json: &str) {
        const MAX_JSON_KEY_BYTES: usize = 128;
        let bytes = json.as_bytes();
        if bytes.len() < self.cursor
            || (self.prefix_tag_len > 0
                && !bytes.starts_with(&self.prefix_tag[..self.prefix_tag_len]))
            || (self.tail_tag_len > 0
                && bytes[self.cursor - self.tail_tag_len..self.cursor]
                    != self.tail_tag[..self.tail_tag_len])
        {
            self.reset();
        }

        if let Some(active) = self.active_string.take() {
            match active {
                ActiveJsonString::Skip {
                    in_escape,
                    reset_top_section_at_depth1,
                } => {
                    let (next_pos, closed, next_escape) =
                        skip_json_string_state(bytes, self.cursor, in_escape);
                    self.cursor = next_pos;
                    if closed {
                        if reset_top_section_at_depth1 && self.depth == 1 {
                            self.top_section = TopSection::None;
                        }
                    } else {
                        self.active_string = Some(ActiveJsonString::Skip {
                            in_escape: next_escape,
                            reset_top_section_at_depth1,
                        });
                        self.save_tags(bytes);
                        return;
                    }
                }
                ActiveJsonString::Watched {
                    key,
                    depth,
                    section,
                    mut buf,
                } => {
                    let prev_cursor = self.cursor;
                    let closed = decode_json_string_incremental(
                        json,
                        &mut self.cursor,
                        &mut buf,
                        key.max_tail_bytes(),
                        key.preserve_newlines(),
                    );
                    if self.cursor > prev_cursor || closed {
                        self.apply_watched_value(key, depth, section, &buf, closed);
                    }
                    if closed {
                        buf.clear();
                        if buf.capacity() > self.scratch_val.capacity() {
                            self.scratch_val = buf;
                        }
                        if depth == 1 {
                            self.top_section = TopSection::None;
                        }
                    } else {
                        self.active_string = Some(ActiveJsonString::Watched {
                            key,
                            depth,
                            section,
                            buf,
                        });
                        self.save_tags(bytes);
                        return;
                    }
                }
            }
        }

        let mut i = self.cursor;
        while i < bytes.len() {
            match bytes[i] {
                b'{' | b'[' => {
                    self.depth = self.depth.saturating_add(1);
                    i += 1;
                    continue;
                }
                b'}' | b']' => {
                    let prev_depth = self.depth;
                    self.depth = self.depth.saturating_sub(1);
                    if bytes[i] == b'}'
                        && self.top_section == TopSection::Operations
                        && prev_depth == 3
                        && self.depth == 2
                    {
                        self.clear_current_op();
                    }
                    if self.depth <= 1 {
                        self.top_section = TopSection::None;
                        self.clear_current_op();
                    }
                    i += 1;
                    continue;
                }
                b'"' => {}
                _ => {
                    i += 1;
                    continue;
                }
            }
            let (after_str, closed, in_escape) = skip_json_string_state(bytes, i + 1, false);
            if !closed {
                if bytes.len().saturating_sub(i) > MAX_JSON_KEY_BYTES {
                    // Too long to be a JSON key (e.g. a large string inside an array);
                    // track incremental skip state so future chunks never re-scan it.
                    self.cursor = after_str;
                    self.active_string = Some(ActiveJsonString::Skip {
                        in_escape,
                        reset_top_section_at_depth1: false,
                    });
                    self.save_tags(bytes);
                    return;
                }
                self.cursor = i;
                self.save_tags(bytes);
                return;
            }
            let raw_inner = &bytes[i + 1..after_str - 1];
            let mut j = after_str;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            if j >= bytes.len() {
                if after_str - i <= MAX_JSON_KEY_BYTES {
                    self.cursor = i;
                    self.save_tags(bytes);
                    return;
                }
                i = after_str;
                continue;
            }
            if bytes[j] == b':' {
                let mut v = j + 1;
                while v < bytes.len() && matches!(bytes[v], b' ' | b'\t' | b'\r' | b'\n') {
                    v += 1;
                }
                if v >= bytes.len() {
                    self.cursor = i;
                    self.save_tags(bytes);
                    return;
                }
                if self.depth == 1 {
                    self.top_section = match raw_inner {
                        b"work" => TopSection::Work,
                        b"operations" => TopSection::Operations,
                        b"maintenance" => TopSection::Maintenance,
                        b"next_model" => TopSection::NextModel,
                        b"next_context" => TopSection::NextContext,
                        b"continuation" => TopSection::Continuation,
                        b"note" => TopSection::Note,
                        _ => TopSection::None,
                    };
                }
                let in_op_input = self.depth == 4 && self.top_section == TopSection::Operations;
                if in_op_input
                    && raw_inner == b"path"
                    && self.current_op_tool == CurrentOpTool::None
                {
                    self.op_has_path = true;
                }
                if in_op_input
                    && raw_inner == b"accept"
                    && matches!(
                        self.current_op_tool,
                        CurrentOpTool::PeerRespond | CurrentOpTool::None
                    )
                    && bytes[v] != b'"'
                {
                    let rem = &bytes[v..];
                    if (rem.len() < 4 && b"true".starts_with(rem))
                        || (rem.len() < 5 && b"false".starts_with(rem))
                    {
                        self.cursor = i;
                        self.save_tags(bytes);
                        return;
                    }
                    if rem.starts_with(b"true") {
                        self.apply_peer_accept(true);
                        i = v + 4;
                        continue;
                    }
                    if rem.starts_with(b"false") {
                        self.apply_peer_accept(false);
                        i = v + 5;
                        continue;
                    }
                }
                if bytes[v] == b'"' {
                    let watched = match raw_inner {
                        b"tool" => Some(WatchedJsonKey::Tool),
                        b"kind" => Some(WatchedJsonKey::Kind),
                        b"status" => Some(WatchedJsonKey::Status),
                        b"note" => Some(WatchedJsonKey::Note),
                        b"reply" => Some(WatchedJsonKey::Reply),
                        b"summary" => Some(WatchedJsonKey::Summary),
                        b"reason" => Some(WatchedJsonKey::Reason),
                        b"working_note" => Some(WatchedJsonKey::WorkingNote),
                        b"purpose" => Some(WatchedJsonKey::Purpose),
                        b"interpretation" => Some(WatchedJsonKey::Interpretation),
                        b"condition" => Some(WatchedJsonKey::Condition),
                        b"plan" => Some(WatchedJsonKey::Plan),
                        b"approach" => Some(WatchedJsonKey::Approach),
                        b"intent" => Some(WatchedJsonKey::Intent),
                        b"open_result" => Some(WatchedJsonKey::OpenResult),
                        b"basis" => Some(WatchedJsonKey::Basis),
                        b"to"
                            if in_op_input
                                && matches!(
                                    self.current_op_tool,
                                    CurrentOpTool::PeerMessage | CurrentOpTool::None
                                ) =>
                        {
                            Some(WatchedJsonKey::PeerTo)
                        }
                        b"text"
                            if in_op_input
                                && (self.current_op_tool == CurrentOpTool::PeerMessage
                                    || (self.current_op_tool == CurrentOpTool::None
                                        && !self.op_has_path)) =>
                        {
                            Some(WatchedJsonKey::PeerText)
                        }
                        b"persona"
                            if in_op_input
                                && matches!(
                                    self.current_op_tool,
                                    CurrentOpTool::PeerInvite | CurrentOpTool::None
                                ) =>
                        {
                            Some(WatchedJsonKey::PeerPersona)
                        }
                        b"contribution"
                            if in_op_input
                                && matches!(
                                    self.current_op_tool,
                                    CurrentOpTool::PeerInvite | CurrentOpTool::None
                                ) =>
                        {
                            Some(WatchedJsonKey::PeerContribution)
                        }
                        b"commitment" if in_op_input => Some(WatchedJsonKey::Commitment),
                        _ => None,
                    };
                    if let Some(key) = watched {
                        let mut val_cursor = v + 1;
                        let mut val_buf = std::mem::take(&mut self.scratch_val);
                        val_buf.clear();
                        let val_closed = decode_json_string_incremental(
                            json,
                            &mut val_cursor,
                            &mut val_buf,
                            key.max_tail_bytes(),
                            key.preserve_newlines(),
                        );
                        self.apply_watched_value(
                            key,
                            self.depth,
                            self.top_section,
                            &val_buf,
                            val_closed,
                        );
                        if val_closed {
                            val_buf.clear();
                            if val_buf.capacity() > self.scratch_val.capacity() {
                                self.scratch_val = val_buf;
                            }
                            if self.depth == 1 {
                                self.top_section = TopSection::None;
                            }
                            i = val_cursor;
                            continue;
                        }
                        self.cursor = val_cursor;
                        self.active_string = Some(ActiveJsonString::Watched {
                            key,
                            depth: self.depth,
                            section: self.top_section,
                            buf: val_buf,
                        });
                        self.save_tags(bytes);
                        return;
                    }
                    let (after_val, val_closed, val_escape) =
                        skip_json_string_state(bytes, v + 1, false);
                    if val_closed {
                        if self.depth == 1 {
                            self.top_section = TopSection::None;
                        }
                        i = after_val;
                        continue;
                    }
                    self.cursor = after_val;
                    self.active_string = Some(ActiveJsonString::Skip {
                        in_escape: val_escape,
                        reset_top_section_at_depth1: self.depth == 1,
                    });
                    self.save_tags(bytes);
                    return;
                }
                i = v;
                continue;
            }
            i = after_str;
        }
        self.cursor = i;
        self.save_tags(bytes);
    }

    fn format_preview(&self, max_chars: usize) -> Option<String> {
        if let Some(text) = self.reply_text.as_deref() {
            return format_tail_preview("", text, max_chars);
        }
        if self.preview_kind() == super::LivePreviewKind::PeerMessage {
            match self.peer_op_kind {
                Some(CurrentOpTool::PeerMessage) => {
                    match (self.peer_target.as_deref(), self.peer_text.as_deref()) {
                        (Some(to), Some(text)) => {
                            let label = format_peer_display_name(to);
                            return format_tail_preview(&format!("To {label}: "), text, max_chars);
                        }
                        (Some(to), None) => {
                            let label = format_peer_display_name(to);
                            return format_tail_preview("To ", &label, max_chars);
                        }
                        (None, Some(text)) => {
                            return format_tail_preview("Message: ", text, max_chars);
                        }
                        (None, None) => {
                            return format_tail_preview("", "Writing to peer", max_chars);
                        }
                    }
                }
                Some(CurrentOpTool::PeerInvite) => {
                    match (self.peer_target.as_deref(), self.peer_text.as_deref()) {
                        (Some(p), Some(text)) => {
                            let label = format_peer_display_name(p);
                            return format_tail_preview(
                                &format!("Inviting {label}: "),
                                text,
                                max_chars,
                            );
                        }
                        (Some(p), None) => {
                            let label = format_peer_display_name(p);
                            return format_tail_preview("Inviting ", &label, max_chars);
                        }
                        (None, Some(text)) => {
                            return format_tail_preview("Inviting: ", text, max_chars);
                        }
                        (None, None) => {
                            return format_tail_preview("", "Inviting peer", max_chars);
                        }
                    }
                }
                Some(CurrentOpTool::PeerRespond) => {
                    if let Some(text) = self.peer_text.as_deref() {
                        return format_tail_preview("", text, max_chars);
                    }
                    return format_tail_preview("", "Responding to invitation", max_chars);
                }
                _ => {}
            }
        }
        if !self.tools.is_empty() {
            let tools_label = self.tools.join(", ");
            if let Some(text) = self.note_text.as_deref().or(self.latest_text.as_deref()) {
                let prefix = format!("Tools: {tools_label} · ");
                if prefix.chars().count() + 24 <= max_chars {
                    return format_tail_preview(&prefix, text, max_chars);
                }
            }
            return format_tail_preview("Tools: ", &tools_label, max_chars);
        }
        if let Some(text) = self.note_text.as_deref() {
            return format_tail_preview("Note: ", text, max_chars);
        }
        if let Some(text) = self.latest_text.as_deref() {
            let prefix = match self.latest_section {
                TopSection::Work => "Working: ",
                TopSection::Maintenance => "Maintenance: ",
                TopSection::NextModel => "Model: ",
                TopSection::NextContext => "Context: ",
                TopSection::Continuation => "Continuation: ",
                TopSection::Note => "Note: ",
                _ => "",
            };
            return format_tail_preview(prefix, text, max_chars);
        }
        if let Some(kind) = self.next_model_kind.as_deref() {
            return format_tail_preview("Model: ", kind, max_chars);
        }
        if let Some(kind) = self.maintenance_kind.as_deref() {
            return format_tail_preview("Maintenance: ", kind, max_chars);
        }
        if let Some(status) = self.work_status.as_deref() {
            return format_tail_preview("Working: ", status, max_chars);
        }
        None
    }

    fn advance_and_preview(
        &mut self,
        json: &str,
        max_chars: usize,
        force_format: bool,
    ) -> Option<String> {
        self.advance(json);
        if !self.dirty && !force_format {
            return None;
        }
        self.dirty = false;
        self.format_preview(max_chars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_v5_and_v4_live_public_reply_streaming_byte_by_byte() {
        for version in [4u8, 5u8] {
            let payload = format!(
                r#"{{"version":{version},"invocation":"inv-stream-1","reply":"Hello \uD83D\uDE80 世界!"}}"#
            );
            let mut parser = PublicReply::new("inv-stream-1");
            let mut saw_partial = false;
            for byte in payload.as_bytes() {
                parser.push([*byte]);
                if let Some((cur, truncated)) = parser.current() {
                    assert!(!truncated);
                    if cur == "Hello " {
                        saw_partial = true;
                    }
                }
            }
            assert!(saw_partial, "expected incremental preview for v{version}");
            assert_eq!(
                parser.current(),
                Some(("Hello 🚀 世界!", false)),
                "expected decoded UTF-8 + surrogate pair reply for v{version}"
            );
            // finish() validates cursor == Done, version_seen, invocation_seen.
            assert!(!parser.finish());
            assert_eq!(parser.current(), Some(("Hello 🚀 世界!", false)));
        }
    }

    #[test]
    fn decision_v5_streaming_rejects_invalid_versions_mismatched_invocation_and_duplicates() {
        for bad_version in ["3", "6", "45", "50", "\"5\"", "5.0"] {
            let payload = format!(
                r#"{{"version":{bad_version},"invocation":"inv-1","reply":"should withdraw"}}"#
            );
            let mut parser = PublicReply::new("inv-1");
            parser.push(payload.as_bytes());
            parser.finish();
            assert_eq!(
                parser.current(),
                None,
                "invalid version {bad_version} must withdraw preview"
            );
        }

        // Mismatched invocation withdraws an already-streamed reply.
        let mut mismatch = PublicReply::new("inv-expected");
        assert!(mismatch.push(br#"{"version":5,"reply":"partial""#));
        assert_eq!(mismatch.current(), Some(("partial", false)));
        assert!(mismatch.push(br#","invocation":"inv-other"}"#));
        assert_eq!(mismatch.current(), None);

        // Duplicate top-level key withdraws preview.
        let mut dup = PublicReply::new("inv-dup");
        dup.push(br#"{"version":5,"invocation":"inv-dup","reply":"ok","reply":"override"}"#);
        assert_eq!(dup.current(), None);

        // Trailing markdown closing fence after a complete DecisionV5 object retains preview.
        let mut fenced = PublicReply::new("inv-fence");
        fenced.push(br#"{"version":5,"invocation":"inv-fence","reply":"clean"}\n```"#);
        // Note: literal backslash-n outside string is invalid; real newline + ``` is valid:
        assert_eq!(fenced.current(), None);

        let mut fenced_ok = PublicReply::new("inv-fence");
        fenced_ok.push("{\"version\":5,\"invocation\":\"inv-fence\",\"reply\":\"clean\"}\n```");
        assert_eq!(fenced_ok.current(), Some(("clean", false)));
        fenced_ok.finish();
        assert_eq!(fenced_ok.current(), Some(("clean", false)));
    }
}
