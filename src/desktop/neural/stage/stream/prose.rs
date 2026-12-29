//! Cached inline Markdown prose layout (`PROSE_CACHE`) and shared live neural
//! cadence instruments (phase stepper, cadence wave, live snippet, tool trail).

use super::super::super::widgets;
use super::super::{
    clock,
    model::{clip, NowState, PersonaNow},
};
use super::{
    format_bytes, format_elapsed_at, format_rate, frame_unix_secs, phosphor_caret_color, MindPhase,
    PersonaStreamTrace, WAVE_SAMPLES,
};
use crate::desktop::{design, document, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use pulldown_cmark::{
    Event as MdEvent, Options as MdOptions, Parser as MdParser, Tag as MdTag, TagEnd as MdTagEnd,
};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{hash_map::DefaultHasher, HashMap, VecDeque},
    hash::{Hash, Hasher},
    sync::Arc,
};

const PROSE_CACHE_CAP: usize = 32;

const PROSE_CACHE_MAX_INPUT_BYTES: usize = 8_192;

const INLINE_MD_GALLEY_MAX_INPUT_BYTES: usize = 32_768;
const INLINE_MD_GALLEY_MAX_ENTRIES: usize = 24;
const INLINE_MD_GALLEY_MAX_BYTES: usize = 3 * 1024 * 1024;
const STREAMING_GALLEY_SLOT_CAP: usize = 24;
const FIT_DOCKED_PROSE_MAX_ENTRIES: usize = 48;
const FIT_DOCKED_PROSE_MAX_BYTES: usize = 2 * 1024 * 1024;

struct Fnv64(u64);

impl Fnv64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(Self::PRIME);
        }
        self.0 = h;
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_color(&mut self, c: Color32) {
        self.write_bytes(&c.to_array());
    }

    #[inline]
    fn finish(self) -> u64 {
        self.0
    }
}

struct BoundedFifoCache<V> {
    cap: usize,
    map: HashMap<u64, V>,
    order: VecDeque<u64>,
}

impl<V: Clone> BoundedFifoCache<V> {
    fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
        }
    }

    fn get(&self, key: u64) -> Option<V> {
        self.map.get(&key).cloned()
    }

    fn insert(&mut self, key: u64, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                self.map.clear();
                break;
            }
        }
        self.order.push_back(key);
        self.map.insert(key, value);
    }
}

fn estimate_galley_bytes(galley: &egui::Galley) -> usize {
    galley
        .num_vertices
        .saturating_mul(20)
        .saturating_add(galley.num_indices.saturating_mul(4))
        .saturating_add(galley.job.text.len().saturating_mul(4))
        .saturating_add(galley.rows.len().saturating_mul(96))
}

struct ByteBudgetLruGalleyCache {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    clock: u64,
    map: HashMap<u64, (Arc<egui::Galley>, usize, u64)>,
}

impl ByteBudgetLruGalleyCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        let max_entries = max_entries.max(1);
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            clock: 0,
            map: HashMap::with_capacity(max_entries),
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.total_bytes = 0;
    }

    fn get(&mut self, key: u64) -> Option<Arc<egui::Galley>> {
        let (galley, _, stamp) = self.map.get_mut(&key)?;
        self.clock = self.clock.wrapping_add(1);
        *stamp = self.clock;
        Some(Arc::clone(galley))
    }

    fn insert(&mut self, key: u64, galley: Arc<egui::Galley>) {
        let bytes = estimate_galley_bytes(&galley);
        if let Some((_, old_bytes, _)) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        while !self.map.is_empty()
            && (self.map.len() >= self.max_entries
                || self.total_bytes.saturating_add(bytes) > self.max_bytes)
        {
            let Some(oldest_key) = self
                .map
                .iter()
                .min_by_key(|(_, (_, _, stamp))| *stamp)
                .map(|(&k, _)| k)
            else {
                break;
            };
            if let Some((_, old_bytes, _)) = self.map.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.map.insert(key, (galley, bytes, self.clock));
    }
}

struct StreamingSlotGalleyCache {
    max_slots: usize,
    max_bytes: usize,
    total_bytes: usize,
    clock: u64,
    slots: HashMap<u64, (u64, Arc<egui::Galley>, usize, u64)>,
}

