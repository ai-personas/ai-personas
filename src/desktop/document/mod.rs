//! Shared, selectable Markdown and source presentation for messages and files.
use super::theme;
use eframe::egui::{self, Ui};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) mod edition_links;
mod inline_media;
mod issued_text;
mod markdown;
mod syntax;
mod tables;

pub use super::renderers::SectionMarkerTone;
pub(super) use inline_media::{forget_local_images, forget_local_images_for};
pub(crate) use issued_text::Files;
pub(super) use markdown::issued_section;
pub(crate) use markdown::markdown_document;
pub use markdown::{markdown, markdown_at, message_edition, message_markdown};
pub use syntax::code;
pub(super) use syntax::{code_view, language_label};

const MAX_CACHED_MARKDOWN_BYTES: usize = 256 * 1024;
const MAX_LARGE_MARKDOWN_ENTRIES: usize = 1;
const MAX_LARGE_MARKDOWN_BYTES: usize = 8 * 1024 * 1024;
const MAX_EXCERPT_CACHE_ENTRIES: usize = 128;
const MAX_PARSED_MARKDOWN_ENTRIES: usize = 32;
const MAX_PARSED_MARKDOWN_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_FAST_PTR_ENTRIES: usize = 32;

type ParsedEvents = Arc<[(Event<'static>, std::ops::Range<usize>)]>;
type ContentKey128 = (u64, u64, usize);

struct ExcerptEntry {
    output: String,
    stamp: u64,
}

#[derive(Default)]
struct ExcerptCache {
    clock: u64,
    entries: HashMap<(ContentKey128, usize), ExcerptEntry>,
}

struct ParsedEntry {
    events: ParsedEvents,
    bytes: usize,
    stamp: u64,
}

#[derive(Default)]
struct ParsedMarkdownCache {
    clock: u64,
    total_bytes: usize,
    entries: HashMap<ContentKey128, ParsedEntry>,
}

impl ParsedMarkdownCache {
    fn get(&mut self, key: &ContentKey128) -> Option<ParsedEvents> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.stamp = self.clock;
        Some(Arc::clone(&entry.events))
    }

    fn insert(
        &mut self,
        key: ContentKey128,
        events: ParsedEvents,
        bytes: usize,
    ) -> Vec<ParsedEvents> {
        let mut evicted_events = Vec::new();
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            evicted_events.push(prev.events);
        }
        if bytes > MAX_PARSED_MARKDOWN_TOTAL_BYTES {
            return evicted_events;
        }
        if self.entries.len() >= MAX_PARSED_MARKDOWN_ENTRIES {
            for entry in evict_oldest_entries(
                &mut self.entries,
                |entry| entry.stamp,
                MAX_PARSED_MARKDOWN_ENTRIES * 3 / 4,
            ) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                evicted_events.push(entry.events);
            }
        }
        if self.total_bytes.saturating_add(bytes) > MAX_PARSED_MARKDOWN_TOTAL_BYTES
            && !self.entries.is_empty()
        {
            let mut ranked: Vec<(u64, ContentKey128)> = self
                .entries
                .iter()
                .map(|(&k, v)| (v.stamp, k))
                .collect();
            ranked.sort_unstable_by_key(|&(stamp, _)| stamp);
            for (_, old_key) in ranked {
                if self.total_bytes.saturating_add(bytes) <= MAX_PARSED_MARKDOWN_TOTAL_BYTES {
                    break;
                }
                if let Some(old) = self.entries.remove(&old_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                    evicted_events.push(old.events);
                }
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        self.entries.insert(
            key,
            ParsedEntry {
                events,
                bytes,
                stamp,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        evicted_events
    }
}

fn content_digest(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// 128-bit dual-digest plus exact byte length, allowing caches to identify
/// documents without pinning multi-hundred-KiB source buffers in RAM.
fn content_digest_128(text: &str) -> ContentKey128 {
    use std::hash::{Hash, Hasher};
    let bytes = text.as_bytes();
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h1);
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    0x9E37_79B9_7F4A_7C15_u64.hash(&mut h2);
    bytes.len().hash(&mut h2);
    let chunks = bytes.chunks_exact(8);
    let rem = chunks.remainder();
    for chunk in chunks {
        if let Ok(arr) = <[u8; 8]>::try_from(chunk) {
            let w = u64::from_le_bytes(arr);
            h2.write_u64(w.rotate_left(17) ^ 0xBF58_476D_1CE4_E5B9_u64);
        }
    }
    if !rem.is_empty() {
        rem.hash(&mut h2);
    }
    0x94D0_49BB_1331_11EB_u64.hash(&mut h2);
    (h1.finish(), h2.finish(), bytes.len())
}

fn estimate_parsed_events_bytes(events: &ParsedEvents) -> usize {
    let mut bytes = events
        .len()
        .saturating_mul(std::mem::size_of::<(Event<'static>, std::ops::Range<usize>)>())
        .saturating_add(64);
    for (ev, _) in events.iter() {
        match ev {
            Event::Text(s)
            | Event::Code(s)
            | Event::Html(s)
            | Event::InlineHtml(s)
            | Event::FootnoteReference(s)
            | Event::InlineMath(s)
            | Event::DisplayMath(s) => {
                bytes = bytes.saturating_add(s.len());
            }
            Event::Start(tag) => match tag {
                Tag::Link {
                    dest_url,
                    title,
                    id,
                    ..
                }
                | Tag::Image {
                    dest_url,
                    title,
                    id,
                    ..
                } => {
                    bytes = bytes
                        .saturating_add(dest_url.len())
                        .saturating_add(title.len())
                        .saturating_add(id.len());
                }
                Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(lang)) => {
                    bytes = bytes.saturating_add(lang.len());
                }
                Tag::FootnoteDefinition(label) => {
                    bytes = bytes.saturating_add(label.len());
                }
                Tag::Heading {
                    id,
                    classes,
                    attrs,
                    ..
                } => {
                    if let Some(id) = id {
                        bytes = bytes.saturating_add(id.len());
                    }
                    for c in classes {
                        bytes = bytes.saturating_add(c.len());
                    }
                    for (k, v) in attrs {
                        bytes = bytes.saturating_add(k.len());
                        if let Some(v) = v {
                            bytes = bytes.saturating_add(v.len());
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    bytes
}

/// Fast full-buffer 64-bit content fingerprint used to validate steady-state
/// `(ptr, len)` cache hits across every byte of the buffer so same-length edits
/// anywhere in a document never serve stale `ParsedEvents`.
fn quick_fingerprint(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut acc: u64 =
        (bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
    let chunks = bytes.chunks_exact(8);
    let rem = chunks.remainder();
    for chunk in chunks {
        if let Ok(arr) = <[u8; 8]>::try_from(chunk) {
            let w = u64::from_le_bytes(arr);
            acc = acc.rotate_left(5) ^ w;
            acc = acc.wrapping_mul(0x517C_C1B7_2722_0A95);
        }
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        acc = acc.rotate_left(5) ^ u64::from_le_bytes(tail);
        acc = acc.wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    acc ^= acc >> 33;
    acc = acc.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    acc ^= acc >> 33;
    acc
}

struct FastPtrEntry {
    ptr: usize,
    len: usize,
    fingerprint: u64,
    events: ParsedEvents,
}

fn fast_ptr_markdown_cache() -> &'static Mutex<Vec<FastPtrEntry>> {
    static CACHE: OnceLock<Mutex<Vec<FastPtrEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_FAST_PTR_ENTRIES)))
}

fn forget_fast_ptr_events(evicted: &[ParsedEvents]) {
    if evicted.is_empty() {
        return;
    }
    let mut guard = fast_ptr_markdown_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|entry| !evicted.iter().any(|old| Arc::ptr_eq(&entry.events, old)));
}

fn remember_fast_ptr_events(ptr: usize, len: usize, fingerprint: u64, events: &ParsedEvents) {
    let mut guard = fast_ptr_markdown_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(pos) = guard.iter().position(|e| e.ptr == ptr && e.len == len) {
        let mut entry = guard.remove(pos);
        entry.fingerprint = fingerprint;
        entry.events = Arc::clone(events);
        guard.insert(0, entry);
        return;
    }
    while guard.len() >= MAX_FAST_PTR_ENTRIES {
        guard.pop();
    }
    guard.insert(
        0,
        FastPtrEntry {
            ptr,
            len,
            fingerprint,
            events: Arc::clone(events),
        },
    );
}

fn evict_oldest_entries<K: Eq + std::hash::Hash + Copy, V>(
    entries: &mut HashMap<K, V>,
    stamp_of: impl Fn(&V) -> u64,
    keep_at_most: usize,
) -> Vec<V> {
    if entries.len() <= keep_at_most {
        return Vec::new();
    }
    let mut ranked: Vec<(u64, K)> = entries
        .iter()
        .map(|(&k, v)| (stamp_of(v), k))
        .collect();
    ranked.sort_unstable_by_key(|&(stamp, _)| stamp);
    let drop_count = entries.len().saturating_sub(keep_at_most);
    let mut evicted = Vec::with_capacity(drop_count);
    for (_, key) in ranked.into_iter().take(drop_count) {
        if let Some(val) = entries.remove(&key) {
            evicted.push(val);
        }
    }
    evicted
}

fn excerpt_cache() -> &'static Mutex<ExcerptCache> {
    static CACHE: OnceLock<Mutex<ExcerptCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ExcerptCache::default()))
}

fn parsed_markdown_cache() -> &'static Mutex<ParsedMarkdownCache> {
    static CACHE: OnceLock<Mutex<ParsedMarkdownCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ParsedMarkdownCache::default()))
}

fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

fn parse_markdown_events(text: &str) -> ParsedEvents {
    Parser::new_ext(text, markdown_options())
        .into_offset_iter()
        .map(|(event, span)| (event.into_static(), span))
        .collect::<Vec<_>>()
        .into()
}

fn large_markdown_cache() -> &'static Mutex<VecDeque<(ContentKey128, ParsedEvents)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(ContentKey128, ParsedEvents)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_LARGE_MARKDOWN_ENTRIES)))
}

