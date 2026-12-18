//! Ephemeral projection of the requester-facing field of an ordinary decision.
//! The collector establishes the carrier. This parser streams `"reply"` live as
//! soon as it arrives while validating `version == 4`, `invocation == expected`,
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
                // A single '4' is not the integer 4 until a delimiter arrives.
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
            // top-level DecisionV4 JSON object so fenced streams retain their live preview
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
            (Field::Version, b'4') => Token::Version,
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

const LIVE_PREVIEW_MAX_CHARS: usize = 240;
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

/// Throttled, sanitized live activity preview tracker for reasoning traces,
/// Phase-1 appraisals, causal pre-reply JSON tokens (`work`, `operations`,
/// `maintenance`, `next_model`, `note`), and tool-only turns.
pub(super) struct LivePreviewTracker {
    last_published_at: Option<Instant>,
    last_source_bytes: usize,
    last_kind: u8,
    last_snippet: String,
    reply_cleared: bool,
}

impl LivePreviewTracker {
    pub(super) fn new() -> Self {
        Self {
            last_published_at: None,
            last_source_bytes: 0,
            last_kind: 0,
            last_snippet: String::new(),
            reply_cleared: false,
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

    fn emit(
        &mut self,
        cancellation: &super::Cancellation,
        kind: u8,
        source_bytes: usize,
        snippet: String,
    ) {
        if snippet.is_empty() {
            return;
        }
        if snippet != self.last_snippet {
            cancellation.record_live_preview(snippet.as_str());
            self.last_snippet = snippet;
        }
        self.reply_cleared = false;
        self.last_published_at = Some(Instant::now());
        self.last_source_bytes = source_bytes;
        self.last_kind = kind;
    }

    pub(super) fn note_reply_streaming(&mut self, cancellation: &super::Cancellation) {
        if !self.reply_cleared {
            self.reply_cleared = true;
            if !self.last_snippet.is_empty() {
                self.last_snippet.clear();
                cancellation.clear_live_preview();
            }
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
        if let Some(snippet) =
            format_tail_preview("Thinking: ", raw_reasoning, LIVE_PREVIEW_MAX_CHARS)
        {
            self.emit(cancellation, 1, source_bytes, snippet);
        }
    }

    pub(super) fn observe_json(&mut self, cancellation: &super::Cancellation, json_buf: &str) {
        let source_bytes = json_buf.len();
        if source_bytes == 0 || !self.should_emit(2, source_bytes) {
            return;
        }
        if let Some(snippet) = extract_json_live_preview(json_buf, LIVE_PREVIEW_MAX_CHARS) {
            self.emit(cancellation, 2, source_bytes, snippet);
        }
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

#[derive(Clone, Copy)]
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
}

fn skip_json_string(bytes: &[u8], start_quote: usize) -> (usize, bool) {
    let mut i = start_quote + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return (i + 1, true),
            _ => i += 1,
        }
    }
    (bytes.len(), false)
}

fn decode_json_string_bounded(
    json: &str,
    start_quote: usize,
    max_tail_bytes: usize,
) -> (String, bool, usize) {
    let bytes = json.as_bytes();
    let mut out = String::new();
    let mut p = start_quote + 1;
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
                p = bytes.len();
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
                b'n' | b'r' | b't' => {
                    out.push(' ');
                    p += 2;
                }
                b'b' | b'f' => {
                    p += 2;
                }
                b'u' => {
                    if p + 6 > bytes.len() {
                        p = bytes.len();
                        break;
                    }
                    if let Ok(hex_str) = std::str::from_utf8(&bytes[p + 2..p + 6]) {
                        if let Ok(code) = u16::from_str_radix(hex_str, 16) {
                            p += 6;
                            if (0xd800..=0xdbff).contains(&code) {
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
                            } else if let Some(ch) = char::from_u32(u32::from(code)) {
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
    (out, closed, p)
}

fn is_safe_tool_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':'))
}

fn extract_json_live_preview(json: &str, max_chars: usize) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0;
    let mut depth: usize = 0;
    let mut top_section = TopSection::None;
    let mut tools: Vec<String> = Vec::new();
    let mut work_status: Option<String> = None;
    let mut maintenance_kind: Option<String> = None;
    let mut next_model_kind: Option<String> = None;
    let mut note_text: Option<String> = None;
    let mut reply_text: Option<String> = None;
    let mut latest_text: Option<String> = None;
    let mut latest_section = TopSection::None;

    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                i += 1;
                continue;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth <= 1 {
                    top_section = TopSection::None;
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
        let (after_str, closed) = skip_json_string(bytes, i);
        if !closed {
            break;
        }
        let raw_inner = &bytes[i + 1..after_str - 1];
        let mut j = after_str;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b':' {
            if depth == 1 {
                top_section = match raw_inner {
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
            let mut v = j + 1;
            while v < bytes.len() && matches!(bytes[v], b' ' | b'\t' | b'\r' | b'\n') {
                v += 1;
            }
            if v < bytes.len() && bytes[v] == b'"' {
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
                    _ => None,
                };
                if let Some(key) = watched {
                    let (val_str, val_closed, after_val) = decode_json_string_bounded(json, v, 1024);
                    match key {
                        WatchedJsonKey::Tool => {
                            if (top_section == TopSection::Operations || depth <= 2)
                                && depth <= 3
                                && val_closed
                                && is_safe_tool_name(&val_str)
                                && !tools.iter().any(|t| t == &val_str)
                            {
                                if tools.len() >= 4 {
                                    tools.remove(0);
                                }
                                tools.push(val_str);
                            }
                        }
                        WatchedJsonKey::Kind => {
                            if val_closed {
                                if depth == 2
                                    && top_section == TopSection::Maintenance
                                    && !val_str.is_empty()
                                    && !matches!(
                                        val_str.as_str(),
                                        "no_change" | "none" | "detailed"
                                    )
                                {
                                    maintenance_kind = Some(val_str);
                                } else if depth == 2
                                    && top_section == TopSection::NextModel
                                    && !val_str.is_empty()
                                    && val_str != "preserve"
                                {
                                    next_model_kind = Some(val_str);
                                }
                            }
                        }
                        WatchedJsonKey::Status => {
                            if depth == 2
                                && val_closed
                                && top_section == TopSection::Work
                                && !val_str.is_empty()
                            {
                                work_status = Some(val_str);
                            }
                        }
                        WatchedJsonKey::Note => {
                            let cleaned = collapse_sanitized(&val_str);
                            if !cleaned.is_empty() {
                                if depth == 1 {
                                    note_text = Some(cleaned.clone());
                                }
                                latest_text = Some(cleaned);
                                latest_section = if depth == 1 {
                                    TopSection::Note
                                } else {
                                    top_section
                                };
                            }
                        }
                        WatchedJsonKey::Reply => {
                            if depth == 1 {
                                let cleaned = collapse_sanitized(&val_str);
                                if !cleaned.is_empty() {
                                    reply_text = Some(cleaned);
                                }
                            }
                        }
                        WatchedJsonKey::Summary
                        | WatchedJsonKey::Reason
                        | WatchedJsonKey::WorkingNote
                        | WatchedJsonKey::Purpose
                        | WatchedJsonKey::Interpretation
                        | WatchedJsonKey::Condition
                        | WatchedJsonKey::Plan
                        | WatchedJsonKey::Approach
                        | WatchedJsonKey::Intent
                        | WatchedJsonKey::OpenResult
                        | WatchedJsonKey::Basis => {
                            let cleaned = collapse_sanitized(&val_str);
                            if !cleaned.is_empty() {
                                latest_text = Some(cleaned);
                                latest_section = top_section;
                            }
                        }
                    }
                    if depth == 1 {
                        top_section = TopSection::None;
                    }
                    i = after_val;
                    continue;
                }
                let (after_val, _) = skip_json_string(bytes, v);
                if depth == 1 {
                    top_section = TopSection::None;
                }
                i = after_val;
                continue;
            }
            i = v;
            continue;
        }
        i = after_str;
    }

    if let Some(text) = reply_text {
        return format_tail_preview("", &text, max_chars);
    }
    if !tools.is_empty() {
        let tools_label = tools.join(", ");
        if let Some(text) = note_text.or(latest_text) {
            let prefix = format!("Tools: {tools_label} · ");
            if prefix.chars().count() + 24 <= max_chars {
                return format_tail_preview(&prefix, &text, max_chars);
            }
        }
        return format_tail_preview("Tools: ", &tools_label, max_chars);
    }
    if let Some(text) = note_text {
        return format_tail_preview("Note: ", &text, max_chars);
    }
    if let Some(text) = latest_text {
        let prefix = match latest_section {
            TopSection::Work => "Working: ",
            TopSection::Maintenance => "Maintenance: ",
            TopSection::NextModel => "Model: ",
            TopSection::NextContext => "Context: ",
            TopSection::Continuation => "Continuation: ",
            TopSection::Note => "Note: ",
            _ => "",
        };
        return format_tail_preview(prefix, &text, max_chars);
    }
    if let Some(kind) = next_model_kind {
        return format_tail_preview("Model: ", &kind, max_chars);
    }
    if let Some(kind) = maintenance_kind {
        return format_tail_preview("Maintenance: ", &kind, max_chars);
    }
    if let Some(status) = work_status {
        return format_tail_preview("Working: ", &status, max_chars);
    }
    None
}