impl StreamingSlotGalleyCache {
    fn new(max_slots: usize, max_bytes: usize) -> Self {
        let max_slots = max_slots.max(1);
        Self {
            max_slots,
            max_bytes,
            total_bytes: 0,
            clock: 0,
            slots: HashMap::with_capacity(max_slots),
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.total_bytes = 0;
    }

    fn get(&mut self, slot_id_hash: u64, content_key: u64) -> Option<Arc<egui::Galley>> {
        let (stored_key, galley, _, stamp) = self.slots.get_mut(&slot_id_hash)?;
        if *stored_key != content_key {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        *stamp = self.clock;
        Some(Arc::clone(galley))
    }

    fn insert(&mut self, slot_id_hash: u64, content_key: u64, galley: Arc<egui::Galley>) {
        let bytes = estimate_galley_bytes(&galley);
        if let Some((_, _, old_bytes, _)) = self.slots.remove(&slot_id_hash) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        while !self.slots.is_empty()
            && (self.slots.len() >= self.max_slots
                || self.total_bytes.saturating_add(bytes) > self.max_bytes)
        {
            let Some(oldest_slot) = self
                .slots
                .iter()
                .min_by_key(|(_, (_, _, _, stamp))| *stamp)
                .map(|(&k, _)| k)
            else {
                break;
            };
            if let Some((_, _, old_bytes, _)) = self.slots.remove(&oldest_slot) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.slots
            .insert(slot_id_hash, (content_key, galley, bytes, self.clock));
    }
}

thread_local! {
    static PLAIN_MD_CACHE: RefCell<BoundedFifoCache<Arc<str>>> =
        RefCell::new(BoundedFifoCache::new(PROSE_CACHE_CAP));
    static INLINE_MD_JOB_CACHE: RefCell<BoundedFifoCache<Arc<egui::text::LayoutJob>>> =
        RefCell::new(BoundedFifoCache::new(PROSE_CACHE_CAP));
    static GALLEY_CACHE_ENV: Cell<Option<(u64, [usize; 2])>> = const { Cell::new(None) };
    static INLINE_MD_GALLEY_CACHE: RefCell<ByteBudgetLruGalleyCache> =
        RefCell::new(ByteBudgetLruGalleyCache::new(
            INLINE_MD_GALLEY_MAX_ENTRIES,
            INLINE_MD_GALLEY_MAX_BYTES,
        ));
    static STREAMING_GALLEY_SLOT_CACHE: RefCell<StreamingSlotGalleyCache> =
        RefCell::new(StreamingSlotGalleyCache::new(
            STREAMING_GALLEY_SLOT_CAP,
            INLINE_MD_GALLEY_MAX_BYTES,
        ));
    static FIT_DOCKED_PROSE_CACHE: RefCell<ByteBudgetLruGalleyCache> =
        RefCell::new(ByteBudgetLruGalleyCache::new(
            FIT_DOCKED_PROSE_MAX_ENTRIES,
            FIT_DOCKED_PROSE_MAX_BYTES,
        ));
}

fn sync_galley_cache_env(epoch: u64, atlas_size: [usize; 2]) {
    let env = Some((epoch, atlas_size));
    GALLEY_CACHE_ENV.with(|cell| {
        if cell.get() != env {
            cell.set(env);
            INLINE_MD_GALLEY_CACHE.with(|c| c.borrow_mut().clear());
            STREAMING_GALLEY_SLOT_CACHE.with(|c| c.borrow_mut().clear());
            FIT_DOCKED_PROSE_CACHE.with(|c| c.borrow_mut().clear());
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop::neural::stage) enum ProseBaseStyle {
    /// Crisp upright Inter (outward speech / peer dialogue / public reply).
    Upright,
    /// Editorial serif italic (`Instrument Serif Italic` at >= 13pt via
    /// `design::display_italic_font_for`) for inner thinking / reasoning.
    EditorialItalic,
}

#[inline]
fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(nb.len())
        .any(|w| w.eq_ignore_ascii_case(nb))
}

/// Sanitize live voice/preview strings for studio presentation:
/// strips raw `[Turn N · <id>]` tags, `Tools: <rpc> · ` prefixes (converting them
/// into a clean human cognitive badge hint), and noisy `Thinking:` / `Working:` / `Note:`
/// tracker prefixes while leaving raw payloads untouched in `Raw Log`.
///
/// Returns `Cow::Borrowed` on the common clean fast path (zero heap allocation).
pub(in crate::desktop::neural::stage) fn sanitize_live_voice_prose(
    raw: &str,
) -> (Option<Cow<'static, str>>, Cow<'_, str>) {
    let mut s = raw
        .trim_matches('\u{feff}')
        .trim_start_matches(['\r', '\n'])
        .trim();
    if s.is_empty() {
        return (None, Cow::Borrowed(""));
    }

    // Strip leading `[Turn N ...]` tags (e.g. `[Turn 4 · inv-abc123] `)
    while let Some(rest) = s.strip_prefix("[Turn ") {
        if let Some(close) = rest.find(']') {
            let after = rest[close + 1..].trim_start_matches([' ', ':', '·', '-', '—', '\n', '\r']);
            s = after;
        } else {
            break;
        }
    }

    let mut hint: Option<Cow<'static, str>> = None;

    // Strip `Tools: <tool_name> · <body>` or `Tool: <tool_name> · <body>`
    if let Some(after_tools) = s
        .strip_prefix("Tools: ")
        .or_else(|| s.strip_prefix("Tool: "))
        .or_else(|| s.strip_prefix("Tools:"))
    {
        let after_tools = after_tools.trim_start();
        let (tool_part, body_part) = if let Some((t, b)) = after_tools.split_once(" · ") {
            (t.trim(), b.trim())
        } else if let Some((t, b)) = after_tools.split_once(": ") {
            (t.trim(), b.trim())
        } else if let Some((t, b)) = after_tools.split_once('\n') {
            (t.trim(), b.trim())
        } else {
            (after_tools.trim(), "")
        };
        let first_tool = tool_part
            .split([',', ' ', '›'])
            .next()
            .unwrap_or(tool_part)
            .trim();
        let badge: Cow<'static, str> = match first_tool {
            "peer.message" => Cow::Borrowed("Messaging peer"),
            "peer.respond" => {
                if contains_ascii_case_insensitive(body_part, "declin") {
                    Cow::Borrowed("Declining invitation")
                } else {
                    Cow::Borrowed("Accepting invitation")
                }
            }
            "peer.invite" => Cow::Borrowed("Inviting peer"),
            "persona.initialize" => Cow::Borrowed("Forging E1 compass"),
            "asset.save" => Cow::Borrowed("Saving artifact"),
            "asset.read" => Cow::Borrowed("Reading artifact"),
            "result.deliver" => Cow::Borrowed("Delivering"),
            "result.review" => Cow::Borrowed("Reviewing"),
            other if !other.is_empty() => Cow::Owned(super::human_tool_verb_active(other, false)),
            _ => Cow::Borrowed("Working"),
        };
        hint = Some(badge);
        s = body_part;
    }

    // Strip noisy live-preview tracker prefixes (`Thinking: `, `Working: `, `Note: `)
    if let Some(rest) = s
        .strip_prefix("Thinking: ")
        .or_else(|| s.strip_prefix("Working: "))
        .or_else(|| s.strip_prefix("Note: "))
    {
        s = rest.trim_start();
    }

    // Strip any embedded `[Turn N · <id>]` fragments inside the body
    let cleaned = if s.contains("[Turn ") {
        let mut out = String::with_capacity(s.len());
        let mut cur = 0usize;
        while let Some(rel) = s[cur..].find("[Turn ") {
            let start = cur + rel;
            out.push_str(&s[cur..start]);
            if let Some(close_rel) = s[start..].find(']') {
                cur = start + close_rel + 1;
                while cur < s.len() && matches!(s.as_bytes()[cur], b' ' | b':') {
                    cur += 1;
                }
            } else {
                out.push_str(&s[start..]);
                cur = s.len();
                break;
            }
        }
        out.push_str(&s[cur..]);
        Cow::Owned(out.trim().to_owned())
    } else {
        Cow::Borrowed(s.trim())
    };

    (hint, cleaned)
}

/// Paint a smooth top-edge vertical scroll fade (`bg` 100% → `TRANSPARENT`) plus a
/// thin overhang cap so bottom-pinned streaming prose dissolves gracefully instead
/// of being guillotined mid-glyph at the top of the well.
pub(super) fn paint_top_scroll_fade(ui: &Ui, viewport: Rect, bg: Color32, max_fade_h: f32) {
    if !viewport.is_finite() || !viewport.is_positive() || !max_fade_h.is_finite() {
        return;
    }
    let fade_h = max_fade_h.min(viewport.height() * 0.42_f32);
    if fade_h < 4.0_f32 || viewport.width() < 8.0_f32 {
        return;
    }
    let margin = ui.visuals().clip_rect_margin.max(3.0_f32) + 1.0_f32;
    let solid = Color32::from_rgb(bg.r(), bg.g(), bg.b());
    let cap_rect = Rect::from_min_max(
        pos2(viewport.left() - margin, viewport.top() - margin),
        pos2(viewport.right() + margin, viewport.top()),
    );
    let fade_rect = Rect::from_min_max(
        pos2(viewport.left(), viewport.top()),
        pos2(viewport.right(), viewport.top() + fade_h),
    );
    let extended_clip = Rect::from_min_max(
        pos2(viewport.left() - margin, viewport.top() - margin),
        pos2(viewport.right() + margin, viewport.bottom()),
    );
    let painter = ui.painter().with_clip_rect(extended_clip.intersect(ui.clip_rect()));
    painter.rect_filled(cap_rect, CornerRadius::ZERO, solid);
    design::paint_pooled_mesh(&painter, 4, 2, |mesh| {
        mesh.colored_vertex(fade_rect.left_top(), solid);
        mesh.colored_vertex(fade_rect.right_top(), solid);
        mesh.colored_vertex(fade_rect.right_bottom(), Color32::TRANSPARENT);
        mesh.colored_vertex(fade_rect.left_bottom(), Color32::TRANSPARENT);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
    });
}

enum ProseHtmlKind<'a> {
    Drop,
    LineBreak,
    Rule,
    Literal(&'a str),
}

fn is_known_inline_html_tag(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "a" | "abbr"
            | "address"
            | "article"
            | "aside"
            | "audio"
            | "b"
            | "bdi"
            | "bdo"
            | "big"
            | "blockquote"
            | "body"
            | "br"
            | "button"
            | "canvas"
            | "caption"
            | "center"
            | "cite"
            | "code"
            | "col"
            | "colgroup"
            | "data"
            | "dd"
            | "del"
            | "details"
            | "dfn"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "font"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hgroup"
            | "hr"
            | "html"
            | "i"
            | "iframe"
            | "img"
            | "input"
            | "ins"
            | "kbd"
            | "label"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "mark"
            | "meta"
            | "meter"
            | "nav"
            | "noscript"
            | "ol"
            | "optgroup"
            | "option"
            | "output"
            | "p"
            | "picture"
            | "pre"
            | "progress"
            | "q"
            | "rp"
            | "rt"
            | "ruby"
            | "s"
            | "samp"
            | "script"
            | "section"
            | "select"
            | "small"
            | "source"
            | "span"
            | "strike"
            | "strong"
            | "style"
            | "sub"
            | "summary"
            | "sup"
            | "svg"
            | "table"
            | "tbody"
            | "td"
            | "template"
            | "textarea"
            | "tfoot"
            | "th"
            | "thead"
            | "time"
            | "title"
            | "tr"
            | "tt"
            | "u"
            | "ul"
            | "var"
            | "video"
            | "wbr"
    )
}

fn classify_prose_html(raw: &str) -> ProseHtmlKind<'_> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ProseHtmlKind::Drop;
    }
    if trimmed.starts_with("<!--") || trimmed.starts_with("<!") || trimmed.starts_with("<?") {
        return ProseHtmlKind::Drop;
    }
    if !(trimmed.starts_with('<') && trimmed.ends_with('>')) {
        return ProseHtmlKind::Literal(raw);
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let (is_closing, rest) = if let Some(after) = inner.strip_prefix('/') {
        (true, after.trim_start())
    } else {
        (false, inner)
    };
    let name_end = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    if name_end == 0 || name_end > 16 {
        return ProseHtmlKind::Literal(raw);
    }
    let raw_name = &rest[..name_end];
    if !raw_name.as_bytes()[0].is_ascii_alphabetic() {
        return ProseHtmlKind::Literal(raw);
    }
    let attrs_raw = &rest[name_end..];
    if !attrs_raw.is_empty()
        && !attrs_raw.starts_with(|c: char| c.is_ascii_whitespace() || c == '/')
    {
        return ProseHtmlKind::Literal(raw);
    }
    let self_closing = !is_closing && attrs_raw.trim_end().ends_with('/');
    let mut lower_buf = [0_u8; 16];
    for (dst, &src) in lower_buf.iter_mut().zip(raw_name.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&lower_buf[..name_end]).unwrap_or("");
    if !is_known_inline_html_tag(lower) {
        return ProseHtmlKind::Literal(raw);
    }
    // Preserve uppercase single-letter type parameters like `<S>`, `<B>`, `<I>`, `<P>`, `<U>`, `<A>`, `<Q>`
    // when written without attributes in prose (e.g. `Box<S>`, `Arc<A>`, `Pin<P>`).
    if raw_name.len() == 1
        && raw_name.as_bytes()[0].is_ascii_uppercase()
        && !is_closing
        && !self_closing
        && attrs_raw.trim().is_empty()
    {
        return ProseHtmlKind::Literal(raw);
    }
    match lower {
        "br" if !is_closing => ProseHtmlKind::LineBreak,
        "hr" if !is_closing => ProseHtmlKind::Rule,
        _ => ProseHtmlKind::Drop,
    }
}

fn plain_markdown_inline(text: &str) -> Arc<str> {
    if text.is_empty() {
        return Arc::from("");
    }
    let cache_key = if text.len() <= PROSE_CACHE_MAX_INPUT_BYTES {
        let mut h = Fnv64::new();
        h.write_str(text);
        let k = h.finish();
        if let Some(hit) = PLAIN_MD_CACHE.with(|c| c.borrow().get(k)) {
            return hit;
        }
        Some(k)
    } else {
        None
    };
    let mut plain = String::with_capacity(text.len());
    let mut in_metadata = false;
    for event in MdParser::new_ext(
        text,
        MdOptions::ENABLE_STRIKETHROUGH | MdOptions::ENABLE_TABLES,
    ) {
        match event {
            MdEvent::Start(MdTag::MetadataBlock(_)) => in_metadata = true,
            MdEvent::End(MdTagEnd::MetadataBlock(_)) => in_metadata = false,
            _ if in_metadata => {}
            MdEvent::Text(t)
            | MdEvent::Code(t)
            | MdEvent::InlineMath(t)
            | MdEvent::DisplayMath(t) => plain.push_str(&t),
            MdEvent::InlineHtml(t) | MdEvent::Html(t) => match classify_prose_html(&t) {
                ProseHtmlKind::Literal(lit) => plain.push_str(lit),
                ProseHtmlKind::LineBreak | ProseHtmlKind::Rule => plain.push(' '),
                ProseHtmlKind::Drop => {}
            },
            MdEvent::SoftBreak
            | MdEvent::HardBreak
            | MdEvent::Rule
            | MdEvent::End(
                MdTagEnd::Paragraph
                | MdTagEnd::Heading(_)
                | MdTagEnd::Item
                | MdTagEnd::TableCell
                | MdTagEnd::CodeBlock,
            ) => plain.push(' '),
            _ => {}
        }
    }
    let shared: Arc<str> = Arc::from(plain);
    if let Some(k) = cache_key {
        PLAIN_MD_CACHE.with(|c| c.borrow_mut().insert(k, Arc::clone(&shared)));
    }
    shared
}

fn build_inline_markdown_layout_job(
    text: &str,
    size: f32,
    base_style: ProseBaseStyle,
    base_color: Color32,
    surface_bg: Color32,
    p: theme::Palette,
    dark: bool,
) -> egui::text::LayoutJob {
    let code_bg = if dark { p.plinth } else { p.header };
    let code_fg = p.ink_on(p.accent, code_bg);
    let muted_fg = p.muted_subtle();
    let heading_fg = p.ink_on(base_color, surface_bg);
    let base_break_font = match base_style {
        ProseBaseStyle::EditorialItalic => design::display_italic_font_for(" ", size),
        ProseBaseStyle::Upright => FontId::proportional(size),
    };

    let mut job = egui::text::LayoutJob::default();
    let opts = MdOptions::ENABLE_STRIKETHROUGH | MdOptions::ENABLE_TABLES;
    let mut strong_depth = 0usize;
    let mut emph_depth = 0usize;
    let mut strike_depth = 0usize;
    let mut heading_depth = 0usize;
    let mut quote_depth = 0usize;
    let mut in_code_block = false;
    let mut code_block_buf = String::new();
    let mut in_metadata = false;
    let mut need_break = false;
    let mut list_item_open = false;
    let mut table_cell_idx = 0usize;

    let push_break = |job: &mut egui::text::LayoutJob, text_str: &str| {
        if !job.text.is_empty() && !job.text.ends_with('\n') {
            job.append(
                text_str,
                0.0_f32,
                egui::TextFormat {
                    font_id: base_break_font.clone(),
                    color: base_color,
                    ..Default::default()
                },
            );
        }
    };

    let flush_code_block = |job: &mut egui::text::LayoutJob,
                            buf: &mut String,
                            need_break: &mut bool,
                            list_item_open: bool| {
        let trimmed = buf.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            if *need_break && !list_item_open {
                push_break(job, "\n");
                *need_break = false;
            }
            let normalized: Cow<'_, str> = if trimmed.contains('\r') {
                Cow::Owned(trimmed.replace("\r\n", "\n").replace('\r', "\n"))
            } else {
                Cow::Borrowed(trimmed)
            };
            job.append(
                normalized.as_ref(),
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::monospace((size - 0.9_f32).max(9.5_f32)),
                    color: code_fg,
                    background: code_bg,
                    ..Default::default()
                },
            );
        }
        buf.clear();
    };

    let append_prose_span = |job: &mut egui::text::LayoutJob,
                             slice: &str,
                             need_break: &mut bool,
                             list_item_open: bool,
                             strong_depth: usize,
                             emph_depth: usize,
                             strike_depth: usize,
                             heading_depth: usize,
                             quote_depth: usize| {
        if slice.is_empty() {
            return;
        }
        if *need_break && !list_item_open {
            push_break(job, "\n");
            *need_break = false;
        }
        let is_bold = strong_depth > 0 || heading_depth > 0;
        let is_ital = emph_depth > 0 || quote_depth > 0;
        let (font_id, color) = if is_bold {
            (
                FontId::new(
                    if heading_depth > 0 {
                        size + 0.4_f32
                    } else {
                        size
                    },
                    theme::font_semibold(),
                ),
                if heading_depth > 0 {
                    heading_fg
                } else {
                    base_color
                },
            )
        } else if base_style == ProseBaseStyle::EditorialItalic {
            (
                design::display_italic_font_for(slice, size),
                if quote_depth > 0 {
                    muted_fg
                } else {
                    base_color
                },
            )
        } else if is_ital {
            (
                FontId::new(size, theme::font_italic()),
                if quote_depth > 0 {
                    muted_fg
                } else {
                    base_color
                },
            )
        } else {
            (FontId::proportional(size), base_color)
        };
        job.append(
            slice,
            0.0_f32,
            egui::TextFormat {
                font_id,
                color,
                background: Color32::TRANSPARENT,
                italics: is_bold && (is_ital || base_style == ProseBaseStyle::EditorialItalic),
                strikethrough: if strike_depth > 0 {
                    Stroke::new(1.0_f32, muted_fg)
                } else {
                    Stroke::NONE
                },
                ..Default::default()
            },
        );
    };

    for event in MdParser::new_ext(text, opts) {
        match event {
            MdEvent::Start(MdTag::MetadataBlock(_)) => in_metadata = true,
            MdEvent::End(MdTagEnd::MetadataBlock(_)) => in_metadata = false,
            _ if in_metadata => {}
            MdEvent::Start(MdTag::Strong) => strong_depth += 1,
            MdEvent::End(MdTagEnd::Strong) => strong_depth = strong_depth.saturating_sub(1),
            MdEvent::Start(MdTag::Emphasis) => emph_depth += 1,
            MdEvent::End(MdTagEnd::Emphasis) => emph_depth = emph_depth.saturating_sub(1),
            MdEvent::Start(MdTag::Strikethrough) => strike_depth += 1,
            MdEvent::End(MdTagEnd::Strikethrough) => {
                strike_depth = strike_depth.saturating_sub(1);
            }
            MdEvent::Start(MdTag::Heading { .. }) => {
                if need_break {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                heading_depth += 1;
            }
            MdEvent::End(MdTagEnd::Heading(_)) => {
                heading_depth = heading_depth.saturating_sub(1);
                need_break = true;
            }
            MdEvent::Start(MdTag::BlockQuote(_)) => {
                if need_break {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                quote_depth += 1;
            }
            MdEvent::End(MdTagEnd::BlockQuote(_)) => {
                quote_depth = quote_depth.saturating_sub(1);
                need_break = true;
            }
            MdEvent::Start(MdTag::CodeBlock(_)) => {
                if need_break {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                code_block_buf.clear();
                in_code_block = true;
            }
            MdEvent::End(MdTagEnd::CodeBlock) => {
                flush_code_block(&mut job, &mut code_block_buf, &mut need_break, list_item_open);
                in_code_block = false;
                need_break = true;
            }
            MdEvent::Start(MdTag::Paragraph) if need_break => {
                push_break(&mut job, "\n");
                need_break = false;
            }
            MdEvent::End(MdTagEnd::Paragraph) => {
                need_break = true;
            }
            MdEvent::Start(MdTag::Item) => {
                if need_break || !job.text.is_empty() {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                job.append(
                    "• ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(size, theme::font_medium()),
                        color: muted_fg,
                        ..Default::default()
                    },
                );
                list_item_open = true;
            }
            MdEvent::End(MdTagEnd::Item) => {
                list_item_open = false;
                need_break = true;
            }
            MdEvent::Start(MdTag::TableHead | MdTag::TableRow) => {
                if need_break {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                table_cell_idx = 0;
            }
            MdEvent::Start(MdTag::TableCell) => {
                if table_cell_idx > 0 {
                    job.append(
                        " · ",
                        0.0_f32,
                        egui::TextFormat {
                            font_id: base_break_font.clone(),
                            color: muted_fg,
                            ..Default::default()
                        },
                    );
                }
                table_cell_idx += 1;
            }
            MdEvent::End(MdTagEnd::TableHead | MdTagEnd::TableRow) => {
                need_break = true;
            }
            MdEvent::SoftBreak if !job.text.is_empty() && !job.text.ends_with([' ', '\n']) => {
                job.append(
                    " ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: base_break_font.clone(),
                        color: base_color,
                        ..Default::default()
                    },
                );
            }
            MdEvent::HardBreak | MdEvent::Rule => {
                push_break(&mut job, "\n");
            }
            MdEvent::Code(code) => {
                if need_break && !list_item_open {
                    push_break(&mut job, "\n");
                    need_break = false;
                }
                job.append(
                    &code,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace((size - 0.8_f32).max(9.5_f32)),
                        color: code_fg,
                        background: code_bg,
                        expand_bg: 1.0_f32,
                        ..Default::default()
                    },
                );
            }
            MdEvent::InlineHtml(raw_html) => match classify_prose_html(&raw_html) {
                ProseHtmlKind::Drop => {}
                ProseHtmlKind::LineBreak | ProseHtmlKind::Rule => push_break(&mut job, "\n"),
                ProseHtmlKind::Literal(lit) => append_prose_span(
                    &mut job,
                    lit,
                    &mut need_break,
                    list_item_open,
                    strong_depth,
                    emph_depth,
                    strike_depth,
                    heading_depth,
                    quote_depth,
                ),
            },
            MdEvent::Html(raw_html) => match classify_prose_html(&raw_html) {
                ProseHtmlKind::Drop => {}
                ProseHtmlKind::LineBreak | ProseHtmlKind::Rule => push_break(&mut job, "\n"),
                ProseHtmlKind::Literal(lit) => {
                    let clean = lit.trim_end_matches(['\r', '\n']);
                    append_prose_span(
                        &mut job,
                        clean,
                        &mut need_break,
                        list_item_open,
                        strong_depth,
                        emph_depth,
                        strike_depth,
                        heading_depth,
                        quote_depth,
                    );
                    if lit.ends_with('\n') {
                        need_break = true;
                    }
                }
            },
            MdEvent::Text(chunk) => {
                if in_code_block {
                    code_block_buf.push_str(&chunk);
                    continue;
                }
                append_prose_span(
                    &mut job,
                    chunk.as_ref(),
                    &mut need_break,
                    list_item_open,
                    strong_depth,
                    emph_depth,
                    strike_depth,
                    heading_depth,
                    quote_depth,
                );
            }
            _ => {}
        }
    }

    if in_code_block && !code_block_buf.is_empty() {
        flush_code_block(&mut job, &mut code_block_buf, &mut need_break, list_item_open);
    }

    job
}

/// Lightweight inline Markdown → `Arc<LayoutJob>` renderer for compact editorial prose
/// panes (Mind Cards, live streaming drafts, Flow payload capsules). Preserves
/// Studio semibold/italic emphasis, monospace inline code spans, bullets, and
/// crisp paragraph breaks without oversized heading margins or raw `**`/`#` leaks.
pub(super) fn inline_markdown_layout_job(
    text: &str,
    size: f32,
    base_color: Color32,
    surface_bg: Color32,
    p: theme::Palette,
    dark: bool,
) -> Arc<egui::text::LayoutJob> {
    let code_bg = if dark { p.plinth } else { p.header };
    let code_fg = p.ink_on(p.accent, code_bg);
    let muted_fg = p.muted_subtle();
    let heading_fg = p.ink_on(base_color, surface_bg);

    let cache_key = if text.len() <= PROSE_CACHE_MAX_INPUT_BYTES {
        let mut h = Fnv64::new();
        h.write_str(text);
        h.write_u32(size.to_bits());
        h.write_u8(u8::from(dark));
        h.write_color(base_color);
        h.write_color(surface_bg);
        h.write_color(code_bg);
        h.write_color(code_fg);
        h.write_color(muted_fg);
        h.write_color(heading_fg);
        let k = h.finish();
        if let Some(hit) = INLINE_MD_JOB_CACHE.with(|c| c.borrow().get(k)) {
            return hit;
        }
        Some(k)
    } else {
        None
    };

    let job = build_inline_markdown_layout_job(
        text,
        size,
        ProseBaseStyle::Upright,
        base_color,
        surface_bg,
        p,
        dark,
    );
    let shared = Arc::new(job);
    if let Some(k) = cache_key {
        INLINE_MD_JOB_CACHE.with(|c| c.borrow_mut().insert(k, Arc::clone(&shared)));
    }
    shared
}

#[allow(clippy::too_many_arguments)]
fn inline_markdown_galley_content_key(
    text: &str,
    size: f32,
    wrap_w_bucket: u32,
    base_style: ProseBaseStyle,
    epoch: u64,
    atlas_size: [usize; 2],
    base_color: Color32,
    surface_bg: Color32,
    p: theme::Palette,
    dark: bool,
) -> u64 {
    let code_bg = if dark { p.plinth } else { p.header };
    let code_fg = p.ink_on(p.accent, code_bg);
    let muted_fg = p.muted_subtle();
    let heading_fg = p.ink_on(base_color, surface_bg);
    let mut h = Fnv64::new();
    h.write_str(text);
    h.write_u32(size.to_bits());
    h.write_u32(wrap_w_bucket);
    h.write_u8(base_style as u8);
    h.write_u64(epoch);
    h.write_u64(atlas_size[0] as u64);
    h.write_u64(atlas_size[1] as u64);
    h.write_color(base_color);
    h.write_color(surface_bg);
    h.write_color(code_bg);
    h.write_color(code_fg);
    h.write_color(muted_fg);
    h.write_color(heading_fg);
    h.finish()
}

/// Cached wrapped `Arc<egui::Galley>` keyed by text, style, width bucket,
/// `theme::galley_epoch`, and font atlas size — byte-budgeted LRU (max 24 entries /
/// 3 MiB) so zero `LayoutJob` clones and zero re-shaping occur across 30 Hz frames.
#[allow(clippy::too_many_arguments)]
pub(in crate::desktop::neural::stage) fn inline_markdown_galley(
    ui: &Ui,
    text: &str,
    size: f32,
    base_style: ProseBaseStyle,
    base_color: Color32,
    surface_bg: Color32,
    wrap_w: f32,
    p: theme::Palette,
    dark: bool,
) -> Arc<egui::Galley> {
    let bucketed_w = wrap_w.max(1.0_f32).floor();
    let wrap_w_bucket = bucketed_w as u32;
    let epoch = theme::galley_epoch(ui.ctx());
    let atlas_size = ui.ctx().fonts_mut(|f| f.font_image_size());
    sync_galley_cache_env(epoch, atlas_size);

    let cache_key = if text.len() <= INLINE_MD_GALLEY_MAX_INPUT_BYTES {
        let k = inline_markdown_galley_content_key(
            text,
            size,
            wrap_w_bucket,
            base_style,
            epoch,
            atlas_size,
            base_color,
            surface_bg,
            p,
            dark,
        );
        if let Some(hit) = INLINE_MD_GALLEY_CACHE.with(|c| c.borrow_mut().get(k)) {
            return hit;
        }
        Some(k)
    } else {
        None
    };

    let mut job = build_inline_markdown_layout_job(
        text, size, base_style, base_color, surface_bg, p, dark,
    );
    job.wrap.max_width = bucketed_w;
    job.halign = Align::LEFT;
    let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
    if let Some(k) = cache_key {
        INLINE_MD_GALLEY_CACHE.with(|c| c.borrow_mut().insert(k, Arc::clone(&galley)));
    }
    galley
}

/// Per-slot streaming galley cache (`STREAMING_GALLEY_SLOT_CACHE`, cap 24 slots):
/// active streaming prose overwrites its single persona/channel slot on every chunk
/// instead of accumulating historical chunk snapshots in `INLINE_MD_GALLEY_CACHE`.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_markdown_galley_for_slot(
    ui: &Ui,
    slot_id_hash: u64,
    text: &str,
    size: f32,
    base_style: ProseBaseStyle,
    base_color: Color32,
    surface_bg: Color32,
    wrap_w: f32,
    p: theme::Palette,
    dark: bool,
) -> Arc<egui::Galley> {
    let bucketed_w = wrap_w.max(1.0_f32).floor();
    let wrap_w_bucket = bucketed_w as u32;
    let epoch = theme::galley_epoch(ui.ctx());
    let atlas_size = ui.ctx().fonts_mut(|f| f.font_image_size());
    sync_galley_cache_env(epoch, atlas_size);

    let content_key = inline_markdown_galley_content_key(
        text,
        size,
        wrap_w_bucket,
        base_style,
        epoch,
        atlas_size,
        base_color,
        surface_bg,
        p,
        dark,
    );
    if let Some(hit) =
        STREAMING_GALLEY_SLOT_CACHE.with(|c| c.borrow_mut().get(slot_id_hash, content_key))
    {
        return hit;
    }

    let mut job = build_inline_markdown_layout_job(
        text, size, base_style, base_color, surface_bg, p, dark,
    );
    job.wrap.max_width = bucketed_w;
    job.halign = Align::LEFT;
    let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
    STREAMING_GALLEY_SLOT_CACHE
        .with(|c| c.borrow_mut().insert(slot_id_hash, content_key, Arc::clone(&galley)));
    galley
}