fn cached_markdown_events(text: &str) -> ParsedEvents {
    let ptr = text.as_ptr() as usize;
    let len = text.len();
    if len <= MAX_LARGE_MARKDOWN_BYTES {
        let fp = quick_fingerprint(text);
        {
            let mut guard = fast_ptr_markdown_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(pos) = guard
                .iter()
                .position(|e| e.ptr == ptr && e.len == len && e.fingerprint == fp)
            {
                let events = Arc::clone(&guard[pos].events);
                if pos > 0 {
                    let entry = guard.remove(pos);
                    guard.insert(0, entry);
                }
                return events;
            }
        }

        let key = content_digest_128(text);
        if len > MAX_CACHED_MARKDOWN_BYTES {
            {
                let mut guard = large_markdown_cache()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
                    if let Some(entry) = guard.remove(pos) {
                        let events = Arc::clone(&entry.1);
                        guard.push_back(entry);
                        drop(guard);
                        remember_fast_ptr_events(ptr, len, fp, &events);
                        return events;
                    }
                }
            }
            let events = parse_markdown_events(text);
            let mut guard = large_markdown_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
                if let Some(entry) = guard.remove(pos) {
                    let existing = Arc::clone(&entry.1);
                    guard.push_back(entry);
                    drop(guard);
                    remember_fast_ptr_events(ptr, len, fp, &existing);
                    return existing;
                }
            }
            let mut evicted_events = Vec::new();
            while guard.len() >= MAX_LARGE_MARKDOWN_ENTRIES {
                if let Some((_, evicted)) = guard.pop_front() {
                    evicted_events.push(evicted);
                }
            }
            guard.push_back((key, Arc::clone(&events)));
            drop(guard);
            forget_fast_ptr_events(&evicted_events);
            remember_fast_ptr_events(ptr, len, fp, &events);
            return events;
        }
        {
            let mut guard = parsed_markdown_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(events) = guard.get(&key) {
                drop(guard);
                remember_fast_ptr_events(ptr, len, fp, &events);
                return events;
            }
        }
        let events = parse_markdown_events(text);
        let bytes = estimate_parsed_events_bytes(&events);
        let evicted_events = {
            let mut guard = parsed_markdown_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(key, Arc::clone(&events), bytes)
        };
        forget_fast_ptr_events(&evicted_events);
        if bytes <= MAX_PARSED_MARKDOWN_TOTAL_BYTES {
            remember_fast_ptr_events(ptr, len, fp, &events);
        }
        return events;
    }
    parse_markdown_events(text)
}

