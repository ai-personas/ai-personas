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
const MAX_LARGE_MARKDOWN_ENTRIES: usize = 2;
const MAX_LARGE_MARKDOWN_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXCERPT_CACHE_ENTRIES: usize = 512;
const MAX_PARSED_MARKDOWN_ENTRIES: usize = 128;
const MAX_FAST_PTR_ENTRIES: usize = 256;
const FULL_FINGERPRINT_THRESHOLD: usize = 4096;

type ParsedEvents = Arc<[(Event<'static>, std::ops::Range<usize>)]>;

struct ExcerptEntry {
    source: Arc<str>,
    limit: usize,
    output: String,
    stamp: u64,
}

#[derive(Default)]
struct ExcerptCache {
    clock: u64,
    entries: HashMap<(u64, usize, usize), ExcerptEntry>,
}

struct ParsedEntry {
    source: Arc<str>,
    events: ParsedEvents,
    stamp: u64,
}

#[derive(Default)]
struct ParsedMarkdownCache {
    clock: u64,
    entries: HashMap<(u64, usize), ParsedEntry>,
}

fn content_digest(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// O(1) sampled content fingerprint used to validate steady-state `(ptr, len)`
/// cache hits without hashing or `memcmp`-ing multi-hundred-KiB buffers every frame.
/// Buffers up to `FULL_FINGERPRINT_THRESHOLD` are hashed in full.
fn quick_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    len.hash(&mut hasher);
    if len <= FULL_FINGERPRINT_THRESHOLD {
        bytes.hash(&mut hasher);
        return hasher.finish();
    }
    bytes[..128].hash(&mut hasher);
    bytes[len - 128..].hash(&mut hasher);
    let step = (len - 256) / 8;
    for i in 1..=8 {
        let off = (128 + step.saturating_mul(i)).min(len - 160);
        bytes[off..off + 32].hash(&mut hasher);
    }
    hasher.finish()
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

fn remember_fast_ptr_events(ptr: usize, len: usize, fingerprint: u64, events: &ParsedEvents) {
    let mut guard = fast_ptr_markdown_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(pos) = guard
        .iter()
        .position(|e| e.ptr == ptr && e.len == len && e.fingerprint == fingerprint)
    {
        if pos > 0 {
            let entry = guard.remove(pos);
            guard.insert(0, entry);
        }
        return;
    }
    if guard.len() >= MAX_FAST_PTR_ENTRIES {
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
) {
    if entries.len() <= keep_at_most {
        return;
    }
    let mut ranked: Vec<(u64, K)> = entries
        .iter()
        .map(|(&k, v)| (stamp_of(v), k))
        .collect();
    ranked.sort_unstable_by_key(|&(stamp, _)| stamp);
    let drop_count = entries.len().saturating_sub(keep_at_most);
    for (_, key) in ranked.into_iter().take(drop_count) {
        entries.remove(&key);
    }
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

fn large_markdown_cache() -> &'static Mutex<VecDeque<((u64, usize), Arc<str>, ParsedEvents)>> {
    static CACHE: OnceLock<Mutex<VecDeque<((u64, usize), Arc<str>, ParsedEvents)>>> =
        OnceLock::new();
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

        let key = (content_digest(text), len);
        if len > MAX_CACHED_MARKDOWN_BYTES {
            {
                let mut guard = large_markdown_cache()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(pos) = guard
                    .iter()
                    .position(|(k, src, _)| *k == key && src.as_ref() == text)
                {
                    if let Some(entry) = guard.remove(pos) {
                        let events = Arc::clone(&entry.2);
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
            if let Some(pos) = guard
                .iter()
                .position(|(k, src, _)| *k == key && src.as_ref() == text)
            {
                if let Some(entry) = guard.remove(pos) {
                    let existing = Arc::clone(&entry.2);
                    guard.push_back(entry);
                    drop(guard);
                    remember_fast_ptr_events(ptr, len, fp, &existing);
                    return existing;
                }
            }
            while guard.len() >= MAX_LARGE_MARKDOWN_ENTRIES {
                guard.pop_front();
            }
            guard.push_back((key, Arc::from(text), Arc::clone(&events)));
            drop(guard);
            remember_fast_ptr_events(ptr, len, fp, &events);
            return events;
        }
        {
            let mut guard = parsed_markdown_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let cache = &mut *guard;
            if let Some(entry) = cache.entries.get_mut(&key) {
                if entry.source.as_ref() == text {
                    cache.clock = cache.clock.wrapping_add(1);
                    entry.stamp = cache.clock;
                    let events = Arc::clone(&entry.events);
                    drop(guard);
                    remember_fast_ptr_events(ptr, len, fp, &events);
                    return events;
                }
            }
        }
        let events = parse_markdown_events(text);
        let mut guard = parsed_markdown_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = &mut *guard;
        if cache.entries.len() >= MAX_PARSED_MARKDOWN_ENTRIES && !cache.entries.contains_key(&key) {
            evict_oldest_entries(
                &mut cache.entries,
                |entry| entry.stamp,
                MAX_PARSED_MARKDOWN_ENTRIES * 3 / 4,
            );
        }
        cache.clock = cache.clock.wrapping_add(1);
        let stamp = cache.clock;
        cache.entries.insert(
            key,
            ParsedEntry {
                source: Arc::from(text),
                events: Arc::clone(&events),
                stamp,
            },
        );
        drop(guard);
        remember_fast_ptr_events(ptr, len, fp, &events);
        return events;
    }
    parse_markdown_events(text)
}

fn compute_excerpt(text: &str, limit: usize) -> String {
    let mut plain = String::new();
    let mut in_metadata = false;
    for event in Parser::new_ext(text, markdown_options()) {
        match event {
            Event::Start(Tag::MetadataBlock(_)) => in_metadata = true,
            Event::End(TagEnd::MetadataBlock(_)) => in_metadata = false,
            _ if in_metadata => {}
            Event::Text(text)
            | Event::Code(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => plain.push_str(&text),
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::TableCell
                | TagEnd::CodeBlock,
            ) => plain.push(' '),
            _ => {}
        }
    }
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_words(&plain, limit)
}

/// A short reading preview, with Markdown formatting removed before truncation.
/// The full source and formatted message remain available in the conversation.
pub fn excerpt(text: &str, limit: usize) -> String {
    if text.len() > MAX_CACHED_MARKDOWN_BYTES {
        return compute_excerpt(text, limit);
    }
    let key = (content_digest(text), text.len(), limit);
    {
        let mut guard = excerpt_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = &mut *guard;
        if let Some(entry) = cache.entries.get_mut(&key) {
            if entry.source.as_ref() == text && entry.limit == limit {
                cache.clock = cache.clock.wrapping_add(1);
                entry.stamp = cache.clock;
                return entry.output.clone();
            }
        }
    }
    let output = compute_excerpt(text, limit);
    let mut guard = excerpt_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = &mut *guard;
    if cache.entries.len() >= MAX_EXCERPT_CACHE_ENTRIES && !cache.entries.contains_key(&key) {
        evict_oldest_entries(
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
            source: Arc::from(text),
            limit,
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
        (self.mono_size * (13.5_f32 / theme::MONO_TEXT)).clamp(9.0_f32, 32.0_f32)
    }

    fn table_body_size(self) -> f32 {
        (theme::SMALL_TEXT * self.scale()).clamp(10.0_f32, 32.0_f32)
    }

    fn table_mono_size(self) -> f32 {
        (self.mono_size * (12.5_f32 / theme::MONO_TEXT)).clamp(9.0_f32, 30.0_f32)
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