fn paint_streaming_galley_with_caret(
    ui: &mut Ui,
    galley: Arc<egui::Galley>,
    size: f32,
    caret_color: Color32,
    text_w: f32,
    caret_w: f32,
    caret_gap: f32,
) -> egui::Response {
    let resp = ui.add(egui::Label::new(Arc::clone(&galley)).selectable(true));
    let galley_pos = resp.rect.left_top();
    let caret_rect = if let Some(last_row) = galley.rows.last() {
        let row_r = last_row.rect().translate(galley_pos.to_vec2());
        let caret_h = (row_r.height() * 0.78_f32).clamp(9.0_f32, size.max(10.0_f32));
        let cx = (row_r.right() + caret_gap).min(galley_pos.x + text_w - caret_w);
        let cy = row_r.center().y - caret_h * 0.5_f32;
        Rect::from_min_size(pos2(cx, cy), vec2(caret_w, caret_h))
    } else {
        let caret_h = (size * 0.9_f32).clamp(9.0_f32, 14.0_f32);
        Rect::from_min_size(galley_pos, vec2(caret_w, caret_h))
    };
    if ui.is_rect_visible(caret_rect) {
        ui.painter()
            .rect_filled(caret_rect, CornerRadius::same(1), caret_color);
    }
    resp
}