fn compute_excerpt(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let target_chars = limit.saturating_add(64);
    let mut plain = String::with_capacity(target_chars.min(4096));
    let mut char_count = 0_usize;
    let mut prev_space = true;
    let mut in_metadata = false;

    let push_norm = |src: &str,
                     plain: &mut String,
                     char_count: &mut usize,
                     prev_space: &mut bool|
     -> bool {
        for ch in src.chars() {
            if ch.is_whitespace() {
                if !*prev_space {
                    plain.push(' ');
                    *char_count += 1;
                    *prev_space = true;
                    if *char_count >= target_chars {
                        return true;
                    }
                }
            } else {
                plain.push(ch);
                *char_count += 1;
                *prev_space = false;
                if *char_count >= target_chars {
                    return true;
                }
            }
        }
        false
    };

    for event in Parser::new_ext(text, markdown_options()) {
        match event {
            Event::Start(Tag::MetadataBlock(_)) => in_metadata = true,
            Event::End(TagEnd::MetadataBlock(_)) => in_metadata = false,
            _ if in_metadata => {}
            Event::Text(chunk)
            | Event::Code(chunk)
            | Event::InlineMath(chunk)
            | Event::DisplayMath(chunk)
                if push_norm(&chunk, &mut plain, &mut char_count, &mut prev_space) =>
            {
                break;
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::TableCell
                | TagEnd::CodeBlock,
            ) if !prev_space => {
                plain.push(' ');
                char_count += 1;
                prev_space = true;
                if char_count >= target_chars {
                    break;
                }
            }
            _ => {}
        }
    }
    truncate_words(plain.trim_end(), limit)
}