/// Paint wrapped streaming prose from `INLINE_MD_GALLEY_CACHE` (`WidgetText::Galley`
/// fast path: zero `LayoutJob` clones, full drag-to-select) and paint the pulsing `▍`
/// phosphor caret directly from the cached galley's last-row rect (`O(1)`).
#[allow(dead_code, clippy::too_many_arguments)]
pub(super) fn paint_cached_streaming_prose(
    ui: &mut Ui,
    text: &str,
    size: f32,
    base_style: ProseBaseStyle,
    base_color: Color32,
    surface_bg: Color32,
    caret_color: Color32,
    text_w: f32,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let caret_w = 4.5_f32;
    let caret_gap = 2.5_f32;
    let wrap_w = (text_w - caret_w - caret_gap - 1.0_f32).max(60.0_f32);
    let galley = inline_markdown_galley(
        ui,
        text.trim_end(),
        size,
        base_style,
        base_color,
        surface_bg,
        wrap_w,
        p,
        dark,
    );
    paint_streaming_galley_with_caret(ui, galley, size, caret_color, text_w, caret_w, caret_gap)
}

/// Repair an upstream mid-word char-sliced preview (e.g. `"rather th…"` or `"rather th..."`)
/// back to a clean word boundary while preserving short or sentence-terminated ellipses.
pub(super) fn repair_midword_truncation(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    let Some(stem_raw) = trimmed
        .strip_suffix('…')
        .or_else(|| trimmed.strip_suffix("..."))
    else {
        return Cow::Borrowed(trimmed);
    };
    let stem = stem_raw.trim_end();
    if stem.chars().count() >= 48 && stem.chars().last().is_some_and(char::is_alphanumeric) {
        if let Some((head, _tail)) = stem.rsplit_once(char::is_whitespace) {
            let clean = head.trim_end_matches([
                '…', ',', ';', ':', '.', '—', '–', '-', '(', '[', '"', '\'', ' ',
            ]);
            if !clean.is_empty() {
                return Cow::Owned(format!("{clean}…"));
            }
        }
    }
    Cow::Borrowed(trimmed)
}

#[inline]
fn floor_utf8_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Build a cached wrapped `Arc<egui::Galley>` bounded strictly to at most
/// `max_rows` lines and `max_height` pixels, truncating cleanly on a word
/// boundary with `…` whenever the text exceeds the budget so glyphs are never
/// sliced mid-word or vertically.
///
/// Backed by `FIT_DOCKED_PROSE_CACHE` synchronized with `theme::galley_epoch`
/// and font atlas size; when `definitely_overflows`, hashes only the consumed
/// 4,096-byte prefix so appending streaming chunks never thrashes the cache.
#[allow(clippy::too_many_arguments)]
pub(super) fn fit_docked_prose_galley(
    ui: &Ui,
    raw_text: &str,
    font_size: f32,
    text_color: Color32,
    surface_bg: Color32,
    wrap_w: f32,
    max_rows: usize,
    max_height: f32,
    p: theme::Palette,
    dark: bool,
) -> Arc<egui::Galley> {
    let max_rows = max_rows.max(1);
    let eff_w = wrap_w.max(1.0_f32);
    let wrap_w_bucket = eff_w.floor().max(1.0_f32) as u32;
    let bucketed_w = wrap_w_bucket as f32;
    let max_h_bucket = max_height.max(0.0_f32).floor() as u32;
    let bucketed_max_h = max_h_bucket as f32;
    let epoch = theme::galley_epoch(ui.ctx());
    let atlas_size = ui.ctx().fonts_mut(|f| f.font_image_size());
    sync_galley_cache_env(epoch, atlas_size);

    let code_bg = if dark { p.plinth } else { p.header };
    let code_fg = p.ink_on(p.accent, code_bg);
    let muted_fg = p.muted_subtle();
    let heading_fg = p.ink_on(text_color, surface_bg);

    let trimmed = raw_text.trim();
    let definitely_overflows = max_rows <= 6 && trimmed.len() > 2_400;
    let consumed_overflow_prefix = if definitely_overflows {
        &trimmed[..floor_utf8_char_boundary(trimmed, 4_096)]
    } else {
        ""
    };

    let cache_key = {
        let mut h = Fnv64::new();
        h.write_u8(0); // mode 0: inline markdown prose
        if definitely_overflows {
            h.write_u8(2);
            h.write_str(consumed_overflow_prefix);
        } else if trimmed.len() <= PROSE_CACHE_MAX_INPUT_BYTES {
            h.write_u8(0);
            h.write_str(trimmed);
        } else {
            let bytes = trimmed.as_bytes();
            let head_len = bytes.len().min(4_096);
            let tail_start = bytes.len().saturating_sub(512);
            h.write_u8(1);
            h.write_u64(bytes.len() as u64);
            h.write_bytes(&bytes[..head_len]);
            h.write_bytes(&bytes[tail_start..]);
        }
        h.write_u32(wrap_w_bucket);
        h.write_u64(max_rows as u64);
        h.write_u32(max_h_bucket);
        h.write_u32(font_size.to_bits());
        h.write_u64(epoch);
        h.write_u64(atlas_size[0] as u64);
        h.write_u64(atlas_size[1] as u64);
        h.write_u8(u8::from(dark));
        h.write_color(text_color);
        h.write_color(surface_bg);
        h.write_color(code_bg);
        h.write_color(code_fg);
        h.write_color(muted_fg);
        h.write_color(heading_fg);
        h.finish()
    };
    if let Some(hit) = FIT_DOCKED_PROSE_CACHE.with(|c| c.borrow_mut().get(cache_key)) {
        return hit;
    }

    let full_fit: Option<Arc<egui::Galley>> = if !definitely_overflows {
        let repaired = repair_midword_truncation(trimmed);
        let mut full_job =
            (*inline_markdown_layout_job(&repaired, font_size, text_color, surface_bg, p, dark))
                .clone();
        full_job.wrap.max_width = bucketed_w;
        let full_galley = ui.ctx().fonts_mut(|f| f.layout_job(full_job));
        if full_galley.rows.len() <= max_rows
            && full_galley.size().y <= bucketed_max_h + 0.5_f32
        {
            Some(full_galley)
        } else {
            None
        }
    } else {
        None
    };

    let fitted: Arc<egui::Galley> = if let Some(fit) = full_fit {
        fit
    } else {
        // Strip inline Markdown before word-boundary truncation so we never leave
        // unbalanced emphasis/code markers, then binary-search the longest prefix + "…".
        let excerpt_src: Cow<'_, str> = if definitely_overflows {
            if trimmed.len() <= 4_096 {
                repair_midword_truncation(consumed_overflow_prefix)
            } else {
                Cow::Borrowed(consumed_overflow_prefix)
            }
        } else {
            let repaired = repair_midword_truncation(trimmed);
            if repaired.len() > 4_096 {
                let cut = floor_utf8_char_boundary(&repaired, 4_096);
                match repaired {
                    Cow::Borrowed(b) => Cow::Borrowed(&b[..cut]),
                    Cow::Owned(mut o) => {
                        o.truncate(cut);
                        Cow::Owned(o)
                    }
                }
            } else {
                repaired
            }
        };
        let plain = document::excerpt(excerpt_src.as_ref(), 1024);
        let words: Vec<&str> = plain.split_whitespace().collect();
        let make_plain_job = |text: String, clamp_rows: bool| {
            let mut job = egui::text::LayoutJob::simple(
                text,
                FontId::proportional(font_size),
                text_color,
                bucketed_w,
            );
            if clamp_rows {
                job.wrap.max_rows = max_rows;
            }
            job
        };

        let mut found: Option<Arc<egui::Galley>> = None;
        if words.len() > 1 {
            let mut lo = 1usize;
            let mut hi = words.len();
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let candidate = if mid == words.len() {
                    plain.clone()
                } else {
                    let joined = words[..mid].join(" ");
                    let trimmed_join = joined.trim_end_matches([
                        '…', ',', ';', ':', '.', '—', '–', '-', '(', '[', '"', '\'', ' ',
                    ]);
                    if trimmed_join.is_empty() {
                        format!("{}…", joined.trim_end())
                    } else {
                        format!("{trimmed_join}…")
                    }
                };
                let job = make_plain_job(candidate, false);
                let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
                if galley.rows.len() <= max_rows && galley.size().y <= bucketed_max_h + 0.5_f32 {
                    found = Some(galley);
                    lo = mid + 1;
                } else {
                    hi = mid.saturating_sub(1);
                }
            }
        }

        match found {
            Some(best) => best,
            None => {
                let job = make_plain_job(plain, true);
                ui.ctx().fonts_mut(|f| f.layout_job(job))
            }
        }
    };

    FIT_DOCKED_PROSE_CACHE.with(|c| c.borrow_mut().insert(cache_key, Arc::clone(&fitted)));
    fitted
}

/// Build a cached italic typographic quote `Arc<egui::Galley>` (`“...”`) bounded
/// to `max_height` pixels on word boundaries, backed by `FIT_DOCKED_PROSE_CACHE`
/// so resting Mind Card stance quotes avoid per-frame binary-search font shaping.
#[allow(clippy::too_many_arguments)]
pub(super) fn fit_docked_quote_galley(
    ui: &Ui,
    raw_quote: &str,
    font_size: f32,
    quote_color: Color32,
    wrap_w: f32,
    max_height: f32,
    max_excerpt_chars: usize,
) -> Option<Arc<egui::Galley>> {
    let trimmed = raw_quote.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wrap_w_bucket = wrap_w.max(1.0_f32).floor() as u32;
    let bucketed_w = wrap_w_bucket as f32;
    let max_h_bucket = max_height.max(0.0_f32).floor() as u32;
    let bucketed_max_h = max_h_bucket as f32;
    let epoch = theme::galley_epoch(ui.ctx());
    let atlas_size = ui.ctx().fonts_mut(|f| f.font_image_size());
    sync_galley_cache_env(epoch, atlas_size);

    let prefix = &trimmed[..floor_utf8_char_boundary(trimmed, 4_096)];
    let cache_key = {
        let mut h = Fnv64::new();
        h.write_u8(1); // mode 1: italic quoted stance
        h.write_str(prefix);
        h.write_u32(wrap_w_bucket);
        h.write_u32(max_h_bucket);
        h.write_u64(max_excerpt_chars as u64);
        h.write_u32(font_size.to_bits());
        h.write_u64(epoch);
        h.write_u64(atlas_size[0] as u64);
        h.write_u64(atlas_size[1] as u64);
        h.write_color(quote_color);
        h.finish()
    };
    if let Some(hit) = FIT_DOCKED_PROSE_CACHE.with(|c| c.borrow_mut().get(cache_key)) {
        return Some(hit);
    }

    let clean_quote = document::excerpt(prefix, max_excerpt_chars);
    if clean_quote.is_empty() {
        return None;
    }
    let font_id = FontId::new(font_size, theme::font_italic());
    let shape_quote = |text: String| -> Arc<egui::Galley> {
        let job = egui::text::LayoutJob::simple(text, font_id.clone(), quote_color, bucketed_w);
        ui.ctx().fonts_mut(|f| f.layout_job(job))
    };

    let full_g = shape_quote(format!("“{clean_quote}”"));
    let fitted = if full_g.size().y <= bucketed_max_h + 0.5_f32 {
        full_g
    } else {
        let words: Vec<&str> = clean_quote.split_whitespace().collect();
        let mut best: Option<Arc<egui::Galley>> = None;
        if words.len() > 1 {
            let mut lo = 1usize;
            let mut hi = words.len() - 1;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let joined = words[..mid].join(" ");
                let trimmed_join = joined.trim_end_matches([
                    '…', ',', ';', ':', '.', '—', '–', '-', '(', '[', '"', '\'', ' ',
                ]);
                let cand = if trimmed_join.is_empty() {
                    format!("“{}…”", joined.trim_end())
                } else {
                    format!("“{trimmed_join}…”")
                };
                let g = shape_quote(cand);
                if g.size().y <= bucketed_max_h + 0.5_f32 {
                    best = Some(g);
                    lo = mid + 1;
                } else {
                    hi = mid.saturating_sub(1);
                }
            }
        }
        best.unwrap_or(full_g)
    };

    FIT_DOCKED_PROSE_CACHE.with(|c| c.borrow_mut().insert(cache_key, Arc::clone(&fitted)));
    Some(fitted)
}

// ---------------------------------------------------------------------------
// Shared real-time neural instruments (used by Theater, Canvas, Focus Drawer)
// ---------------------------------------------------------------------------

/// 4-Stage Mind Phase Stepper (`Appraising → Reasoning → Tool → Composing`)
/// with subtle connecting hairlines and a glowing active phase pill.
pub(crate) fn paint_phase_stepper(
    ui: &mut Ui,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    p: theme::Palette,
    dark: bool,
) {
    let Some(active) = MindPhase::from_persona(person) else {
        return;
    };
    let avail_w = ui.available_width().max(120.0_f32);
    let compact = avail_w < 318.0_f32;
    let ultra_compact = avail_w < 216.0_f32;
    let active_idx = Some(active.index());
    let ink = p.ink(hue);
    let breath = if time > 0.0_f64 {
        0.55_f32 + 0.45_f32 * (((time * 3.4_f64).sin() as f32) * 0.5_f32 + 0.5_f32)
    } else {
        0.85_f32
    };

    if ultra_compact {
        let (rect, _) = ui.allocate_exact_size(vec2(avail_w, 19.0_f32), Sense::hover());
        let painter = ui
            .painter()
            .with_clip_rect(ui.clip_rect().intersect(rect.expand(1.0_f32)));
        let cy = rect.center().y;
        let mut x = rect.left() + 4.0_f32;
        for (i, phase) in MindPhase::ALL.iter().enumerate() {
            let is_active = active_idx == Some(i);
            let is_past = active_idx.is_some_and(|a| i < a);
            if i > 0 {
                let line_col = if is_active || is_past {
                    ink.gamma_multiply(0.45_f32)
                } else {
                    p.hairline
                };
                painter.line_segment(
                    [pos2(x, cy), pos2(x + 8.0_f32, cy)],
                    Stroke::new(1.0_f32, line_col),
                );
                x += 8.0_f32;
            }
            if is_active {
                let fill = p.wash(hue);
                let pill_ink = p.ink_on(hue, fill);
                let g = WidgetText::from(
                    design::mono_bold(phase.short_label(), 9.5_f32).color(pill_ink),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let pw = g.size().x + 14.0_f32;
                let ph = 16.0_f32;
                let pr = Rect::from_min_size(pos2(x, cy - ph * 0.5_f32), vec2(pw, ph));
                painter.rect(
                    pr,
                    CornerRadius::same(8),
                    fill,
                    Stroke::new(0.85_f32, p.border_for(hue)),
                    StrokeKind::Inside,
                );
                painter.circle_filled(
                    pos2(pr.left() + 6.5_f32, cy),
                    2.2_f32,
                    pill_ink.gamma_multiply(breath),
                );
                painter.galley(
                    pos2(pr.left() + 11.0_f32, cy - g.size().y * 0.5_f32),
                    g,
                    pill_ink,
                );
                x += pw + 2.0_f32;
            } else {
                let c = pos2(x + 3.0_f32, cy);
                if is_past {
                    painter.circle_filled(c, 2.3_f32, ink.gamma_multiply(0.55_f32));
                } else {
                    painter.circle_stroke(c, 2.3_f32, Stroke::new(0.9_f32, p.muted.gamma_multiply(0.5_f32)));
                }
                x += 7.0_f32;
            }
        }
        return;
    }

    let labels: [&str; 3] = MindPhase::ALL.map(|ph| {
        if compact {
            ph.short_label()
        } else {
            ph.label()
        }
    });
    let font_sz = if compact { 9.5_f32 } else { 10.0_f32 };
    let galleys: Vec<_> = MindPhase::ALL
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let is_active = active_idx == Some(i);
            let rt = if is_active {
                design::mono_bold(labels[i], font_sz)
            } else {
                RichText::new(labels[i]).monospace().size(font_sz)
            };
            WidgetText::from(rt).into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            )
        })
        .collect();

    let node_widths: Vec<f32> = galleys
        .iter()
        .enumerate()
        .map(|(i, g)| {
            if active_idx == Some(i) {
                g.size().x + 18.0_f32
            } else {
                g.size().x + 11.0_f32
            }
        })
        .collect();
    let total_nodes_w: f32 = node_widths.iter().sum();
    let conn_w = ((avail_w - total_nodes_w) / 2.0_f32).clamp(6.0_f32, 26.0_f32);
    let used_w = (total_nodes_w + conn_w * 2.0_f32).min(avail_w);

    let (rect, _) = ui.allocate_exact_size(vec2(used_w, 20.0_f32), Sense::hover());
    let painter = ui
        .painter()
        .with_clip_rect(ui.clip_rect().intersect(rect.expand(1.0_f32)));
    let cy = rect.center().y;
    let mut x = rect.left();

    for (i, galley) in galleys.into_iter().enumerate() {
        let is_active = active_idx == Some(i);
        let is_past = active_idx.is_some_and(|a| i < a);
        let w = node_widths[i];

        if i > 0 {
            let line_col = if is_active || is_past {
                ink.gamma_multiply(if dark { 0.50_f32 } else { 0.44_f32 })
            } else {
                p.hairline
            };
            painter.line_segment(
                [pos2(x + 2.0_f32, cy), pos2(x + conn_w - 2.0_f32, cy)],
                Stroke::new(1.0_f32, line_col),
            );
            x += conn_w;
        }

        let gsz = galley.size();
        if is_active {
            let fill = p.wash(hue);
            let pill_ink = p.ink_on(hue, fill);
            let pr = Rect::from_min_size(pos2(x, cy - 8.5_f32), vec2(w, 17.0_f32));
            painter.rect_filled(pr, CornerRadius::same(8), fill);
            painter.rect_stroke(
                pr,
                CornerRadius::same(8),
                Stroke::new(0.9_f32, p.border_for(hue)),
                StrokeKind::Inside,
            );
            let dc = pos2(pr.left() + 7.0_f32, cy);
            painter.circle_filled(dc, 3.8_f32, pill_ink.gamma_multiply(0.24_f32 * breath));
            painter.circle_filled(dc, 2.2_f32, pill_ink);
            painter.galley(
                pos2(pr.left() + 12.5_f32, cy - gsz.y * 0.5_f32),
                galley,
                pill_ink,
            );
        } else {
            let dc = pos2(x + 3.5_f32, cy);
            let text_col = if is_past {
                p.muted.lerp_to_gamma(ink, 0.35_f32)
            } else {
                p.muted_subtle()
            };
            if is_past {
                painter.circle_filled(dc, 2.3_f32, ink.gamma_multiply(0.60_f32));
            } else {
                painter.circle_stroke(dc, 2.2_f32, Stroke::new(0.85_f32, text_col));
            }
            painter.galley(pos2(x + 9.0_f32, cy - gsz.y * 0.5_f32), galley, text_col);
        }
        x += w;
    }
}