/// A short reading preview, with Markdown formatting removed before truncation.
/// The full source and formatted message remain available in the conversation.
pub fn excerpt(text: &str, limit: usize) -> String {
    if text.len() > MAX_CACHED_MARKDOWN_BYTES {
        return compute_excerpt(text, limit);
    }
    let key = (content_digest_128(text), limit);
    {
        let mut guard = excerpt_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = &mut *guard;
        if let Some(entry) = cache.entries.get_mut(&key) {
            cache.clock = cache.clock.wrapping_add(1);
            entry.stamp = cache.clock;
            return entry.output.clone();
        }
    }
    let output = compute_excerpt(text, limit);
    let mut guard = excerpt_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = &mut *guard;
    if cache.entries.len() >= MAX_EXCERPT_CACHE_ENTRIES && !cache.entries.contains_key(&key) {
        let _ = evict_oldest_entries(
            &mut cache.entries,
            |entry| entry.stamp,
            MAX_EXCERPT_CACHE_ENTRIES * 3 / 4,
        );
    }
    cache.clock = cache.clock.wrapping_add(1);
    let stamp = cache.clock;
    cache.entries.insert(
        key,
        ExcerptEntry {
            output: output.clone(),
            stamp,
        },
    );
    output
}

/// Truncate `text` to at most `limit` characters on a clean word boundary,
/// snapping back to the last ASCII whitespace within 16 chars of the cutoff
/// (when present in the second half of the window) and trimming dangling
/// punctuation before appending `'…'`.
pub(crate) fn truncate_words(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    truncate_head(head, chars.next(), limit)
}

pub(crate) fn truncate_head(head: String, next: Option<char>, limit: usize) -> String {
    let Some(next) = next else {
        return head;
    };
    let at_boundary = next.is_ascii_whitespace()
        || head.chars().next_back().is_some_and(|c| c.is_ascii_whitespace());
    let slice = if at_boundary {
        head.as_str()
    } else {
        let floor = (limit / 2).max(limit.saturating_sub(16));
        let mut split = None;
        for (char_pos, (byte_pos, c)) in head.char_indices().enumerate() {
            if char_pos >= floor && c.is_ascii_whitespace() {
                split = Some(byte_pos);
            }
        }
        split.map_or(head.as_str(), |byte_pos| &head[..byte_pos])
    };
    let trimmed = slice.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | '…' | ',' | ';' | ':' | '—' | '–' | '-' | '(')
    });
    let mut out = if trimmed.is_empty() {
        head.trim_end().to_owned()
    } else {
        trimmed.to_owned()
    };
    out.push('…');
    out
}