/// Real-Time Neural Cadence Instrument:
/// - When idle with no real flow: renders nothing (zero dead `•─────────•` trough).
/// - When live awaiting TTFT or running a tool (0 bytes/s): renders honest live status
///   (`Awaiting response…` / `Running tool…`) + real elapsed seconds (1 Hz, zero fake wave).
/// - When streaming bytes: renders the real 28-bar byte-throughput sparkline + explicit rate (`1.4 KB/s`).
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn paint_cadence_wave(
    ui: &mut Ui,
    trace: Option<&PersonaStreamTrace>,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    width: f32,
    height: f32,
    p: theme::Palette,
    dark: bool,
) {
    paint_cadence_wave_inner(ui, trace, person, hue, time, width, height, true, p, dark);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_cadence_wave_bars_only(
    ui: &mut Ui,
    trace: Option<&PersonaStreamTrace>,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    width: f32,
    height: f32,
    p: theme::Palette,
    dark: bool,
) {
    paint_cadence_wave_inner(ui, trace, person, hue, time, width, height, false, p, dark);
}

#[allow(clippy::too_many_arguments)]
fn paint_cadence_wave_inner(
    ui: &mut Ui,
    trace: Option<&PersonaStreamTrace>,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    width: f32,
    height: f32,
    show_rate: bool,
    p: theme::Palette,
    dark: bool,
) {
    let has_bps = trace.is_some_and(|t| t.bytes_per_sec > 0.0_f32 && t.bytes_per_sec.is_finite());
    let has_real_flow = trace.is_some_and(|t| t.window_peak() > 0.5_f32) || has_bps;
    if !person.state.is_live() && !has_real_flow {
        return;
    }

    let w = width.max(64.0_f32);
    let h = height.max(14.0_f32);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }

    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    let well_fill = if dark { p.plinth } else { p.field };
    painter.rect(
        rect,
        CornerRadius::same(5),
        well_fill,
        Stroke::new(0.75_f32, p.hairline),
        StrokeKind::Inside,
    );

    let pad_x = if w < 130.0_f32 { 4.5_f32 } else { 6.0_f32 };
    let inner = rect.shrink2(vec2(pad_x, 2.5_f32));
    let cy = inner.center().y;
    let ink = p.ink_on(hue, well_fill);

    if let Some(tr) = trace.filter(|_| has_real_flow) {
        // Reserve explicit rate readout on the right ONLY when `show_rate` is enabled
        // (avoids duplicating the Mind Card Row 1 rate readout).
        let rate_str: Option<String> = if !show_rate {
            None
        } else if tr.bytes_per_sec > 0.0_f32 && tr.bytes_per_sec.is_finite() {
            Some(format_rate(tr.bytes_per_sec.max(1.0_f32)))
        } else if person.stream_bytes > 0 {
            Some(format_bytes(person.stream_bytes))
        } else {
            None
        };
        let rate_gap = if w < 130.0_f32 { 5.0_f32 } else { 7.0_f32 };
        let rate_galley = rate_str.as_deref().and_then(|s| {
            let g = WidgetText::from(design::mono_bold(s, 9.0_f32).color(ink)).into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            );
            (g.size().x.ceil() + rate_gap + 16.0_f32 <= inner.width()).then_some(g)
        });
        let rate_reserve = rate_galley
            .as_ref()
            .map_or(0.0_f32, |g| g.size().x.ceil() + rate_gap);
        let wave_rect = Rect::from_min_max(
            inner.min,
            pos2((inner.right() - rate_reserve).max(inner.left() + 16.0_f32), inner.bottom()),
        );

        // Subtle calibration baseline across center of sparkline zone
        painter.line_segment(
            [pos2(wave_rect.left(), cy), pos2(wave_rect.right(), cy)],
            Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.85_f32)),
        );

        let visible_bars = if wave_rect.width() < 42.0_f32 {
            8usize
        } else if wave_rect.width() < 76.0_f32 {
            14usize
        } else {
            WAVE_SAMPLES
        };
        let samples = tr.samples();
        let tail_start = samples.len().saturating_sub(visible_bars);
        let tail_len = samples.len().saturating_sub(tail_start);
        let norm_peak = tr.window_peak().max(tr.bytes_per_sec).max(140.0_f32);
        let slot_w = wave_rect.width() / visible_bars as f32;
        let bar_w = (slot_w - 1.4_f32).clamp(1.5_f32, 4.0_f32);
        let max_half_h = (wave_rect.height() * 0.5_f32).max(2.0_f32);
        let offset = visible_bars.saturating_sub(tail_len);
        let recently_active = person.state.is_live() && tr.recently_received(time);
        let live_pulse = if recently_active && time > 0.0_f64 {
            0.90_f32 + 0.14_f32 * ((time * 6.0_f64).sin() as f32)
        } else {
            1.0_f32
        };

        for slot in 0..visible_bars {
            let x_center = wave_rect.left() + (slot as f32 + 0.5_f32) * slot_w;
            let val = if slot >= offset {
                samples
                    .get(tail_start + slot.saturating_sub(offset))
                    .copied()
                    .unwrap_or(0.0_f32)
            } else {
                0.0_f32
            };
            let age_t = (slot as f32) / (visible_bars.saturating_sub(1).max(1) as f32);
            if val <= 0.5_f32 {
                let tick_col = p.muted.gamma_multiply(0.16_f32 + 0.12_f32 * age_t);
                painter.rect_filled(
                    Rect::from_center_size(pos2(x_center, cy), vec2(bar_w * 0.7_f32, 1.4_f32)),
                    CornerRadius::same(1),
                    tick_col,
                );
                continue;
            }
            let norm = (val / norm_peak).clamp(0.0_f32, 1.0_f32).powf(0.68_f32);
            let is_tip = slot == visible_bars.saturating_sub(1);
            let boost = if is_tip { live_pulse } else { 1.0_f32 };
            let half_h = (1.6_f32 + (max_half_h - 1.6_f32) * norm * boost).min(max_half_h);
            let alpha = (0.36_f32 + 0.62_f32 * age_t)
                * if person.state.is_live() { 1.0_f32 } else { 0.55_f32 };
            let bar_col = ink.gamma_multiply(alpha);
            let bar_rect = Rect::from_center_size(
                pos2(x_center, cy),
                vec2(bar_w, half_h * 2.0_f32),
            );
            if is_tip && recently_active {
                painter.rect_filled(
                    bar_rect.expand2(vec2(1.5_f32, 1.5_f32)),
                    CornerRadius::same(2),
                    ink.gamma_multiply(0.22_f32),
                );
            }
            painter.rect_filled(bar_rect, CornerRadius::same(2), bar_col);
        }

        if let Some(rg) = rate_galley {
            let rsz = rg.size();
            painter.galley(
                pos2(inner.right() - rsz.x, cy - rsz.y * 0.5_f32),
                rg,
                ink,
            );
        }
    } else if person.state.is_live() {
        // Honest live waiting status + real elapsed seconds (0 bytes/s — zero fake animation).
        let phase = MindPhase::from_persona(person);
        let phase_tone = phase.map_or(hue, |ph| ph.tone(hue, p));
        let phase_ink = p.ink_on(phase_tone, well_fill);
        let status_label = if person.tool_queued {
            "Queued tool…"
        } else if person.state == NowState::Acting
            || person.call_stage == "tool"
            || person.tool.is_some()
        {
            "Running tool…"
        } else {
            "Awaiting response…"
        };

        let now_unix = frame_unix_secs(ui.ctx());
        let elapsed_str = format_elapsed_at(person.call_started_at, now_unix);
        let elapsed_g = elapsed_str.as_deref().map(|el| {
            WidgetText::from(RichText::new(el).monospace().size(9.0_f32).color(phase_ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
        });
        let elapsed_reserve = elapsed_g
            .as_ref()
            .map_or(0.0_f32, |g| g.size().x.ceil() + 6.0_f32);

        let dot_c = pos2(inner.left() + 3.0_f32, cy);
        painter.circle_filled(dot_c, 3.4_f32, phase_ink.gamma_multiply(0.22_f32));
        painter.circle_filled(dot_c, 2.0_f32, phase_ink);

        let text_l = inner.left() + 10.0_f32;
        let text_max_w = (inner.right() - elapsed_reserve - text_l).max(20.0_f32);
        let st_g = WidgetText::from(
            RichText::new(status_label)
                .monospace()
                .size(9.2_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max_w, TextStyle::Small);
        painter.galley(
            pos2(text_l, cy - st_g.size().y * 0.5_f32),
            st_g,
            p.muted,
        );

        if let Some(eg) = elapsed_g {
            let esz = eg.size();
            painter.galley(
                pos2(inner.right() - esz.x, cy - esz.y * 0.5_f32),
                eg,
                phase_ink,
            );
        }
    } else if person.state == NowState::Uncertain {
        let unc_ink = p.ink_on(super::CORAL, well_fill);
        let dot_c = pos2(inner.left() + 3.0_f32, cy);
        painter.circle_filled(dot_c, 3.4_f32, unc_ink.gamma_multiply(0.24_f32));
        painter.circle_filled(dot_c, 2.0_f32, unc_ink);
        let text_l = inner.left() + 10.0_f32;
        let text_max_w = (inner.right() - text_l).max(20.0_f32);
        let st_g = WidgetText::from(
            design::mono_bold("Uncertain outcome", 9.2_f32).color(unc_ink),
        )
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max_w, TextStyle::Small);
        painter.galley(
            pos2(text_l, cy - st_g.size().y * 0.5_f32),
            st_g,
            unc_ink,
        );
    }

    // Lazy hover tooltip explaining exact telemetry (zero allocation unless hovered)
    let stream_bytes = person.stream_bytes;
    let stream_obs = person.stream_observed_at;
    let is_live = person.state.is_live();
    let phase_label = MindPhase::from_persona(person).map(MindPhase::label);
    let bps = trace.map_or(0.0_f32, |t| t.bytes_per_sec);
    resp.on_hover_ui(move |ui| {
        if stream_bytes > 0 || (bps > 0.0_f32 && bps.is_finite()) {
            let rate_str = if bps > 0.0_f32 && bps.is_finite() {
                format!(" · {}", format_rate(bps.max(1.0_f32)))
            } else {
                String::new()
            };
            let obs = stream_obs
                .map(|ts| format!("\nLast byte observed at {} UTC", clock(ts)))
                .unwrap_or_default();
            ui.label(format!(
                "Real-time stream cadence · {} received{rate_str}{obs}",
                format_bytes(stream_bytes)
            ));
        } else if is_live {
            ui.label(format!(
                "{} · awaiting streamed bytes",
                phase_label.unwrap_or("Active")
            ));
        } else {
            ui.label("Stream idle");
        }
    });
}

/// Compact 7-bar live neural cadence sparkline for active Persona cards on the Canvas.
/// Paints real byte-velocity bars when streaming, or a calm honest waiting indicator
/// (zero fake sine-wave oscillation) when active before bytes arrive.
pub(crate) fn paint_micro_cadence_spark(
    ui: &mut Ui,
    trace: Option<&PersonaStreamTrace>,
    person: &PersonaNow,
    hue: Color32,
    _time: f64,
    p: theme::Palette,
    _dark: bool,
) {
    const BARS: usize = 7;
    let (rect, _) = ui.allocate_exact_size(vec2(28.0_f32, 14.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    let cy = rect.center().y;
    let ink = p.ink(hue);
    let slot_w = rect.width() / BARS as f32;
    let bar_w = 2.2_f32;
    let max_half_h = rect.height() * 0.44_f32;

    let has_flow = trace.is_some_and(|t| t.window_peak() > 0.5_f32);
    if let Some(tr) = trace.filter(|_| has_flow) {
        let samples = tr.samples();
        let peak = tr.window_peak().max(140.0_f32);
        let tail_start = samples.len().saturating_sub(BARS);
        let count = samples.len().saturating_sub(tail_start);
        let pad = BARS.saturating_sub(count);
        for i in 0..BARS {
            let x = rect.left() + (i as f32 + 0.5_f32) * slot_w;
            let v = if i >= pad {
                samples
                    .get(tail_start.saturating_add(i.saturating_sub(pad)))
                    .copied()
                    .unwrap_or(0.0_f32)
            } else {
                0.0_f32
            };
            let norm = (v / peak).clamp(0.0_f32, 1.0_f32).powf(0.68_f32);
            let half_h = if v > 0.5_f32 {
                (1.6_f32 + (max_half_h - 1.6_f32) * norm).min(max_half_h)
            } else {
                1.0_f32
            };
            let alpha = if v > 0.5_f32 {
                0.42_f32 + 0.56_f32 * (i as f32 / BARS.saturating_sub(1).max(1) as f32)
            } else {
                0.22_f32
            };
            painter.rect_filled(
                Rect::from_center_size(pos2(x, cy), vec2(bar_w, half_h * 2.0_f32)),
                CornerRadius::same(1),
                ink.gamma_multiply(alpha),
            );
        }
    } else if person.state.is_live() {
        // Honest static awaiting-TTFT / tool indicator (no fake sine-wave animation).
        let phase_tone = MindPhase::from_persona(person).map_or(hue, |ph| ph.tone(hue, p));
        let dot_ink = p.ink(phase_tone);
        painter.line_segment(
            [pos2(rect.left() + 2.0_f32, cy), pos2(rect.right() - 2.0_f32, cy)],
            Stroke::new(0.8_f32, p.hairline),
        );
        let cx = rect.center().x;
        painter.circle_filled(pos2(cx - 7.0_f32, cy), 1.8_f32, dot_ink.gamma_multiply(0.85_f32));
        painter.circle_filled(pos2(cx, cy), 1.6_f32, dot_ink.gamma_multiply(0.45_f32));
        painter.circle_filled(pos2(cx + 7.0_f32, cy), 1.4_f32, dot_ink.gamma_multiply(0.24_f32));
    }
}

/// Recessed reading well for live incoming streaming prose with stick-to-bottom
/// auto-scroll and an inline luminous breathing phosphor caret (`▍`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_streaming_draft_well(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    text: &str,
    truncated: bool,
    hue: Color32,
    time: f64,
    min_height: f32,
    max_height: f32,
    p: theme::Palette,
    dark: bool,
) {
    paint_streaming_draft_well_labeled(
        ui,
        id_salt,
        "Streaming live",
        text,
        truncated,
        hue,
        time,
        min_height,
        max_height,
        p,
        dark,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_streaming_draft_well_labeled(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    header_label: &str,
    text: &str,
    truncated: bool,
    hue: Color32,
    time: f64,
    min_height: f32,
    max_height: f32,
    p: theme::Palette,
    dark: bool,
) {
    let well_fill = if dark { p.plinth } else { p.field };
    let border_col = p
        .border_for(hue)
        .gamma_multiply(if dark { 0.72_f32 } else { 0.65_f32 });
    let caret_col = phosphor_caret_color(hue, time, p);
    let badge_fill = p.wash(hue);
    let badge_ink = p.ink_on(hue, badge_fill);
    let well_stroke_w = 0.85_f32;
    let well_margin = Margin::symmetric(9, 5);
    let frame_pad_x = f32::from(well_margin.left + well_margin.right) + well_stroke_w * 2.0_f32;
    let frame_pad_y = f32::from(well_margin.top + well_margin.bottom) + well_stroke_w * 2.0_f32;
    let outer_w = ui.available_width().max(120.0_f32);
    let inner_w = (outer_w - frame_pad_x).max(100.0_f32);
    let hdr_h = 15.0_f32;
    let hdr_gap = 3.0_f32;
    let chrome_h = frame_pad_y + hdr_h + hdr_gap;
    let line_h = ui
        .ctx()
        .fonts_mut(|f| f.row_height(&FontId::proportional(12.2_f32)))
        .max(14.0_f32);
    let raw_max_scroll_h = (max_height - chrome_h).max(0.0_f32);
    let max_scroll_h = if raw_max_scroll_h >= line_h {
        (raw_max_scroll_h / line_h).floor() * line_h
    } else {
        raw_max_scroll_h
    };
    let min_scroll_h = (min_height - chrome_h).clamp(0.0_f32, max_scroll_h);
    let (voice_hint, clean_body) = sanitize_live_voice_prose(text);
    let eff_header = voice_hint.as_deref().unwrap_or(header_label);
    let display_text = if clean_body.is_empty() {
        text.trim_end()
    } else {
        clean_body.as_ref()
    };

    egui::Frame::new()
        .fill(well_fill)
        .stroke(Stroke::new(well_stroke_w, border_col))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(well_margin)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = hdr_gap;
                ui.allocate_ui_with_layout(
                    vec2(inner_w, hdr_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let breath = 0.45_f32
                            + 0.55_f32 * design::organic_breath(time, 3.2_f64, 0.0_f64);
                        let (dot_r, _) =
                            ui.allocate_exact_size(vec2(7.0_f32, 7.0_f32), Sense::hover());
                        ui.painter().circle_filled(
                            dot_r.center(),
                            3.6_f32,
                            badge_ink.gamma_multiply(0.24_f32 * breath),
                        );
                        ui.painter()
                            .circle_filled(dot_r.center(), 2.1_f32, badge_ink);
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(eff_header, 9.5_f32).color(badge_ink),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        if truncated {
                            ui.label(
                                RichText::new("· Live tail")
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text("Showing the latest 4 KB tail of the live reply draft.");
                        }
                    },
                );

                let text_w = inner_w.max(100.0_f32);
                let caret_w = 4.5_f32;
                let caret_gap = 2.5_f32;
                let wrap_w = (text_w - caret_w - caret_gap - 1.0_f32).max(60.0_f32);
                let salt_id = egui::Id::new(id_salt);
                let slot_id_hash = {
                    let mut h = DefaultHasher::new();
                    ui.make_persistent_id(salt_id).hash(&mut h);
                    h.finish()
                };
                let galley = inline_markdown_galley_for_slot(
                    ui,
                    slot_id_hash,
                    display_text.trim_end(),
                    12.2_f32,
                    ProseBaseStyle::Upright,
                    p.text,
                    well_fill,
                    wrap_w,
                    p,
                    dark,
                );
                let content_h = galley.size().y;
                let follow_id = ui.make_persistent_id(salt_id).with("streaming-draft-follow");
                let following_live = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(follow_id))
                    .unwrap_or(true);
                let target_offset = (content_h - max_scroll_h).max(0.0_f32);
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt(salt_id)
                    .min_scrolled_height(min_scroll_h)
                    .max_height(max_scroll_h)
                    .auto_shrink([false, min_scroll_h <= 0.5_f32]);
                if following_live && target_offset > 0.0_f32 {
                    scroll = scroll.vertical_scroll_offset(target_offset);
                }
                let scroll_out = scroll.show(ui, |ui| {
                    ui.set_width(text_w);
                    paint_streaming_galley_with_caret(
                        ui,
                        galley,
                        12.2_f32,
                        caret_col,
                        text_w,
                        caret_w,
                        caret_gap,
                    );
                });
                let actual_max =
                    (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
                let at_bottom = actual_max <= 0.5_f32
                    || scroll_out.state.offset.y
                        >= actual_max - 2.0_f32.min(actual_max * 0.5_f32);
                ui.ctx().data_mut(|d| d.insert_temp(follow_id, at_bottom));
                if scroll_out.state.offset.y > 1.0_f32 {
                    paint_top_scroll_fade(ui, scroll_out.inner_rect, well_fill, 18.0_f32);
                }
            });
        });
}

/// Crisp 1-line live streaming snippet pill with inline blinking phosphor caret (`▍`)
/// for active Persona cards on the Living Stage Canvas. Fits strictly on whitespace
/// word boundaries so left-clipped `...eritas's` and right-clipped `...dail ▍` never occur.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn paint_live_snippet_line(
    ui: &mut Ui,
    text: &str,
    hue: Color32,
    time: f64,
    max_w: f32,
    p: theme::Palette,
    dark: bool,
) {
    let w = max_w.max(60.0_f32);
    let well_fill = if dark {
        p.plinth.lerp_to_gamma(hue, 0.05_f32)
    } else {
        p.field.lerp_to_gamma(hue, 0.04_f32)
    };
    let border = p.border_for(hue).gamma_multiply(0.65_f32);
    let caret_col = phosphor_caret_color(hue, time, p);
    let pad_x = 6.5_f32;
    let caret_w = 4.2_f32;
    let caret_gap = 2.5_f32;
    let avail_text_w = (w - pad_x * 2.0_f32 - caret_w - caret_gap).max(24.0_f32);
    let char_budget = ((avail_text_w / 5.4_f32).ceil() as usize).clamp(24, 140);
    let tail_snippet = live_tail_one_line(text, char_budget);

    let (rect, _) = ui.allocate_exact_size(vec2(w, 22.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect(
        rect,
        CornerRadius::same(5),
        well_fill,
        Stroke::new(0.75_f32, border),
        StrokeKind::Inside,
    );

    let font = FontId::proportional(11.5_f32);
    let had_leading_ellipsis = tail_snippet.starts_with('…');
    let raw_words: Vec<&str> = tail_snippet
        .trim_start_matches('…')
        .split_whitespace()
        .collect();
    let mut fitted_galley: Option<Arc<egui::Galley>> = None;
    for skip in 0..raw_words.len() {
        let candidate = if had_leading_ellipsis || skip > 0 {
            format!("… {}", raw_words[skip..].join(" "))
        } else {
            raw_words[skip..].join(" ")
        };
        let g = painter.layout_no_wrap(candidate, font.clone(), p.text);
        if g.size().x <= avail_text_w + 0.5_f32 {
            fitted_galley = Some(g);
            break;
        }
    }
    let galley = fitted_galley.unwrap_or_else(|| {
        let fallback = raw_words.last().copied().unwrap_or(tail_snippet.as_str());
        WidgetText::from(RichText::new(fallback).size(11.5_f32).color(p.text)).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            avail_text_w,
            TextStyle::Body,
        )
    });
    let gsz = galley.size();
    let text_x = rect.left() + pad_x;
    let cy = rect.center().y;
    painter.galley(pos2(text_x, cy - gsz.y * 0.5_f32), galley, p.text);

    let caret_h = (gsz.y * 0.76_f32).clamp(9.0_f32, 12.5_f32);
    let caret_x = (text_x + gsz.x.min(avail_text_w) + caret_gap).min(rect.right() - pad_x - caret_w);
    painter.rect_filled(
        Rect::from_min_size(pos2(caret_x, cy - caret_h * 0.5_f32), vec2(caret_w, caret_h)),
        CornerRadius::same(1),
        caret_col,
    );
}

pub(super) fn live_tail_one_line(text: &str, max_chars: usize) -> String {
    let (voice_hint, clean_body) = sanitize_live_voice_prose(text);
    let effective = if clean_body.is_empty() {
        match voice_hint {
            Some(h) => return h.into_owned(),
            None => text.trim_end(),
        }
    } else {
        clean_body.as_ref()
    };
    let trimmed = effective.trim_end();
    let tail_bytes = max_chars.saturating_mul(6).max(512);
    let (tail, sliced_prefix) = if trimmed.len() > tail_bytes {
        let mut start = trimmed.len().saturating_sub(tail_bytes);
        while start < trimmed.len() && !trimmed.is_char_boundary(start) {
            start = start.saturating_add(1);
        }
        (&trimmed[start..], true)
    } else {
        (trimmed, false)
    };
    let cleaned = plain_markdown_inline(tail);
    let mut flat = String::with_capacity(
        cleaned
            .len()
            .min(max_chars.saturating_mul(4).saturating_add(16)),
    );
    let mut prev_ws = false;
    for ch in cleaned.chars() {
        if ch.is_whitespace() {
            if !flat.is_empty() && !prev_ws {
                flat.push(' ');
                prev_ws = true;
            }
        } else {
            flat.push(ch);
            prev_ws = false;
        }
    }
    let flat = flat.trim();
    let words: Vec<&str> = flat.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    // When `sliced_prefix` cut through the very first word, drop `words[0]` if more words exist.
    let usable: &[&str] = if sliced_prefix && words.len() > 1 {
        &words[1..]
    } else {
        &words[..]
    };
    let mut kept_rev: Vec<&str> = Vec::with_capacity(usable.len());
    let mut char_len = 0usize;
    let budget = max_chars.saturating_sub(2).max(8);
    for &w in usable.iter().rev() {
        let wlen = w.chars().count();
        let extra = if kept_rev.is_empty() { wlen } else { wlen + 1 };
        if !kept_rev.is_empty() && char_len + extra > budget {
            break;
        }
        kept_rev.push(w);
        char_len += extra;
        if char_len >= budget {
            break;
        }
    }
    kept_rev.reverse();
    let dropped_prefix = sliced_prefix || kept_rev.len() < usable.len();
    let joined = kept_rev.join(" ");
    if dropped_prefix {
        format!("…{joined}")
    } else {
        joined
    }
}

/// Active tool chip + chronological micro execution trail (`a › b › c`).
pub(crate) fn paint_tool_trail(
    ui: &mut Ui,
    active_tool: Option<&str>,
    recent_tools: &[String],
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let active = active_tool.map(str::trim).filter(|t| !t.is_empty());
    if active.is_none() && recent_tools.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
        if let Some(tool) = active {
            let fill = widgets::dual_wash(p, dark, tone);
            let ink = p.ink_on(tone, fill);
            let label = format!("Running {}", clip(tool, 30));
            let g = WidgetText::from(design::mono_bold(label, 9.5_f32))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let sz = g.size();
            let (r, _) = ui.allocate_exact_size(vec2(sz.x + 12.0_f32, 16.0_f32), Sense::hover());
            ui.painter().rect(
                r,
                CornerRadius::same(7),
                fill,
                Stroke::new(0.75_f32, p.border_for(tone)),
                StrokeKind::Inside,
            );
            ui.painter().galley(
                pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
                g,
                ink,
            );
        }
        if !recent_tools.is_empty() {
            let trail = recent_tools.join(" › ");
            ui.add(
                egui::Label::new(
                    RichText::new(&trail)
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted),
                )
                .truncate()
                .selectable(false),
            )
            .on_hover_ui(|ui| {
                ui.label(format!("Recent tools: {trail}"));
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_galley_bytes_retains_25kb_streaming_draft_in_slot_cache() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = theme::Palette::new(true);

        // ~25.5 KB realistic prose draft (must not be silently dropped by StreamingSlotGalleyCache).
        let sentence = "The verification synthesis reconciles three cited runs with **strong** evidence and `zero` regressions. ";
        let draft = sentence.repeat(260);
        assert!(draft.len() >= 25 * 1024);

        let raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1200.0, 800.0))),
            ..Default::default()
        };

        let mut first_galley: Option<Arc<egui::Galley>> = None;
        let mut second_galley: Option<Arc<egui::Galley>> = None;
        let slot_id = 0x51a7_2500_u64;

        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let g1 = inline_markdown_galley_for_slot(
                    ui,
                    slot_id,
                    &draft,
                    12.2_f32,
                    ProseBaseStyle::Upright,
                    p.text,
                    p.panel,
                    360.0_f32,
                    p,
                    true,
                );
                let g2 = inline_markdown_galley_for_slot(
                    ui,
                    slot_id,
                    &draft,
                    12.2_f32,
                    ProseBaseStyle::Upright,
                    p.text,
                    p.panel,
                    360.0_f32,
                    p,
                    true,
                );
                first_galley = Some(g1);
                second_galley = Some(g2);
            });
        });

        let g1 = first_galley.expect("first 25 KB streaming galley built");
        let g2 = second_galley.expect("second 25 KB streaming galley fetched");
        let est = estimate_galley_bytes(&g1);
        assert!(
            est <= INLINE_MD_GALLEY_MAX_BYTES,
            "25 KB streaming draft estimated at {est} bytes exceeded cap {INLINE_MD_GALLEY_MAX_BYTES}"
        );
        assert!(
            Arc::ptr_eq(&g1, &g2),
            "25 KB streaming draft should hit STREAMING_GALLEY_SLOT_CACHE instead of re-shaping"
        );
    }

    #[test]
    fn sanitize_live_voice_prose_borrows_clean_input_zero_alloc() {
        let (hint, body) = sanitize_live_voice_prose("  Clean streaming prose without tags.  ");
        assert!(hint.is_none());
        assert!(matches!(body, Cow::Borrowed("Clean streaming prose without tags.")));

        let (hint, body) =
            sanitize_live_voice_prose("[Turn 4 · inv-1] Thinking: Considering options.");
        assert!(hint.is_none());
        assert!(matches!(body, Cow::Borrowed("Considering options.")));

        let (hint, body) = sanitize_live_voice_prose("Tools: peer.message · Ready to hand off.");
        assert!(matches!(hint, Some(Cow::Borrowed("Messaging peer"))));
        assert!(matches!(body, Cow::Borrowed("Ready to hand off.")));

        let (hint, body) =
            sanitize_live_voice_prose("Tools: peer.respond · DECLINING due to scope.");
        assert!(matches!(hint, Some(Cow::Borrowed("Declining invitation"))));
        assert!(matches!(body, Cow::Borrowed("DECLINING due to scope.")));

        // Embedded `[Turn N]` mid-body strips cleanly via the owned path.
        let (hint, body) = sanitize_live_voice_prose("Alpha [Turn 2 · x] beta");
        assert!(hint.is_none());
        assert!(matches!(body, Cow::Owned(_)));
        assert_eq!(body.as_ref(), "Alpha beta");
    }

    #[test]
    fn inline_markdown_preserves_fenced_code_newlines_and_non_html_generics() {
        let p = theme::Palette::new(true);
        let md = "Use Option<String>, Vec<T>, Box<S>, and <path> with <b>real html</b>:<br>next\n\n```rust\nlet a = 1;\nlet b = 2;\n\nlet c = a + b;\n```\nDone.";
        let job = build_inline_markdown_layout_job(
            md,
            12.0_f32,
            ProseBaseStyle::Upright,
            p.text,
            p.panel,
            p,
            true,
        );
        assert!(
            job.text.contains("Option<String>"),
            "non-HTML generic <String> must be preserved: {:?}",
            job.text
        );
        assert!(
            job.text.contains("Vec<T>") && job.text.contains("Box<S>") && job.text.contains("<path>"),
            "generics and placeholders must be preserved: {:?}",
            job.text
        );
        assert!(
            !job.text.contains("<b>") && !job.text.contains("</b>"),
            "known inline HTML tags should be stripped: {:?}",
            job.text
        );
        assert!(
            job.text.contains("let a = 1;\nlet b = 2;\n\nlet c = a + b;"),
            "fenced code block interior newlines must be preserved: {:?}",
            job.text
        );

        let plain = plain_markdown_inline("Return Result<Vec<Item>, Err> from <endpoint>");
        assert!(
            plain.contains("Result<Vec<Item>, Err>") && plain.contains("<endpoint>"),
            "plain_markdown_inline must preserve non-HTML generics: {plain:?}"
        );
    }

    #[test]
    fn fit_docked_prose_galley_caches_large_prefix_and_invalidates_on_epoch() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let p = theme::Palette::new(true);

        // Include multi-byte UTF-8 glyphs (`—`, `…`) across the 4096-byte excerpt cut boundary.
        let chunk = "Cross-disciplinary audit — verifying bounded prose layout across streaming turns… ";
        let large_a = chunk.repeat(260);
        assert!(large_a.len() > PROSE_CACHE_MAX_INPUT_BYTES);
        let mut large_tail_appended = large_a.clone();
        large_tail_appended.push_str(" streaming-tail-delta");

        // Mutate inside the visible consumed prefix window so both cache key and rendered
        // galley text differ cleanly (egui's own font galley cache deduplicates identical text).
        let mut large_prefix_mutated = large_a.clone();
        if let Some(idx) = large_prefix_mutated[..200].find("audit") {
            large_prefix_mutated.replace_range(idx..idx + 5, "check");
        }

        let raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1200.0, 800.0))),
            ..Default::default()
        };

        let mut g1: Option<Arc<egui::Galley>> = None;
        let mut g2: Option<Arc<egui::Galley>> = None;
        let mut g_tail: Option<Arc<egui::Galley>> = None;
        let mut g_mid: Option<Arc<egui::Galley>> = None;
        let mut g_quote1: Option<Arc<egui::Galley>> = None;
        let mut g_quote2: Option<Arc<egui::Galley>> = None;

        let _ = ctx.run(raw_input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                g1 = Some(fit_docked_prose_galley(
                    ui,
                    &large_a,
                    11.8_f32,
                    p.text,
                    p.panel,
                    280.0_f32,
                    4,
                    64.0_f32,
                    p,
                    true,
                ));
                g2 = Some(fit_docked_prose_galley(
                    ui,
                    &large_a,
                    11.8_f32,
                    p.text,
                    p.panel,
                    280.0_f32,
                    4,
                    64.0_f32,
                    p,
                    true,
                ));
                g_tail = Some(fit_docked_prose_galley(
                    ui,
                    &large_tail_appended,
                    11.8_f32,
                    p.text,
                    p.panel,
                    280.0_f32,
                    4,
                    64.0_f32,
                    p,
                    true,
                ));
                g_mid = Some(fit_docked_prose_galley(
                    ui,
                    &large_prefix_mutated,
                    11.8_f32,
                    p.text,
                    p.panel,
                    280.0_f32,
                    4,
                    64.0_f32,
                    p,
                    true,
                ));

                let quote = "Precision matters more than speed when reviewing distributed verification claims across every milestone.";
                g_quote1 = fit_docked_quote_galley(
                    ui,
                    quote,
                    theme::BODY_TEXT,
                    p.muted,
                    220.0_f32,
                    36.0_f32,
                    220,
                );
                g_quote2 = fit_docked_quote_galley(
                    ui,
                    quote,
                    theme::BODY_TEXT,
                    p.muted,
                    220.0_f32,
                    36.0_f32,
                    220,
                );
            });
        });

        let g1 = g1.expect("first large fit galley computed");
        let g2 = g2.expect("second large fit galley hit cache");
        let g_tail = g_tail.expect("tail-appended fit galley hit prefix cache");
        let g_mid = g_mid.expect("mutated prefix fit galley computed");

        assert!(
            Arc::ptr_eq(&g1, &g2),
            "repeated calls must hit FIT_DOCKED_PROSE_CACHE"
        );
        assert!(
            Arc::ptr_eq(&g1, &g_tail),
            "appending beyond consumed 4,096-byte prefix on definitely_overflows must stay cached"
        );
        assert!(
            !Arc::ptr_eq(&g1, &g_mid),
            "mutating inside the consumed 4,096-byte prefix must produce a distinct galley"
        );
        assert!(g1.size().y <= 64.5_f32);
        assert!(!g1.job.text.is_empty() && g1.job.text.len() <= 1_200);

        let q1 = g_quote1.expect("first docked quote galley built");
        let q2 = g_quote2.expect("second docked quote galley cached");
        assert!(
            Arc::ptr_eq(&q1, &q2),
            "docked stance quote must hit FIT_DOCKED_PROSE_CACHE"
        );
        assert!(q1.job.text.starts_with('“') && q1.job.text.ends_with('”'));
        assert!(q1.size().y <= 36.5_f32);

        // Changing zoom factor bumps `theme::galley_epoch` and invalidates `FIT_DOCKED_PROSE_CACHE`.
        ctx.set_zoom_factor(1.25_f32);
        let mut g_after_zoom: Option<Arc<egui::Galley>> = None;
        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                g_after_zoom = Some(fit_docked_prose_galley(
                    ui,
                    &large_a,
                    11.8_f32,
                    p.text,
                    p.panel,
                    280.0_f32,
                    4,
                    64.0_f32,
                    p,
                    true,
                ));
            });
        });
        let g_after_zoom = g_after_zoom.expect("post-zoom galley built");
        assert!(
            !Arc::ptr_eq(&g1, &g_after_zoom),
            "galley_epoch change must invalidate FIT_DOCKED_PROSE_CACHE"
        );
    }
}