#[derive(Clone, Debug)]
pub(crate) struct MarkdownHeading {
    pub level: u8,
    pub title: String,
    pub ordinal: usize,
}

pub(crate) fn markdown_headings(text: &str) -> Vec<MarkdownHeading> {
    let events = cached_markdown_events(text);
    let mut out = Vec::new();
    let mut active: Option<(u8, usize, String)> = None;
    let mut h13_ordinal = 0_usize;
    for (event, _) in events.iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let lvl = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                if lvl <= 3 {
                    let ord = h13_ordinal;
                    h13_ordinal += 1;
                    active = Some((lvl, ord, String::new()));
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, ordinal, raw_title)) = active.take() {
                    let title = raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !title.is_empty() {
                        out.push(MarkdownHeading {
                            level,
                            title,
                            ordinal,
                        });
                    }
                }
            }
            Event::Text(t) | Event::Code(t) | Event::InlineMath(t) => {
                if let Some((_, _, buf)) = &mut active {
                    buf.push_str(t.as_ref());
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, _, buf)) = &mut active {
                    buf.push(' ');
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MarkdownStyle {
    pub body_size: f32,
    pub mono_size: f32,
}

impl Default for MarkdownStyle {
    fn default() -> Self {
        Self {
            body_size: theme::BODY_TEXT,
            mono_size: theme::MONO_TEXT,
        }
    }
}

impl MarkdownStyle {
    pub(crate) fn from_ui(ui: &Ui) -> Self {
        let styles = &ui.style().text_styles;
        let body_size = styles
            .get(&egui::TextStyle::Body)
            .map(|f| f.size)
            .filter(|s| s.is_finite() && *s > 0.0_f32)
            .unwrap_or(theme::BODY_TEXT);
        let mono_size = styles
            .get(&egui::TextStyle::Monospace)
            .map(|f| f.size)
            .filter(|s| s.is_finite() && *s > 0.0_f32)
            .unwrap_or(theme::MONO_TEXT);
        Self {
            body_size,
            mono_size,
        }
    }

    fn scale(self) -> f32 {
        (self.body_size / theme::BODY_TEXT).clamp(0.5_f32, 2.5_f32)
    }

    fn mono_scale(self) -> f32 {
        (self.mono_size / theme::MONO_TEXT).clamp(0.5_f32, 2.5_f32)
    }

    fn inline_code_size(self) -> f32 {
        (self.mono_size * 0.96_f32).clamp(9.0_f32, 32.0_f32)
    }

    fn table_body_size(self) -> f32 {
        (theme::SMALL_TEXT * self.scale()).clamp(10.0_f32, 32.0_f32)
    }

    fn table_mono_size(self) -> f32 {
        (self.mono_size * 0.90_f32).clamp(9.0_f32, 30.0_f32)
    }

    fn line_height(self) -> f32 {
        self.body_size * 1.42_f32
    }

    fn quote_indent_step(self) -> f32 {
        14.0_f32 * self.scale()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MarkdownViewOptions<'a> {
    pub find_query: &'a str,
    pub active_match: usize,
    pub scroll_to_match: bool,
    pub scroll_to_heading: Option<usize>,
    pub style: Option<MarkdownStyle>,
    pub section_markers: &'a [(usize, SectionMarkerTone)],
    pub inline_code_bg: Option<egui::Color32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MarkdownRenderReport {
    pub match_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_entry_does_not_pin_source_buffer() {
        // ExcerptEntry holds only the short `output: String` and `stamp: u64`,
        // never a full `source: Arc<str>` (which would add 16 bytes to the struct
        // and pin up to 256 KiB per cached entry).
        assert_eq!(
            std::mem::size_of::<ExcerptEntry>(),
            std::mem::size_of::<String>() + std::mem::size_of::<u64>()
        );
        assert_eq!(
            std::mem::size_of::<ParsedEntry>(),
            std::mem::size_of::<ParsedEvents>()
                + std::mem::size_of::<usize>()
                + std::mem::size_of::<u64>()
        );

        let large_a = format!("# Heading A\n\n{}", "alpha ".repeat(20_000));
        let large_b = format!("# Heading B\n\n{}", "bravo ".repeat(20_000));
        assert_ne!(content_digest_128(&large_a), content_digest_128(&large_b));
        assert_eq!(content_digest_128(&large_a), content_digest_128(&large_a));

        let ex_a = excerpt(&large_a, 80);
        let ex_b = excerpt(&large_b, 80);
        assert!(ex_a.starts_with("Heading A"));
        assert!(ex_b.starts_with("Heading B"));
        assert!(ex_a.len() <= 256);
    }

    #[test]
    fn parsed_markdown_cache_enforces_4mib_total_byte_budget() {
        let mut cache = ParsedMarkdownCache::default();
        let empty_events: ParsedEvents = Vec::new().into();
        let chunk_bytes = 600 * 1024; // 600 KiB per entry -> 6 MiB across 10 entries.

        for i in 0..10_u64 {
            let key = (i + 1, i.wrapping_mul(31) + 7, chunk_bytes);
            let _ = cache.insert(key, Arc::clone(&empty_events), chunk_bytes);
            assert!(
                cache.total_bytes <= MAX_PARSED_MARKDOWN_TOTAL_BYTES,
                "total_bytes {} exceeded 4 MiB cap",
                cache.total_bytes
            );
            let actual_sum: usize = cache.entries.values().map(|e| e.bytes).sum();
            assert_eq!(cache.total_bytes, actual_sum);
        }

        // At 600 KiB each under a 4 MiB (4096 KiB) budget, at most 6 entries fit (3600 KiB).
        assert_eq!(cache.entries.len(), 6);
        assert_eq!(cache.total_bytes, 6 * chunk_bytes);

        // Touching the oldest surviving entry (i = 4) promotes its LRU recency.
        let promoted_key = (5, 4_u64.wrapping_mul(31) + 7, chunk_bytes);
        assert!(cache.get(&promoted_key).is_some());

        // Inserting one more 600 KiB entry evicts i = 5 rather than the promoted i = 4.
        let extra_key = (99, 123, chunk_bytes);
        let evicted = cache.insert(extra_key, Arc::clone(&empty_events), chunk_bytes);
        assert_eq!(evicted.len(), 1);
        assert!(cache.entries.contains_key(&promoted_key));
        assert!(cache.entries.contains_key(&extra_key));
        assert!(cache.total_bytes <= MAX_PARSED_MARKDOWN_TOTAL_BYTES);

        // An oversized entry above the 4 MiB budget is not cached and does not wipe existing entries.
        let prev_len = cache.entries.len();
        let prev_bytes = cache.total_bytes;
        let _ = cache.insert(
            (777, 888, MAX_PARSED_MARKDOWN_TOTAL_BYTES + 1),
            Arc::clone(&empty_events),
            MAX_PARSED_MARKDOWN_TOTAL_BYTES + 1,
        );
        assert_eq!(cache.entries.len(), prev_len);
        assert_eq!(cache.total_bytes, prev_bytes);
    }

    #[test]
    fn quick_fingerprint_detects_same_length_middle_edit() {
        let mut a = "x".repeat(20_000);
        let mut b = a.clone();
        b.replace_range(7_777..7_778, "y");
        assert_eq!(a.len(), b.len());
        assert_ne!(quick_fingerprint(&a), quick_fingerprint(&b));
        // Also ensure mutating in place at the exact same address changes fingerprint.
        let fp_before = quick_fingerprint(&a);
        a.replace_range(7_777..7_778, "z");
        assert_ne!(fp_before, quick_fingerprint(&a));
    }

    #[test]
    fn excerpt_breaks_early_and_matches_normalized_prefix() {
        let doc = format!("# Intro\n\nFirst   paragraph.\n\n{}", "word ".repeat(200_000));
        let ex = excerpt(&doc, 40);
        assert!(ex.starts_with("Intro First paragraph."));
        assert!(ex.chars().count() <= 41);
    }
}
