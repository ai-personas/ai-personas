//! Passive reading view for HTML documents. The desktop never fetches network
//! resources, runs scripts, or instantiates interactive form controls.
use super::{design, document, theme};
use crate::desktop::renderers::{
    chrome_kit::{compact_seg_button, copy_button_with_feedback, neutral_pill, tinted_pill},
    search_kit::count_ci,
    shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Rect, RichText, Stroke, Ui,
};
use scraper::{node::Element, ElementRef, Html, Node};
use std::borrow::Cow;
use std::io::Cursor;
use std::sync::{Arc, Mutex, OnceLock};

const FULL_MAX_BLOCKS: usize = 8_000;
const MAX_RENDERER_BYTES: u64 = 8 * 1024 * 1024;
const READING_PLATE_MAX_W: f32 = 760.0;
const MAX_INLINE_IMAGES: usize = 32;
const MAX_INLINE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INLINE_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_INLINE_IMAGE_SIDE: u32 = 1600;
const MAX_INLINE_SVG_BYTES: usize = 1024 * 1024;

fn is_serif_safe(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_ascii()
            || ('\u{00A0}'..='\u{00FF}').contains(&c)
            || matches!(
                c,
                '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}' | '•' | '…' | '—' | '–'
            )
    })
}

fn normalized_title_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for low in ch.to_lowercase() {
                cur.push(low);
            }
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Returns `true` when an opening `<h1>` substantially duplicates the document `<title>`
/// (exact normalized match, substring containment, or >60% word overlap).
fn titles_substantially_match(title: &str, h1: &str) -> bool {
    let tw = normalized_title_words(title);
    let hw = normalized_title_words(h1);
    if tw.is_empty() || hw.is_empty() {
        return false;
    }
    if tw == hw {
        return true;
    }
    let tj = tw.join(" ");
    let hj = hw.join(" ");
    let min_chars = tj.chars().count().min(hj.chars().count());
    if min_chars >= 2 && (tj.contains(&hj) || hj.contains(&tj)) {
        return true;
    }
    let (shorter, longer) = if tw.len() <= hw.len() {
        (&tw, &hw)
    } else {
        (&hw, &tw)
    };
    let mut remaining = longer.clone();
    let mut overlap = 0_usize;
    for w in shorter {
        if let Some(pos) = remaining.iter().position(|x| x == w) {
            remaining.swap_remove(pos);
            overlap += 1;
        }
    }
    overlap * 100 > shorter.len() * 60
}

fn prefix(s: &str, limit: usize) -> &str {
    let mut end = s.len().min(limit);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct InlineStyle {
    strong: bool,
    emphasis: bool,
    code: bool,
    strike: bool,
    link_href: Option<String>,
}

#[derive(Clone, Debug)]
struct InlineSpan {
    text: String,
    style: InlineStyle,
}

#[derive(Clone, Debug)]
struct HtmlTableCell {
    is_header: bool,
    text: String,
}

#[derive(Clone, Debug)]
struct HtmlTableRow {
    is_header: bool,
    cells: Vec<HtmlTableCell>,
}

#[derive(Clone, Debug, Default)]
struct HtmlTable {
    caption: Option<String>,
    rows: Vec<HtmlTableRow>,
}

struct InlineImage {
    alt: String,
    format_label: &'static str,
    orig_w: u32,
    orig_h: u32,
    needs_paper_backing: bool,
    pixels: Mutex<Option<egui::ColorImage>>,
    texture: OnceLock<egui::TextureHandle>,
}

impl std::fmt::Debug for InlineImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InlineImage")
            .field("alt", &self.alt)
            .field("format_label", &self.format_label)
            .field("orig_w", &self.orig_w)
            .field("orig_h", &self.orig_h)
            .finish()
    }
}

#[derive(Clone, Debug)]
enum Block {
    Title(String),
    Heading {
        level: u8,
        text: String,
        italic: bool,
    },
    Paragraph {
        spans: Vec<InlineSpan>,
    },
    ListItem {
        depth: usize,
        ordered: Option<usize>,
        spans: Vec<InlineSpan>,
    },
    BlockQuote {
        depth: usize,
        spans: Vec<InlineSpan>,
    },
    CodeBlock {
        language: Option<String>,
        text: String,
    },
    Math {
        text: String,
        pretty: String,
        is_tex: bool,
    },
    Table(HtmlTable),
    InlineImage(Arc<InlineImage>),
    ImagePlaceholder {
        alt: String,
        src: Option<String>,
    },
    Rule,
}

impl Block {
    fn plain_text(&self, out: &mut String) {
        match self {
            Self::Title(t) | Self::Heading { text: t, .. } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(t);
            }
            Self::Paragraph { spans } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                for s in spans {
                    out.push_str(&s.text);
                }
            }
            Self::ListItem {
                depth,
                ordered,
                spans,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                for _ in 0..*depth {
                    out.push_str("  ");
                }
                match ordered {
                    Some(n) => out.push_str(&format!("{n}. ")),
                    None => out.push_str("• "),
                }
                for s in spans {
                    out.push_str(&s.text);
                }
            }
            Self::BlockQuote { depth, spans } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                for _ in 0..(*depth).max(1) {
                    out.push_str("> ");
                }
                for s in spans {
                    out.push_str(&s.text);
                }
            }
            Self::CodeBlock { text, .. } | Self::Math { text, .. } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(text);
            }
            Self::Table(table) => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                if let Some(cap) = &table.caption {
                    out.push_str(cap);
                    out.push('\n');
                }
                for (r_idx, row) in table.rows.iter().enumerate() {
                    if r_idx > 0 {
                        out.push('\n');
                    }
                    for (c_idx, cell) in row.cells.iter().enumerate() {
                        if c_idx > 0 {
                            out.push('\t');
                        }
                        out.push_str(&cell.text);
                    }
                }
            }
            Self::InlineImage(img) => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str("[Image");
                if !img.alt.is_empty() {
                    out.push_str(": ");
                    out.push_str(&img.alt);
                } else {
                    out.push_str(": ");
                    out.push_str(img.format_label);
                }
                out.push(']');
            }
            Self::ImagePlaceholder { alt, src } => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str("[Image");
                if !alt.is_empty() {
                    out.push_str(": ");
                    out.push_str(alt);
                } else if let Some(s) = src {
                    out.push_str(": ");
                    out.push_str(s);
                }
                out.push(']');
            }
            Self::Rule => {
                if !out.is_empty() {
                    out.push_str("\n\n---\n");
                }
            }
        }
    }

    fn count_matches(&self, needle_lower: &str) -> usize {
        if needle_lower.is_empty() {
            return 0;
        }
        match self {
            Self::Title(t) | Self::Heading { text: t, .. } => count_ci(t, needle_lower),
            Self::Paragraph { spans }
            | Self::ListItem { spans, .. }
            | Self::BlockQuote { spans, .. } => spans
                .iter()
                .map(|s| count_ci(&s.text, needle_lower))
                .sum(),
            Self::CodeBlock { text, .. } => count_ci(text, needle_lower),
            Self::Math { text, pretty, .. } => {
                let p = count_ci(pretty, needle_lower);
                if p > 0 {
                    p
                } else {
                    count_ci(text, needle_lower)
                }
            }
            Self::Table(t) => {
                let cap = t
                    .caption
                    .as_deref()
                    .map_or(0, |c| count_ci(c, needle_lower));
                let cells: usize = t
                    .rows
                    .iter()
                    .flat_map(|r| r.cells.iter())
                    .map(|c| count_ci(&c.text, needle_lower))
                    .sum();
                cap + cells
            }
            Self::InlineImage(img) => count_ci(&img.alt, needle_lower),
            Self::ImagePlaceholder { alt, src } => {
                count_ci(alt, needle_lower)
                    + src.as_deref().map_or(0, |s| count_ci(s, needle_lower))
            }
            Self::Rule => 0,
        }
    }
}

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

struct ActiveTable {
    table: HtmlTable,
    in_thead: bool,
    in_caption: bool,
    caption_buf: String,
    caption_space: bool,
    in_row: bool,
    cell: Option<(bool, String, bool)>,
}

impl ActiveTable {
    fn new() -> Self {
        Self {
            table: HtmlTable::default(),
            in_thead: false,
            in_caption: false,
            caption_buf: String::new(),
            caption_space: false,
            in_row: false,
            cell: None,
        }
    }

    fn ensure_row(&mut self) {
        if !self.in_row {
            self.table.rows.push(HtmlTableRow {
                is_header: self.in_thead,
                cells: Vec::new(),
            });
            self.in_row = true;
        }
    }

    fn finish_cell(&mut self) {
        if let Some((is_header, text, _)) = self.cell.take() {
            self.ensure_row();
            if let Some(row) = self.table.rows.last_mut() {
                row.cells.push(HtmlTableCell {
                    is_header,
                    text: text.trim().to_owned(),
                });
            }
        }
    }

    fn finish_row(&mut self) {
        self.finish_cell();
        if self.in_row {
            if let Some(row) = self.table.rows.last_mut() {
                if !row.cells.is_empty() && row.cells.iter().all(|c| c.is_header) {
                    row.is_header = true;
                }
            }
            self.in_row = false;
        }
    }

    fn push_text(&mut self, s: &str, max_cell_bytes: usize) {
        if self.in_caption {
            for ch in s.chars() {
                if ch.is_whitespace() {
                    self.caption_space = true;
                } else {
                    if self.caption_space && !self.caption_buf.is_empty() {
                        self.caption_buf.push(' ');
                    }
                    if self.caption_buf.len() < 256 {
                        self.caption_buf.push(ch);
                    }
                    self.caption_space = false;
                }
            }
            return;
        }
        if let Some((_, ref mut buf, ref mut space)) = self.cell {
            for ch in s.chars() {
                if ch.is_whitespace() {
                    *space = true;
                } else {
                    if *space && !buf.is_empty() && !buf.ends_with('\n') {
                        buf.push(' ');
                    }
                    if buf.len() < max_cell_bytes {
                        buf.push(ch);
                    }
                    *space = false;
                }
            }
        }
    }

    fn finish(mut self) -> Option<HtmlTable> {
        self.finish_row();
        let cap = self.caption_buf.trim();
        if !cap.is_empty() {
            self.table.caption = Some(cap.to_owned());
        }
        self.table
            .rows
            .retain(|r| r.cells.iter().any(|c| !c.text.is_empty()));
        if self.table.rows.is_empty() {
            None
        } else {
            Some(self.table)
        }
    }
}

#[derive(Default)]
struct Reader {
    blocks: Vec<Block>,
    // Inline accumulator
    spans: Vec<InlineSpan>,
    pending_space: bool,
    // Formatting context
    heading_level: Option<u8>,
    strong_depth: usize,
    em_depth: usize,
    code_depth: usize,
    strike_depth: usize,
    quote_depth: usize,
    link_stack: Vec<Option<String>>,
    list_stack: Vec<ListKind>,
    pending_list_marker: Option<(usize, Option<usize>)>,
    // Preformatted context
    pre_depth: usize,
    pre_lang: Option<String>,
    pre_buf: String,
    // Table context
    table_depth: usize,
    active_table: Option<ActiveTable>,
    // Budgets
    bytes: usize,
    truncated: bool,
    max_bytes: usize,
    max_blocks: usize,
    // Stats
    table_count: usize,
    link_count: usize,
    image_count: usize,
    decoded_image_count: usize,
    // Precomputed heading outline: `(block_idx, level, text)` for Title + H1..=H3
    headings: Vec<(usize, u8, String)>,
}

impl Reader {
    fn parse_with_limit(source: &str, max_bytes: usize, max_blocks: usize) -> Self {
        let dom = Html::parse_document(source.strip_prefix('\u{feff}').unwrap_or(source));
        let root = dom.root_element();
        let mut out = Self {
            max_bytes,
            max_blocks,
            ..Default::default()
        };
        if let Some(title) = root
            .child_elements()
            .find(|e| e.value().name().eq_ignore_ascii_case("head"))
            .and_then(|head| {
                head.child_elements()
                    .find(|e| e.value().name().eq_ignore_ascii_case("title"))
            })
        {
            let mut raw = String::new();
            for text in title.text() {
                raw.push_str(text);
            }
            let cleaned = normalize_ws(&raw);
            if !cleaned.is_empty() {
                out.push_block(Block::Title(cleaned));
            }
        }
        let Some(body) = root
            .child_elements()
            .find(|e| e.value().name().eq_ignore_ascii_case("body"))
        else {
            return out;
        };
        // Walk the parsed tree iteratively: deeply nested markup never becomes a Rust call stack.
        let mut pending = vec![(*body, false)];
        while let Some((node, closing)) = pending.pop() {
            if out.truncated {
                break;
            }
            match node.value() {
                Node::Text(text) => out.text(text),
                Node::Element(tag) if closing => out.end(tag.name()),
                Node::Element(tag) if !omitted(tag) => {
                    if tag.name().eq_ignore_ascii_case("svg") {
                        if let Some(el) = ElementRef::wrap(node) {
                            out.handle_svg(el);
                        }
                    } else if tag.name().eq_ignore_ascii_case("math") {
                        if let Some(el) = ElementRef::wrap(node) {
                            out.handle_math(el);
                        }
                    } else {
                        out.start(tag);
                        pending.push((node, true));
                        pending.extend(node.children().rev().map(|child| (child, false)));
                    }
                }
                _ => {}
            }
        }
        out.flush_inline();
        if let Some(tbl) = out.active_table.take().and_then(ActiveTable::finish) {
            out.table_count += 1;
            out.push_block(Block::Table(tbl));
        }
        out.headings = out
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, block)| match block {
                Block::Title(t) if !t.trim().is_empty() => Some((idx, 1, t.clone())),
                Block::Heading { level, text, .. } if *level <= 3 && !text.trim().is_empty() => {
                    Some((idx, *level, text.clone()))
                }
                _ => None,
            })
            .collect();
        out
    }

    fn current_style(&self) -> InlineStyle {
        InlineStyle {
            strong: self.strong_depth > 0,
            emphasis: self.em_depth > 0,
            code: self.code_depth > 0,
            strike: self.strike_depth > 0,
            link_href: self.link_stack.last().and_then(Option::as_ref).cloned(),
        }
    }

    fn handle_svg(&mut self, el: ElementRef<'_>) {
        if self.truncated || self.pre_depth > 0 {
            return;
        }
        let alt = el
            .value()
            .attr("aria-label")
            .map(normalize_ws)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                el.descendent_elements()
                    .find(|c| c.value().name().eq_ignore_ascii_case("title"))
                    .map(|t| normalize_ws(&t.text().collect::<String>()))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        if self.table_depth > 0 {
            if !alt.is_empty() {
                if let Some(tbl) = &mut self.active_table {
                    tbl.push_text(&alt, 4096);
                }
            }
            return;
        }
        self.flush_inline();
        self.image_count += 1;
        if self.decoded_image_count >= MAX_INLINE_IMAGES {
            self.push_block(Block::ImagePlaceholder {
                alt,
                src: Some("inline <svg> (preview image cap reached)".to_owned()),
            });
            return;
        }
        let raw_svg = el.html();
        if raw_svg.len() > MAX_INLINE_SVG_BYTES {
            self.push_block(Block::ImagePlaceholder {
                alt,
                src: Some("inline <svg> (exceeds 1 MiB limit)".to_owned()),
            });
            return;
        }
        match decode_svg_bytes(raw_svg.as_bytes(), alt.clone()) {
            Ok(img) => {
                self.decoded_image_count += 1;
                self.push_block(Block::InlineImage(img));
            }
            Err(_) => {
                self.push_block(Block::ImagePlaceholder {
                    alt,
                    src: Some("inline <svg>".to_owned()),
                });
            }
        }
    }

    fn handle_math(&mut self, el: ElementRef<'_>) {
        if self.truncated {
            return;
        }
        let (text, is_tex) = extract_math_content(el);
        if text.is_empty() {
            return;
        }
        if self.pre_depth > 0 {
            self.text(&text);
            return;
        }
        if self.table_depth > 0 {
            if let Some(tbl) = &mut self.active_table {
                tbl.push_text(&text, 4096);
            }
            return;
        }
        self.flush_inline();
        let pretty = if is_tex || text.contains('\\') || text.contains('^') || text.contains('_') {
            tex_to_unicode(&text)
        } else {
            text.clone()
        };
        self.push_block(Block::Math {
            text,
            pretty,
            is_tex,
        });
    }

    fn push_span_char(&mut self, ch: char) {
        let style = self.current_style();
        if let Some(last) = self.spans.last_mut() {
            if last.style == style {
                last.text.push(ch);
                return;
            }
        }
        self.spans.push(InlineSpan {
            text: ch.to_string(),
            style,
        });
    }

    fn text(&mut self, s: &str) {
        if self.truncated {
            return;
        }
        if self.pre_depth > 0 {
            let rem = self
                .max_bytes
                .saturating_sub(self.bytes)
                .saturating_sub(self.pre_buf.len());
            if rem == 0 {
                self.truncated = true;
                return;
            }
            let part = prefix(s, rem);
            self.pre_buf.push_str(part);
            if part.len() < s.len() {
                self.truncated = true;
            }
            return;
        }
        if self.table_depth > 0 {
            if let Some(tbl) = &mut self.active_table {
                let cap = self.max_bytes.saturating_sub(self.bytes).min(4096);
                tbl.push_text(s, cap);
            }
            return;
        }
        for ch in s.chars() {
            if ch.is_whitespace() {
                self.pending_space = true;
            } else {
                if self.pending_space
                    && !self.spans.is_empty()
                    && !self
                        .spans
                        .last()
                        .is_some_and(|sp| sp.text.ends_with('\n') || sp.text.ends_with(' '))
                {
                    self.push_span_char(' ');
                }
                self.push_span_char(ch);
                self.pending_space = false;
            }
        }
    }

    fn push_block(&mut self, block: Block) {
        if self.truncated {
            return;
        }
        if self.blocks.len() >= self.max_blocks {
            self.truncated = true;
            return;
        }
        let block_bytes = match &block {
            Block::Title(t) | Block::Heading { text: t, .. } => t.len(),
            Block::Paragraph { spans }
            | Block::ListItem { spans, .. }
            | Block::BlockQuote { spans, .. } => spans.iter().map(|s| s.text.len()).sum(),
            Block::CodeBlock { text, .. } | Block::Math { text, .. } => text.len(),
            Block::Table(t) => {
                t.caption.as_ref().map_or(0, String::len)
                    + t.rows
                        .iter()
                        .flat_map(|r| r.cells.iter())
                        .map(|c| c.text.len())
                        .sum::<usize>()
            }
            Block::InlineImage(img) => img.alt.len() + 64,
            Block::ImagePlaceholder { alt, src } => {
                alt.len() + src.as_ref().map_or(0, String::len)
            }
            Block::Rule => 4,
        };
        let remaining = self.max_bytes.saturating_sub(self.bytes);
        if block_bytes > remaining && !self.blocks.is_empty() {
            self.truncated = true;
            return;
        }
        self.bytes = self.bytes.saturating_add(block_bytes);
        self.blocks.push(block);
    }

    fn flush_inline(&mut self) {
        self.pending_space = false;
        let spans = std::mem::take(&mut self.spans);
        if spans.is_empty() || spans.iter().all(|s| s.text.trim().is_empty()) {
            return;
        }
        // Trim leading/trailing whitespace cleanly.
        let mut cleaned: Vec<InlineSpan> = Vec::with_capacity(spans.len());
        for mut sp in spans {
            if cleaned.is_empty() {
                let trimmed = sp.text.trim_start();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.len() != sp.text.len() {
                    sp.text = trimmed.to_owned();
                }
            }
            cleaned.push(sp);
        }
        while let Some(last) = cleaned.last_mut() {
            let trimmed = last.text.trim_end();
            if trimmed.is_empty() {
                cleaned.pop();
            } else {
                if trimmed.len() != last.text.len() {
                    last.text = trimmed.to_owned();
                }
                break;
            }
        }
        if cleaned.is_empty() {
            return;
        }

        if let Some(level) = self.heading_level {
            let text: String = cleaned.iter().map(|s| s.text.as_str()).collect();
            let mut non_ws = cleaned
                .iter()
                .filter(|s| !s.text.trim().is_empty())
                .peekable();
            let italic = non_ws.peek().is_some() && non_ws.all(|s| s.style.emphasis);
            // Deduplicate <h1> if it substantially matches <title> near the start of the document.
            if level == 1
                && self.blocks.len() <= 4
                && matches!(
                    self.blocks.first(),
                    Some(Block::Title(t)) if titles_substantially_match(t, &text)
                )
            {
                if let Block::Title(old) = self.blocks.remove(0) {
                    self.bytes = self.bytes.saturating_sub(old.len());
                }
                if !italic {
                    self.push_block(Block::Title(text));
                } else {
                    self.push_block(Block::Heading {
                        level,
                        text,
                        italic,
                    });
                }
                return;
            }
            if level == 1 && self.blocks.is_empty() && !italic {
                self.push_block(Block::Title(text));
            } else {
                self.push_block(Block::Heading {
                    level,
                    text,
                    italic,
                });
            }
            return;
        }

        if let Some((depth, ordered)) = self.pending_list_marker.take() {
            self.push_block(Block::ListItem {
                depth,
                ordered,
                spans: cleaned,
            });
            return;
        }

        if self.quote_depth > 0 {
            self.push_block(Block::BlockQuote {
                depth: self.quote_depth,
                spans: cleaned,
            });
            return;
        }

        self.push_block(Block::Paragraph { spans: cleaned });
    }

    fn start(&mut self, tag: &Element) {
        let name = tag.name().to_ascii_lowercase();
        let name = name.as_str();

        if self.pre_depth > 0 {
            match name {
                "pre" => self.pre_depth += 1,
                "code" if self.pre_lang.is_none() => {
                    self.pre_lang = extract_code_lang(tag);
                }
                "br" => self.pre_buf.push('\n'),
                _ => {}
            }
            return;
        }

        if self.table_depth > 0 {
            match name {
                "table" => {
                    self.table_depth += 1;
                }
                "caption" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.in_caption = true;
                    }
                }
                "thead" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.in_thead = true;
                    }
                }
                "tr" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.finish_row();
                        tbl.ensure_row();
                    }
                }
                "th" | "td" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.finish_cell();
                        let is_header = name == "th" || tbl.in_thead;
                        tbl.cell = Some((is_header, String::new(), false));
                    }
                }
                "br" => {
                    if let Some(tbl) = &mut self.active_table {
                        if let Some((_, ref mut buf, ref mut space)) = tbl.cell {
                            if !buf.is_empty() && !buf.ends_with('\n') {
                                buf.push('\n');
                            }
                            *space = false;
                        }
                    }
                }
                "p" | "div" | "li" | "tr" => {
                    if let Some(tbl) = &mut self.active_table {
                        if let Some((_, ref mut buf, ref mut space)) = tbl.cell {
                            if !buf.is_empty() {
                                *space = true;
                            }
                        }
                    }
                }
                "th" | "td" => {
                    if let Some(tbl) = &mut self.active_table {
                        if let Some((_, ref mut buf, ref mut space)) = tbl.cell {
                            if !buf.is_empty() {
                                buf.push_str(" · ");
                                *space = false;
                            }
                        }
                    }
                }
                "img" => {
                    if let Some(alt) = tag.attr("alt").map(str::trim).filter(|s| !s.is_empty()) {
                        if let Some(tbl) = &mut self.active_table {
                            tbl.push_text(alt, 4096);
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        match name {
            "pre" => {
                self.flush_inline();
                self.pre_depth = 1;
                self.pre_lang = extract_code_lang(tag);
                self.pre_buf.clear();
            }
            "table" => {
                self.flush_inline();
                self.table_depth = 1;
                self.active_table = Some(ActiveTable::new());
            }
            "h1" => {
                self.flush_inline();
                self.heading_level = Some(1);
            }
            "h2" => {
                self.flush_inline();
                self.heading_level = Some(2);
            }
            "h3" => {
                self.flush_inline();
                self.heading_level = Some(3);
            }
            "h4" | "legend" | "caption" => {
                self.flush_inline();
                self.heading_level = Some(4);
            }
            "h5" => {
                self.flush_inline();
                self.heading_level = Some(5);
            }
            "h6" => {
                self.flush_inline();
                self.heading_level = Some(6);
            }
            "blockquote" => {
                self.flush_inline();
                self.quote_depth += 1;
            }
            "ul" => {
                self.flush_inline();
                self.list_stack.push(ListKind::Unordered);
            }
            "ol" => {
                self.flush_inline();
                let start = tag
                    .attr("start")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(1);
                self.list_stack.push(ListKind::Ordered(start));
            }
            "li" => {
                self.flush_inline();
                let depth = self.list_stack.len().saturating_sub(1);
                let ordered = match self.list_stack.last_mut() {
                    Some(ListKind::Ordered(n)) => {
                        let current = *n;
                        *n = n.saturating_add(1);
                        Some(current)
                    }
                    _ => None,
                };
                self.pending_list_marker = Some((depth, ordered));
            }
            "hr" => {
                self.flush_inline();
                self.push_block(Block::Rule);
            }
            "br" => {
                if !self.spans.is_empty() {
                    self.push_span_char('\n');
                    self.pending_space = false;
                }
            }
            "img" => {
                let alt = tag
                    .attr("alt")
                    .map(normalize_ws)
                    .unwrap_or_default();
                let src = tag
                    .attr("src")
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if !alt.is_empty() || src.is_some() {
                    self.flush_inline();
                    self.image_count += 1;
                    if let Some(src_str) = src {
                        let is_data_uri = src_str
                            .get(..5)
                            .is_some_and(|p| p.eq_ignore_ascii_case("data:"));
                        if is_data_uri {
                            if self.decoded_image_count < MAX_INLINE_IMAGES {
                                match decode_data_uri_image(src_str, alt.clone()) {
                                    Some(Ok(img)) => {
                                        self.decoded_image_count += 1;
                                        self.push_block(Block::InlineImage(img));
                                        return;
                                    }
                                    Some(Err(reason)) => {
                                        self.push_block(Block::ImagePlaceholder {
                                            alt,
                                            src: Some(format!("data:image ({reason})")),
                                        });
                                        return;
                                    }
                                    None => {
                                        self.push_block(Block::ImagePlaceholder {
                                            alt,
                                            src: Some(summarize_data_uri(src_str)),
                                        });
                                        return;
                                    }
                                }
                            } else {
                                self.push_block(Block::ImagePlaceholder {
                                    alt,
                                    src: Some("data:image (preview image cap reached)".to_owned()),
                                });
                                return;
                            }
                        }
                    }
                    self.push_block(Block::ImagePlaceholder {
                        alt,
                        src: src.map(str::to_owned),
                    });
                }
            }
            "strong" | "b" => self.strong_depth += 1,
            "em" | "i" | "cite" | "var" | "dfn" => self.em_depth += 1,
            "code" | "kbd" | "samp" | "tt" => self.code_depth += 1,
            "s" | "del" | "strike" => self.strike_depth += 1,
            "a" => {
                let valid_href = tag
                    .attr("href")
                    .map(str::trim)
                    .filter(|h| {
                        let prefix_http = h
                            .get(..7)
                            .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
                        let prefix_https = h
                            .get(..8)
                            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
                        (prefix_http || prefix_https)
                            && !h.bytes().any(|b| b <= 0x20 || b == 0x7F)
                    })
                    .map(str::to_owned);
                if valid_href.is_some() {
                    self.link_count += 1;
                }
                self.link_stack.push(valid_href);
            }
            "input" => {
                let label = if tag.attr("type").is_some_and(|t| {
                    ["button", "submit", "reset"]
                        .iter()
                        .any(|v| t.eq_ignore_ascii_case(v))
                }) {
                    tag.attr("value").or_else(|| tag.attr("aria-label"))
                } else {
                    tag.attr("aria-label").or_else(|| tag.attr("placeholder"))
                };
                if let Some(label) = label {
                    self.pending_space = true;
                    self.text(label);
                    self.pending_space = true;
                }
            }
            "select" | "textarea" => {
                if let Some(label) = tag.attr("aria-label").or_else(|| tag.attr("placeholder")) {
                    self.pending_space = true;
                    self.text(label);
                    self.pending_space = true;
                }
            }
            _ if is_block_boundary(name) => {
                self.flush_inline();
            }
            _ => {}
        }
    }

    fn end(&mut self, raw_name: &str) {
        let name = raw_name.to_ascii_lowercase();
        let name = name.as_str();

        if self.pre_depth > 0 {
            if name == "pre" {
                self.pre_depth -= 1;
                if self.pre_depth == 0 {
                    let language = self.pre_lang.take();
                    let raw = std::mem::take(&mut self.pre_buf);
                    let trimmed = raw
                        .strip_prefix('\n')
                        .unwrap_or(&raw)
                        .trim_end_matches(['\n', '\r'])
                        .to_owned();
                    if !trimmed.is_empty() {
                        self.push_block(Block::CodeBlock {
                            language,
                            text: trimmed,
                        });
                    }
                }
            }
            return;
        }

        if self.table_depth > 0 {
            match name {
                "table" => {
                    self.table_depth -= 1;
                    if self.table_depth == 0 {
                        if let Some(tbl) = self.active_table.take().and_then(ActiveTable::finish) {
                            self.table_count += 1;
                            self.push_block(Block::Table(tbl));
                        }
                    }
                }
                "caption" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.in_caption = false;
                    }
                }
                "thead" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.in_thead = false;
                    }
                }
                "tr" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.finish_row();
                    }
                }
                "th" | "td" if self.table_depth == 1 => {
                    if let Some(tbl) = &mut self.active_table {
                        tbl.finish_cell();
                    }
                }
                _ => {}
            }
            return;
        }

        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "legend" | "caption" => {
                self.flush_inline();
                self.heading_level = None;
            }
            "blockquote" => {
                self.flush_inline();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            "ul" | "ol" => {
                self.flush_inline();
                self.list_stack.pop();
            }
            "li" => {
                self.flush_inline();
                self.pending_list_marker = None;
            }
            "strong" | "b" => self.strong_depth = self.strong_depth.saturating_sub(1),
            "em" | "i" | "cite" | "var" | "dfn" => {
                self.em_depth = self.em_depth.saturating_sub(1)
            }
            "code" | "kbd" | "samp" | "tt" => {
                self.code_depth = self.code_depth.saturating_sub(1)
            }
            "s" | "del" | "strike" => self.strike_depth = self.strike_depth.saturating_sub(1),
            "a" => {
                self.link_stack.pop();
            }
            _ if is_block_boundary(name) => {
                self.flush_inline();
            }
            _ => {}
        }
    }

    fn plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            block.plain_text(&mut out);
        }
        out
    }

    fn total_matches(&self, needle_lower: &str) -> usize {
        if needle_lower.is_empty() {
            return 0;
        }
        self.blocks.iter().map(|b| b.count_matches(needle_lower)).sum()
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_code_lang(tag: &Element) -> Option<String> {
    let class = tag.attr("class")?;
    for token in class.split_whitespace() {
        if let Some(lang) = token
            .strip_prefix("language-")
            .or_else(|| token.strip_prefix("lang-"))
        {
            let cleaned = lang.trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_owned());
            }
        }
    }
    None
}

fn is_block_boundary(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "header"
            | "label"
            | "main"
            | "nav"
            | "option"
            | "p"
            | "section"
            | "summary"
    )
}

fn omitted(tag: &Element) -> bool {
    let name = tag.name();
    matches!(
        name.to_ascii_lowercase().as_str(),
        "head"
            | "style"
            | "script"
            | "template"
            | "noscript"
            | "iframe"
            | "object"
            | "embed"
            | "canvas"
            | "audio"
            | "video"
            | "datalist"
    ) || tag.attr("hidden").is_some()
        || tag
            .attr("aria-hidden")
            .is_some_and(|s| s.eq_ignore_ascii_case("true"))
        || (name.eq_ignore_ascii_case("input")
            && tag
                .attr("type")
                .is_some_and(|s| s.eq_ignore_ascii_case("hidden")))
}

fn ensure_svg_xmlns(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim_start();
    let Some(gt_idx) = trimmed.find('>') else {
        return Cow::Borrowed(trimmed);
    };
    let open_tag = &trimmed[..gt_idx];
    if open_tag.to_ascii_lowercase().contains("xmlns") {
        return Cow::Borrowed(trimmed);
    }
    if open_tag
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("<svg"))
        && trimmed
            .as_bytes()
            .get(4)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
    {
        let mut out = String::with_capacity(trimmed.len() + 36);
        out.push_str(&trimmed[..4]);
        out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
        out.push_str(&trimmed[4..]);
        return Cow::Owned(out);
    }
    Cow::Borrowed(trimmed)
}

/// Inspect rasterized premultiplied RGBA pixels to decide whether an inline `<svg>`
/// has a transparent canvas (needing warm paper backing so dark strokes stay legible
/// in Graphite Dark) versus an opaque background (full-bleed or dark rounded-rect
/// card that should render directly on `p.field` with no white pill frame).
fn svg_needs_paper_backing(rgba: &[u8], w: u32, h: u32) -> bool {
    let total = (w as usize).saturating_mul(h as usize);
    if total == 0 || rgba.len() < total.saturating_mul(4) {
        return false;
    }
    let w_usize = w as usize;
    let alpha_at = |x: u32, y: u32| -> u8 {
        let idx = ((y as usize) * w_usize + (x as usize)) * 4 + 3;
        rgba.get(idx).copied().unwrap_or(255)
    };

    let step_x = (w / 128).max(1);
    let step_y = (h / 128).max(1);
    let mut sampled = 0_usize;
    let mut transparent = 0_usize;
    let mut y = 0_u32;
    while y < h {
        let mut x = 0_u32;
        while x < w {
            sampled += 1;
            if alpha_at(x, y) < 250 {
                transparent += 1;
            }
            x = x.saturating_add(step_x);
        }
        y = y.saturating_add(step_y);
    }

    sampled > 0 && transparent.saturating_mul(100) >= sampled.saturating_mul(8)
}

fn decode_svg_bytes(bytes: &[u8], alt: String) -> Result<Arc<InlineImage>, String> {
    if bytes.len() > MAX_INLINE_IMAGE_BYTES {
        return Err("exceeds 16 MiB limit".into());
    }
    let owned_with_ns: String;
    let render_bytes: &[u8] = if let Ok(s) = std::str::from_utf8(bytes) {
        match ensure_svg_xmlns(s) {
            Cow::Borrowed(b) => b.as_bytes(),
            Cow::Owned(o) => {
                owned_with_ns = o;
                owned_with_ns.as_bytes()
            }
        }
    } else {
        bytes
    };
    let preview = ai_personas::vector_preview::render(render_bytes, 2.0_f32, None)?;
    let pixmap = preview.pixels;
    let (w, h) = (pixmap.width(), pixmap.height());
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_INLINE_IMAGE_PIXELS {
        return Err("exceeds 32 MP limit".into());
    }
    let needs_paper_backing = svg_needs_paper_backing(pixmap.data(), w, h);
    let color_image = egui::ColorImage::from_rgba_premultiplied(
        [w as usize, h as usize],
        pixmap.data(),
    );
    Ok(Arc::new(InlineImage {
        alt,
        format_label: "SVG",
        orig_w: w,
        orig_h: h,
        needs_paper_backing,
        pixels: Mutex::new(Some(color_image)),
        texture: OnceLock::new(),
    }))
}

fn decode_data_uri_image(src: &str, alt: String) -> Option<Result<Arc<InlineImage>, String>> {
    let rest = src
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| &src[5..])?;
    let (meta, payload) = rest.split_once(',')?;
    let mut parts = meta.split(';').map(str::trim);
    let mime = parts.next()?.to_ascii_lowercase();
    if !parts.any(|p| p.eq_ignore_ascii_case("base64")) {
        return None;
    }
    enum DataImgKind {
        Raster(image::ImageFormat, &'static str),
        Svg,
    }
    let kind = match mime.as_str() {
        "image/png" => DataImgKind::Raster(image::ImageFormat::Png, "PNG"),
        "image/jpeg" | "image/jpg" => DataImgKind::Raster(image::ImageFormat::Jpeg, "JPEG"),
        "image/gif" => DataImgKind::Raster(image::ImageFormat::Gif, "GIF"),
        "image/webp" => DataImgKind::Raster(image::ImageFormat::WebP, "WebP"),
        "image/svg+xml" => DataImgKind::Svg,
        _ => return None,
    };
    let result = (|| -> Result<Arc<InlineImage>, String> {
        let cleaned: Vec<u8> = payload
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        if cleaned.is_empty() {
            return Err("empty base64 payload".into());
        }
        if cleaned.len() > MAX_INLINE_IMAGE_BYTES * 2 {
            return Err("exceeds 16 MiB limit".into());
        }
        let decoded = STANDARD
            .decode(&cleaned)
            .map_err(|_| "invalid base64 payload".to_owned())?;
        if decoded.len() > MAX_INLINE_IMAGE_BYTES {
            return Err("exceeds 16 MiB limit".into());
        }
        match kind {
            DataImgKind::Svg => decode_svg_bytes(&decoded, alt),
            DataImgKind::Raster(format, label) => {
                let make_reader = || {
                    let mut r = image::ImageReader::new(Cursor::new(&decoded));
                    r.set_format(format);
                    let mut limits = image::Limits::default();
                    limits.max_image_width = Some(16_384);
                    limits.max_image_height = Some(16_384);
                    limits.max_alloc = Some(256 * 1024 * 1024);
                    r.limits(limits);
                    r
                };
                let (w, h) = make_reader()
                    .into_dimensions()
                    .map_err(|_| "invalid image header".to_owned())?;
                if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_INLINE_IMAGE_PIXELS {
                    return Err(format!("{w} × {h} px exceeds 32 MP limit"));
                }
                let img = make_reader()
                    .decode()
                    .map_err(|_| format!("could not decode {label} image"))?;
                let display = if w.max(h) > MAX_INLINE_IMAGE_SIDE {
                    img.thumbnail(MAX_INLINE_IMAGE_SIDE, MAX_INLINE_IMAGE_SIDE)
                } else {
                    img
                }
                .into_rgba8();
                let has_alpha = display.as_raw().chunks_exact(4).any(|px| px[3] < 250);
                let color_image = egui::ColorImage::from_rgba_unmultiplied(
                    [display.width() as usize, display.height() as usize],
                    display.as_raw(),
                );
                Ok(Arc::new(InlineImage {
                    alt,
                    format_label: label,
                    orig_w: w,
                    orig_h: h,
                    needs_paper_backing: has_alpha,
                    pixels: Mutex::new(Some(color_image)),
                    texture: OnceLock::new(),
                }))
            }
        }
    })();
    Some(result)
}

fn summarize_data_uri(src: &str) -> String {
    if let Some((meta, _)) = src.split_once(',') {
        let short_meta = document::truncate_words(meta.trim(), 48);
        format!("{short_meta},…")
    } else {
        document::truncate_words(src, 48)
    }
}

fn extract_math_content(el: ElementRef<'_>) -> (String, bool) {
    let mut fallback_tex: Option<String> = None;
    for desc in el.descendent_elements() {
        if desc.value().name().eq_ignore_ascii_case("annotation") {
            let enc = desc
                .value()
                .attr("encoding")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let raw: String = desc.text().collect();
            let cleaned = normalize_ws(&raw);
            if cleaned.is_empty() {
                continue;
            }
            if enc == "application/x-tex" {
                return (cleaned, true);
            }
            if enc.contains("tex") && fallback_tex.is_none() {
                fallback_tex = Some(cleaned);
            }
        }
    }
    if let Some(tex) = fallback_tex {
        return (tex, true);
    }
    let mut buf = String::new();
    let mut stack = vec![*el];
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Text(t) => {
                let piece = normalize_ws(t);
                if !piece.is_empty() {
                    if !buf.is_empty() {
                        buf.push(' ');
                    }
                    buf.push_str(&piece);
                }
            }
            Node::Element(tag) => {
                let name = tag.name();
                if name.eq_ignore_ascii_case("annotation")
                    || name.eq_ignore_ascii_case("annotation-xml")
                {
                    continue;
                }
                stack.extend(node.children().rev());
            }
            _ => {}
        }
    }
    (normalize_ws(&buf), false)
}

// ---------------------------------------------------------------------------
// Shared Stage Editorial Rendering Helpers
// ---------------------------------------------------------------------------

fn html_toolbar(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let bar = egui::Frame::new()
        .fill(p.header)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0_f32));
            ui.horizontal_wrapped(add);
        });
    design::specimen_card_chrome(ui.painter(), bar.response.rect, 6.0_f32, None, p, dark);
}

fn paint_heading_underline(ui: &mut Ui, p: theme::Palette) {
    let avail = ui.available_width().max(16.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(avail, 4.0_f32), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, p.hairline),
    );
    let cap_end = (rect.left() + 44.0_f32).min(rect.right());
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(cap_end, y)],
        Stroke::new(1.75_f32, p.accent.gamma_multiply(0.75_f32)),
    );
}

fn paint_rule(ui: &mut Ui, p: theme::Palette) {
    ui.add_space(6.0_f32);
    let avail = ui.available_width().max(20.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(avail, 8.0_f32), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, p.hairline),
    );
    ui.add_space(6.0_f32);
}

struct LinkRange {
    char_start: usize,
    char_end: usize,
    label: String,
    href: String,
}

#[allow(clippy::too_many_arguments)]
fn append_highlighted_tracked(
    job: &mut egui::text::LayoutJob,
    text: &str,
    base_fmt: &egui::TextFormat,
    needle_lower: &str,
    active_local_match: Option<usize>,
    local_cursor: &mut usize,
    p: theme::Palette,
    dark: bool,
) {
    if needle_lower.is_empty() || text.is_empty() {
        job.append(text, 0.0_f32, base_fmt.clone());
        return;
    }
    let hl_bg = p.amber.gamma_multiply(if dark { 0.36_f32 } else { 0.30_f32 });
    let active_bg = p.accent.gamma_multiply(if dark { 0.56_f32 } else { 0.44_f32 });
    let make_hl = |is_active: bool| {
        let bg = if is_active { active_bg } else { hl_bg };
        let mut fmt = base_fmt.clone();
        fmt.background = bg;
        fmt.color = p.ink_on(p.text, bg);
        fmt.expand_bg = 1.5_f32;
        fmt
    };

    let lower = text.to_lowercase();
    let mut cursor = 0_usize;
    let mut lower_cursor = 0_usize;
    // Map byte positions conservatively only when char counts align (always exact for ASCII and
    // nearly all Unicode; falls back to full-span highlight if case-folding shifts byte length).
    if lower.len() != text.len() {
        let hits = lower.matches(needle_lower).count();
        if hits > 0 {
            let is_active = active_local_match
                .is_some_and(|am| am >= *local_cursor && am < *local_cursor + hits);
            *local_cursor += hits;
            job.append(text, 0.0_f32, make_hl(is_active));
        } else {
            job.append(text, 0.0_f32, base_fmt.clone());
        }
        return;
    }
    while let Some(rel) = lower[lower_cursor..].find(needle_lower) {
        let start = lower_cursor + rel;
        let end = start + needle_lower.len();
        let is_active = active_local_match == Some(*local_cursor);
        *local_cursor += 1;
        if text.is_char_boundary(start) && text.is_char_boundary(end) {
            if start > cursor {
                job.append(&text[cursor..start], 0.0_f32, base_fmt.clone());
            }
            job.append(&text[start..end], 0.0_f32, make_hl(is_active));
            cursor = end;
        }
        lower_cursor = end;
        if lower_cursor >= lower.len() {
            break;
        }
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0_f32, base_fmt.clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn build_spans_job(
    spans: &[InlineSpan],
    base_size: f32,
    muted_italics: bool,
    needle_lower: &str,
    active_local_match: Option<usize>,
    p: theme::Palette,
    dark: bool,
) -> (egui::text::LayoutJob, Vec<LinkRange>) {
    let mut job = egui::text::LayoutJob::default();
    let mut links: Vec<LinkRange> = Vec::new();
    let mut char_offset = 0_usize;
    let mut local_cursor = 0_usize;
    let line_height = base_size * 1.44_f32;
    for sp in spans {
        let want_italic = sp.style.emphasis || (muted_italics && !sp.style.code);
        let (font_id, synthetic_italics) = if sp.style.code {
            let code_size = (base_size - 2.0_f32).max(12.0_f32);
            let font_id = if sp.style.strong {
                FontId::new(code_size, theme::font_mono_bold())
            } else {
                FontId::monospace(code_size)
            };
            (font_id, sp.style.emphasis)
        } else if sp.style.strong {
            (FontId::new(base_size, theme::font_semibold()), want_italic)
        } else if want_italic {
            (FontId::new(base_size, theme::font_italic()), false)
        } else {
            (FontId::proportional(base_size), false)
        };
        let is_link = sp.style.link_href.is_some();
        let bg = if sp.style.code {
            if dark {
                p.plinth
            } else {
                p.header
            }
        } else {
            Color32::TRANSPARENT
        };
        let color = if is_link {
            p.ink_on(theme::BLUE, if bg == Color32::TRANSPARENT { p.panel } else { bg })
        } else if sp.style.code {
            p.ink_on(p.accent, bg)
        } else if muted_italics {
            p.text.lerp_to_gamma(p.muted, 0.22_f32)
        } else {
            p.text
        };
        let fmt = egui::TextFormat {
            font_id,
            line_height: if sp.style.code {
                None
            } else {
                Some(line_height)
            },
            valign: if sp.style.code {
                Align::Center
            } else {
                Align::BOTTOM
            },
            color,
            italics: synthetic_italics,
            underline: if is_link {
                Stroke::new(1.0_f32, color.gamma_multiply(0.55_f32))
            } else {
                Stroke::NONE
            },
            strikethrough: if sp.style.strike {
                Stroke::new(1.0_f32, p.muted)
            } else {
                Stroke::NONE
            },
            background: bg,
            expand_bg: if sp.style.code { 2.0_f32 } else { 0.0_f32 },
            ..Default::default()
        };
        let char_start = char_offset;
        let char_len = sp.text.chars().count();
        char_offset += char_len;
        append_highlighted_tracked(
            &mut job,
            &sp.text,
            &fmt,
            needle_lower,
            active_local_match,
            &mut local_cursor,
            p,
            dark,
        );
        if let Some(href) = &sp.style.link_href {
            let trimmed = sp.text.trim();
            if !trimmed.is_empty() && char_len > 0 {
                if let Some(prev) = links.last_mut() {
                    if prev.href == *href && prev.char_end == char_start {
                        prev.char_end = char_offset;
                        if !prev.label.is_empty() {
                            prev.label.push(' ');
                        }
                        prev.label.push_str(trimmed);
                        continue;
                    }
                }
                links.push(LinkRange {
                    char_start,
                    char_end: char_offset,
                    label: trimmed.to_owned(),
                    href: href.clone(),
                });
            }
        }
    }
    (job, links)
}

fn render_rich_spans(
    ui: &mut Ui,
    mut job: egui::text::LayoutJob,
    links: &[LinkRange],
) -> egui::Response {
    if links.is_empty() {
        return ui.add(egui::Label::new(job).wrap().selectable(true));
    }
    job.wrap.max_width = ui.available_width().max(1.0_f32);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let resp = ui.add(egui::Label::new(Arc::clone(&galley)).selectable(true));

    let hovered_link = resp.hover_pos().and_then(|pos| {
        let local = pos - resp.rect.min;
        let cursor = galley.cursor_from_pos(local);
        let glyph_rect = galley.pos_from_cursor(cursor);
        let near_glyph = local.y >= glyph_rect.top() - 4.0_f32
            && local.y <= glyph_rect.bottom() + 4.0_f32
            && (local.x - glyph_rect.center().x).abs() <= 16.0_f32;
        if !near_glyph {
            return None;
        }
        let idx = cursor.index;
        links.iter().find(|l| {
            (idx >= l.char_start && idx < l.char_end)
                || (idx == l.char_end && idx > l.char_start && local.x <= glyph_rect.left() + 1.0_f32)
        })
    });

    let mut resp = resp;
    if let Some(link) = hovered_link {
        let copy_id = resp.id.with(("passive-link-copied", &link.href));
        let now = ui.input(|i| i.time);
        let recently_copied = ui.data(|d| d.get_temp::<f64>(copy_id)).unwrap_or(0.0) > now;
        resp = resp
            .on_hover_cursor(egui::CursorIcon::Copy)
            .on_hover_text(if recently_copied {
                format!("Copied URL ✓\n{}", link.href)
            } else {
                format!(
                    "Passive link (never opened automatically)\n{}\nClick or right-click to copy URL",
                    link.href
                )
            });
        if resp.clicked() {
            ui.ctx().copy_text(link.href.clone());
            ui.data_mut(|d| d.insert_temp(copy_id, now + 1.4_f64));
        }
    }

    // Deduplicated right-click context menu to copy any passive link URL in this block.
    let mut unique: Vec<(&str, &str)> = Vec::new();
    for l in links {
        if !unique.iter().any(|(_, h)| *h == l.href.as_str()) {
            unique.push((l.label.as_str(), l.href.as_str()));
        }
    }
    if !unique.is_empty() {
        resp.context_menu(|ui| {
            if unique.len() == 1 {
                let (_, href) = unique[0];
                if ui.button(format!("Copy URL: {}", compact_href(href))).clicked() {
                    ui.ctx().copy_text(href.to_owned());
                    ui.close();
                }
            } else {
                for &(label, href) in unique.iter().take(12) {
                    let short_lbl = document::truncate_words(label, 24);
                    let short_url = compact_href(href);
                    if ui
                        .button(format!("Copy \"{short_lbl}\" · {short_url}"))
                        .on_hover_text(href)
                        .clicked()
                    {
                        ui.ctx().copy_text(href.to_owned());
                        ui.close();
                    }
                }
                if unique.len() > 1 {
                    ui.separator();
                    if ui.button(format!("Copy all {} URLs", unique.len())).clicked() {
                        let all = unique
                            .iter()
                            .map(|(_, h)| *h)
                            .collect::<Vec<_>>()
                            .join("\n");
                        ui.ctx().copy_text(all);
                        ui.close();
                    }
                }
            }
        });
    }

    resp
}

fn compact_href(href: &str) -> String {
    let trimmed = href.trim();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let stripped = stripped.strip_prefix("www.").unwrap_or(stripped);
    document::truncate_words(stripped, 44)
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    ui: &mut Ui,
    table: &HtmlTable,
    table_id: usize,
    needle_lower: &str,
    active_local_match: Option<usize>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let mut local_cursor = 0_usize;
    let mut active_row_resp: Option<egui::Response> = None;
    let outer = ui.vertical(|ui| {
        let avail = ui.available_width().max(160.0_f32);
        ui.set_width(avail);
        if let Some(cap) = &table.caption {
            let fmt = egui::TextFormat {
                font_id: FontId::new(theme::SMALL_TEXT, theme::font_italic()),
                color: p.muted,
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::default();
            append_highlighted_tracked(
                &mut job,
                cap,
                &fmt,
                needle_lower,
                active_local_match,
                &mut local_cursor,
                p,
                dark,
            );
            ui.add(egui::Label::new(job).wrap().selectable(true));
            ui.add_space(3.0_f32);
        }
        let columns = table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        // Account for plate 1px stroke + 1px inner margin on both sides (4px total).
        let plate_inner_w = (avail - 4.0_f32).max(156.0_f32);
        // Estimate natural column weights from text length (sampled across first 60 rows).
        let mut weights = vec![10.0_f32; columns];
        for row in table.rows.iter().take(60) {
            for (c, cell) in row.cells.iter().enumerate() {
                let chars = cell.text.chars().count().clamp(4, 42) as f32;
                weights[c] = weights[c].max(chars);
            }
        }
        let weight_sum: f32 = weights.iter().sum::<f32>().max(1.0_f32);
        let target_total = plate_inner_w.max((columns as f32) * 86.0_f32);
        let mut col_widths: Vec<f32> = weights
            .iter()
            .map(|w| ((w / weight_sum) * target_total).clamp(74.0_f32, 300.0_f32))
            .collect();
        let sum_w: f32 = col_widths.iter().sum();
        if sum_w < plate_inner_w && sum_w > 0.0_f32 {
            let scale = plate_inner_w / sum_w;
            for w in &mut col_widths {
                *w *= scale;
            }
        }
        let total_w: f32 = col_widths.iter().sum();
        let needs_h_scroll = total_w > plate_inner_w + 0.5_f32;
        let zebra = if dark {
            p.panel.lerp_to_gamma(p.field, 0.52_f32)
        } else {
            p.panel.lerp_to_gamma(p.header, 0.36_f32)
        };
        let row_count = table.rows.len();
        let min_row_h = theme::SMALL_TEXT + 12.0_f32;

        let plate = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(1)
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(plate_inner_w);
                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                    let mut draw_rows = |ui: &mut Ui| {
                        ui.vertical(|ui| {
                            ui.set_width(total_w);
                            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                            for (r_idx, row) in table.rows.iter().enumerate() {
                                let row_cursor_start = local_cursor;
                                let bg_slot = ui.painter().add(egui::Shape::Noop);
                                let row_resp = ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                                    for (c_idx, &col_w) in col_widths.iter().enumerate() {
                                        let cell = row.cells.get(c_idx);
                                        let is_hdr =
                                            row.is_header || cell.is_some_and(|c| c.is_header);
                                        let text = cell.map_or("", |c| c.text.as_str());
                                        let inner_w = (col_w - 16.0_f32).max(24.0_f32);
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(col_w, min_row_h),
                                            egui::Layout::top_down(Align::Min),
                                            |ui| {
                                                ui.set_width(col_w);
                                                ui.set_min_height(min_row_h);
                                                egui::Frame::NONE
                                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                                    .show(ui, |ui| {
                                                        ui.vertical(|ui| {
                                                            ui.set_width(inner_w);
                                                            let fmt = egui::TextFormat {
                                                                font_id: if is_hdr {
                                                                    FontId::new(
                                                                        theme::SMALL_TEXT,
                                                                        theme::font_semibold(),
                                                                    )
                                                                } else {
                                                                    FontId::proportional(
                                                                        theme::SMALL_TEXT,
                                                                    )
                                                                },
                                                                color: p.text,
                                                                ..Default::default()
                                                            };
                                                            let mut job =
                                                                egui::text::LayoutJob::default();
                                                            job.wrap.max_width = inner_w;
                                                            append_highlighted_tracked(
                                                                &mut job,
                                                                text,
                                                                &fmt,
                                                                needle_lower,
                                                                active_local_match,
                                                                &mut local_cursor,
                                                                p,
                                                                dark,
                                                            );
                                                            ui.add(
                                                                egui::Label::new(job)
                                                                    .wrap()
                                                                    .selectable(true),
                                                            );
                                                        });
                                                    });
                                            },
                                        );
                                    }
                                });
                                let row_cursor_end = local_cursor;
                                if !needs_h_scroll
                                    && active_local_match.is_some_and(|am| {
                                        am >= row_cursor_start && am < row_cursor_end
                                    })
                                {
                                    active_row_resp = Some(row_resp.response.clone());
                                }
                                let row_h = row_resp.response.rect.height().max(min_row_h);
                                let row_rect = Rect::from_min_max(
                                    row_resp.response.rect.min,
                                    egui::pos2(
                                        row_resp.response.rect.left() + total_w,
                                        row_resp.response.rect.top() + row_h,
                                    ),
                                );
                                let fill = if row.is_header {
                                    Some(p.header)
                                } else if r_idx % 2 == 1 {
                                    Some(zebra)
                                } else {
                                    None
                                };
                                let is_first = r_idx == 0;
                                let is_last = r_idx + 1 == row_count;
                                let row_radius = CornerRadius {
                                    nw: if is_first { 5 } else { 0 },
                                    ne: if is_first { 5 } else { 0 },
                                    sw: if is_last { 5 } else { 0 },
                                    se: if is_last { 5 } else { 0 },
                                };
                                if let Some(bg) = fill {
                                    ui.painter().set(
                                        bg_slot,
                                        egui::epaint::RectShape::filled(row_rect, row_radius, bg),
                                    );
                                }
                                let mut vx = row_rect.left();
                                for &w in col_widths.iter().take(columns.saturating_sub(1)) {
                                    vx += w;
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(vx, row_rect.top()),
                                            egui::pos2(vx, row_rect.bottom()),
                                        ],
                                        Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32)),
                                    );
                                }
                                if r_idx + 1 < row_count {
                                    let stroke = if row.is_header {
                                        Stroke::new(1.0_f32, p.border)
                                    } else {
                                        Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32))
                                    };
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(row_rect.left(), row_rect.bottom()),
                                            egui::pos2(row_rect.right(), row_rect.bottom()),
                                        ],
                                        stroke,
                                    );
                                }
                            }
                        });
                    };
                    if needs_h_scroll {
                        egui::ScrollArea::horizontal()
                            .id_salt(("html-table", table_id, columns, row_count))
                            .auto_shrink([false, true])
                            .show(ui, &mut draw_rows);
                    } else {
                        draw_rows(ui);
                    }
                });
            });
        design::specimen_card_chrome(ui.painter(), plate.response.rect, 6.0_f32, None, p, dark);
    });
    active_row_resp.unwrap_or(outer.response)
}

fn extract_url_host(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let rest = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        &trimmed[8..]
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else if let Some(after) = trimmed.strip_prefix("//") {
        after
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .find(']')
            .map(|end| &host_port[..=end])
            .unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    (!host.is_empty()).then_some(host)
}

#[allow(clippy::too_many_arguments)]
fn render_image_placeholder(
    ui: &mut Ui,
    alt: &str,
    src: Option<&str>,
    salt: usize,
    idx: usize,
    needle_lower: &str,
    active_local_match: Option<usize>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    enum PlaceholderKind<'a> {
        External { host: &'a str, full_url: &'a str },
        InlineSkipped { detail: &'a str },
        MissingLocal { path: &'a str },
        NoSource,
    }

    let kind = match src.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) if extract_url_host(url).is_some() => PlaceholderKind::External {
            host: extract_url_host(url).unwrap_or(url),
            full_url: url,
        },
        Some(s)
            if (s.len() >= 5 && s[..5].eq_ignore_ascii_case("data:"))
                || s.starts_with("inline <svg>") =>
        {
            PlaceholderKind::InlineSkipped { detail: s }
        }
        Some(path) => PlaceholderKind::MissingLocal { path },
        None => PlaceholderKind::NoSource,
    };

    let (badge_label, badge_tone, detail_text, copy_action, hover_reason) = match kind {
        PlaceholderKind::External { host, full_url } => (
            "EXTERNAL IMAGE BLOCKED",
            p.amber,
            Some(host.to_owned()),
            Some(("Copy URL", full_url, "Copy blocked external image URL")),
            format!("External network image blocked in passive HTML mode:\n{full_url}"),
        ),
        PlaceholderKind::InlineSkipped { detail } => (
            "INLINE IMAGE SKIPPED",
            p.muted,
            Some(document::truncate_words(detail, 56)),
            None,
            format!("Inline image could not be decoded or exceeded preview limits:\n{detail}"),
        ),
        PlaceholderKind::MissingLocal { path } => (
            "MISSING LOCAL ASSET",
            p.blue,
            Some(document::truncate_words(path, 64)),
            Some(("Copy path", path, "Copy missing asset path")),
            format!("Referenced local asset is not embedded in this HTML file:\n{path}"),
        ),
        PlaceholderKind::NoSource => (
            "IMAGE OMITTED",
            p.muted,
            None,
            None,
            "Image element has no displayable source attribute.".to_owned(),
        ),
    };

    let mut local_cursor = 0_usize;
    let frame = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(1.0_f32);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 4.0_f32;
                egui::Sides::new()
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                tinted_pill(ui, badge_label, badge_tone, p);
                                if let Some(detail) = &detail_text {
                                    ui.label(
                                        RichText::new("·")
                                            .size(11.5_f32)
                                            .color(p.muted),
                                    );
                                    let fmt = egui::TextFormat {
                                        font_id: FontId::monospace(11.5_f32),
                                        color: p.ink_on(p.text, p.field),
                                        ..Default::default()
                                    };
                                    let mut job = egui::text::LayoutJob::default();
                                    append_highlighted_tracked(
                                        &mut job,
                                        detail,
                                        &fmt,
                                        needle_lower,
                                        active_local_match,
                                        &mut local_cursor,
                                        p,
                                        dark,
                                    );
                                    ui.add(egui::Label::new(job).truncate())
                                        .on_hover_text(&hover_reason);
                                }
                            });
                        },
                        |ui| {
                            if let Some((btn_label, copy_val, tip)) = copy_action {
                                let copy_id =
                                    ui.id().with(("html-img-copy", salt, idx, copy_val.len()));
                                copy_button_with_feedback(ui, copy_id, btn_label, copy_val, p)
                                    .on_hover_text(tip);
                            }
                        },
                    );
                if !alt.is_empty() {
                    let fmt = egui::TextFormat {
                        font_id: FontId::new(theme::SMALL_TEXT, theme::font_italic()),
                        color: p.muted,
                        ..Default::default()
                    };
                    let mut job = egui::text::LayoutJob::default();
                    append_highlighted_tracked(
                        &mut job,
                        alt,
                        &fmt,
                        needle_lower,
                        active_local_match,
                        &mut local_cursor,
                        p,
                        dark,
                    );
                    ui.add(egui::Label::new(job).wrap().selectable(true));
                }
            });
        });
    frame.response
}

#[allow(clippy::too_many_arguments)]
fn render_inline_image(
    ui: &mut Ui,
    img: &InlineImage,
    salt: usize,
    idx: usize,
    needle_lower: &str,
    active_local_match: Option<usize>,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    // Fast path: lock-free atomic OnceLock read once uploaded to GPU.
    let tex_ref = match img.texture.get() {
        Some(tex) => Some(tex),
        None => {
            let maybe_pixels = img
                .pixels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(pixels) = maybe_pixels {
                let name = format!("html-inline-img-{salt}-{idx}-{}x{}", img.orig_w, img.orig_h);
                let uploaded =
                    ui.ctx()
                        .load_texture(name, pixels, egui::TextureOptions::LINEAR);
                let _ = img.texture.set(uploaded);
            }
            img.texture.get()
        }
    };

    let Some(tex) = tex_ref else {
        return render_image_placeholder(
            ui,
            &img.alt,
            Some(img.format_label),
            salt,
            idx,
            needle_lower,
            active_local_match,
            p,
            dark,
        );
    };

    let nat = tex.size_vec2();
    let max_h = if compact { 320.0_f32 } else { 520.0_f32 };
    let backing = if img.needs_paper_backing {
        Color32::from_rgb(252, 251, 248)
    } else {
        p.field
    };

    ui.vertical(|ui| {
        let avail_w = ui.available_width().max(1.0_f32);
        let max_w = (avail_w - 18.0_f32).clamp(48.0_f32, READING_PLATE_MAX_W);
        let scale = (max_w / nat.x.max(1.0_f32))
            .min(max_h / nat.y.max(1.0_f32))
            .min(1.0_f32);
        let size = (nat * scale).max(egui::vec2(1.0_f32, 1.0_f32));

        egui::Frame::new()
            .fill(backing)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                let img_resp = ui.add(
                    egui::Image::new(tex)
                        .fit_to_exact_size(size)
                        .corner_radius(4.0_f32),
                );
                if !img.alt.is_empty() {
                    img_resp.on_hover_text(&img.alt);
                }
            });
        ui.add_space(2.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            neutral_pill(
                ui,
                &format!("{} · {} × {}", img.format_label, img.orig_w, img.orig_h),
                p,
            );
            if !img.alt.is_empty() {
                let fmt = egui::TextFormat {
                    font_id: FontId::new(theme::SMALL_TEXT, theme::font_italic()),
                    color: p.muted,
                    ..Default::default()
                };
                let mut job = egui::text::LayoutJob::default();
                let mut local_cursor = 0_usize;
                append_highlighted_tracked(
                    &mut job,
                    &img.alt,
                    &fmt,
                    needle_lower,
                    active_local_match,
                    &mut local_cursor,
                    p,
                    dark,
                );
                ui.add(egui::Label::new(job).wrap().selectable(true));
            }
        });
    })
    .response
}

// ---------------------------------------------------------------------------
// Zero-dependency TeX-to-Unicode Mathematical Pretty Formatter
// ---------------------------------------------------------------------------

fn tex_to_unicode(src: &str) -> String {
    let raw = format_tex_inner(src, 0);
    // Normalize runs of ASCII spaces per line while preserving explicit line breaks.
    let mut out = String::with_capacity(raw.len());
    for (line_idx, line) in raw.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let mut prev_space = true;
        for ch in line.chars() {
            if ch == ' ' {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
            }
        }
        if out.ends_with(' ') {
            out.pop();
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        src.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_tex_group(chars: &[char], pos: &mut usize) -> String {
    while *pos < chars.len() && chars[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    if *pos >= chars.len() {
        return String::new();
    }
    if chars[*pos] == '{' {
        *pos += 1;
        let start = *pos;
        let mut depth = 1_usize;
        while *pos < chars.len() && depth > 0 {
            let ch = chars[*pos];
            if ch == '\\' && *pos + 1 < chars.len() {
                *pos += 2;
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    let s: String = chars[start..*pos].iter().collect();
                    *pos += 1;
                    return s;
                }
            }
            *pos += 1;
        }
        return chars[start..*pos].iter().collect();
    }
    if chars[*pos] == '\\' {
        let start = *pos;
        *pos += 1;
        if *pos < chars.len() && chars[*pos].is_ascii_alphabetic() {
            while *pos < chars.len() && chars[*pos].is_ascii_alphabetic() {
                *pos += 1;
            }
        } else if *pos < chars.len() {
            *pos += 1;
        }
        return chars[start..*pos].iter().collect();
    }
    let ch = chars[*pos];
    *pos += 1;
    ch.to_string()
}

fn to_superscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 3);
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' | '−' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'a' => 'ᵃ',
            'b' => 'ᵇ',
            'c' => 'ᶜ',
            'd' => 'ᵈ',
            'e' => 'ᵉ',
            'f' => 'ᶠ',
            'g' => 'ᵍ',
            'h' => 'ʰ',
            'i' => 'ⁱ',
            'j' => 'ʲ',
            'k' => 'ᵏ',
            'l' => 'ˡ',
            'm' => 'ᵐ',
            'n' => 'ⁿ',
            'o' => 'ᵒ',
            'p' => 'ᵖ',
            'r' => 'ʳ',
            's' => 'ˢ',
            't' => 'ᵗ',
            'u' => 'ᵘ',
            'v' => 'ᵛ',
            'w' => 'ʷ',
            'x' => 'ˣ',
            'y' => 'ʸ',
            'z' => 'ᶻ',
            'A' => 'ᴬ',
            'B' => 'ᴮ',
            'D' => 'ᴰ',
            'E' => 'ᴱ',
            'G' => 'ᴳ',
            'H' => 'ᴴ',
            'I' => 'ᴵ',
            'J' => 'ᴶ',
            'K' => 'ᴷ',
            'L' => 'ᴸ',
            'M' => 'ᴹ',
            'N' => 'ᴺ',
            'O' => 'ᴼ',
            'P' => 'ᴾ',
            'R' => 'ᴿ',
            'T' => 'ᵀ',
            'U' => 'ᵁ',
            'V' => 'ⱽ',
            'W' => 'ᵂ',
            ' ' => ' ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn to_subscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 3);
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' | '−' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            ' ' => ' ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn tex_command_symbol(cmd: &str) -> Option<&'static str> {
    match cmd {
        // Lowercase Greek
        "alpha" => Some("α"),
        "beta" => Some("β"),
        "gamma" => Some("γ"),
        "delta" => Some("δ"),
        "epsilon" | "varepsilon" => Some("ε"),
        "zeta" => Some("ζ"),
        "eta" => Some("η"),
        "theta" | "vartheta" => Some("θ"),
        "iota" => Some("ι"),
        "kappa" => Some("κ"),
        "lambda" => Some("λ"),
        "mu" => Some("μ"),
        "nu" => Some("ν"),
        "xi" => Some("ξ"),
        "pi" | "varpi" => Some("π"),
        "rho" | "varrho" => Some("ρ"),
        "sigma" | "varsigma" => Some("σ"),
        "tau" => Some("τ"),
        "upsilon" => Some("υ"),
        "phi" | "varphi" => Some("φ"),
        "chi" => Some("χ"),
        "psi" => Some("ψ"),
        "omega" => Some("ω"),
        // Uppercase Greek
        "Gamma" => Some("Γ"),
        "Delta" => Some("Δ"),
        "Theta" => Some("Θ"),
        "Lambda" => Some("Λ"),
        "Xi" => Some("Ξ"),
        "Pi" => Some("Π"),
        "Sigma" => Some("Σ"),
        "Upsilon" => Some("Υ"),
        "Phi" => Some("Φ"),
        "Psi" => Some("Ψ"),
        "Omega" => Some("Ω"),
        // Calculus, operators & relations
        "sum" => Some("∑"),
        "prod" => Some("∏"),
        "int" => Some("∫"),
        "iint" => Some("∬"),
        "iiint" => Some("∭"),
        "oint" => Some("∮"),
        "partial" => Some("∂"),
        "nabla" => Some("∇"),
        "infty" => Some("∞"),
        "cdot" | "cdotp" => Some("·"),
        "cdots" | "ldots" | "dots" => Some("…"),
        "pm" => Some("±"),
        "mp" => Some("∓"),
        "times" => Some("×"),
        "div" => Some("÷"),
        "le" | "leq" | "leqslant" => Some("≤"),
        "ge" | "geq" | "geqslant" => Some("≥"),
        "ne" | "neq" => Some("≠"),
        "approx" => Some("≈"),
        "equiv" => Some("≡"),
        "sim" => Some("∼"),
        "simeq" | "cong" => Some("≅"),
        "propto" => Some("∝"),
        "ll" => Some("≪"),
        "gg" => Some("≫"),
        "in" => Some("∈"),
        "notin" => Some("∉"),
        "ni" => Some("∋"),
        "subset" => Some("⊂"),
        "supset" => Some("⊃"),
        "subseteq" => Some("⊆"),
        "supseteq" => Some("⊇"),
        "cup" => Some("∪"),
        "cap" => Some("∩"),
        "emptyset" | "varnothing" => Some("∅"),
        "forall" => Some("∀"),
        "exists" => Some("∃"),
        "neg" | "lnot" => Some("¬"),
        "land" | "wedge" => Some("∧"),
        "lor" | "vee" => Some("∨"),
        "to" | "rightarrow" => Some("→"),
        "leftarrow" | "gets" => Some("←"),
        "leftrightarrow" => Some("↔"),
        "Rightarrow" | "implies" => Some("⇒"),
        "Leftarrow" => Some("⇐"),
        "Leftrightarrow" | "iff" => Some("⇔"),
        "mapsto" => Some("↦"),
        "oplus" => Some("⊕"),
        "otimes" => Some("⊗"),
        "perp" => Some("⊥"),
        "parallel" => Some("∥"),
        "angle" => Some("∠"),
        "circ" => Some("∘"),
        "deg" | "degree" => Some("°"),
        "star" => Some("★"),
        "ast" => Some("∗"),
        "dagger" => Some("†"),
        "ell" => Some("ℓ"),
        "hbar" => Some("ℏ"),
        "Re" => Some("ℜ"),
        "Im" => Some("ℑ"),
        "aleph" => Some("ℵ"),
        "prime" => Some("′"),
        "langle" => Some("⟨"),
        "rangle" => Some("⟩"),
        "lfloor" => Some("⌊"),
        "rfloor" => Some("⌋"),
        "lceil" => Some("⌈"),
        "rceil" => Some("⌉"),
        "quad" | "qquad" => Some("  "),
        // Named functions
        "sin" => Some("sin"),
        "cos" => Some("cos"),
        "tan" => Some("tan"),
        "cot" => Some("cot"),
        "sec" => Some("sec"),
        "csc" => Some("csc"),
        "arcsin" => Some("arcsin"),
        "arccos" => Some("arccos"),
        "arctan" => Some("arctan"),
        "sinh" => Some("sinh"),
        "cosh" => Some("cosh"),
        "tanh" => Some("tanh"),
        "log" => Some("log"),
        "ln" => Some("ln"),
        "exp" => Some("exp"),
        "lim" => Some("lim"),
        "max" => Some("max"),
        "min" => Some("min"),
        "sup" => Some("sup"),
        "inf" => Some("inf"),
        "arg" => Some("arg"),
        "det" => Some("det"),
        "dim" => Some("dim"),
        "ker" => Some("ker"),
        "gcd" => Some("gcd"),
        "mod" | "bmod" => Some("mod"),
        "Pr" => Some("Pr"),
        _ => None,
    }
}

fn format_tex_inner(input: &str, depth: usize) -> String {
    if depth > 16 {
        return input.to_owned();
    }
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;

    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    break;
                }
                if chars[i].is_ascii_alphabetic() {
                    let start = i;
                    while i < chars.len() && chars[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let cmd: String = chars[start..i].iter().collect();
                    match cmd.as_str() {
                        "frac" | "dfrac" | "tfrac" => {
                            let num = format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                            let den = format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                            let num_t = num.trim();
                            let den_t = den.trim();
                            if out.chars().last().is_some_and(|c| c.is_alphanumeric()) {
                                out.push(' ');
                            }
                            out.push('(');
                            out.push_str(num_t);
                            out.push_str(") / (");
                            out.push_str(den_t);
                            out.push(')');
                        }
                        "sqrt" => {
                            let mut root_idx: Option<String> = None;
                            while i < chars.len() && chars[i].is_ascii_whitespace() {
                                i += 1;
                            }
                            if i < chars.len() && chars[i] == '[' {
                                i += 1;
                                let r_start = i;
                                while i < chars.len() && chars[i] != ']' {
                                    i += 1;
                                }
                                let raw_r: String = chars[r_start..i].iter().collect();
                                if i < chars.len() && chars[i] == ']' {
                                    i += 1;
                                }
                                root_idx = Some(format_tex_inner(&raw_r, depth + 1));
                            }
                            let rad = format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                            let rad_t = rad.trim();
                            if let Some(r) = root_idx {
                                if let Some(sup) = to_superscript(r.trim()) {
                                    out.push_str(&sup);
                                }
                            }
                            out.push('√');
                            if rad_t.chars().count() == 1 {
                                out.push_str(rad_t);
                            } else {
                                out.push('(');
                                out.push_str(rad_t);
                                out.push(')');
                            }
                        }
                        "mathbb" => {
                            let inner = parse_tex_group(&chars, &mut i);
                            for c in inner.trim().chars() {
                                match c {
                                    'R' => out.push('ℝ'),
                                    'N' => out.push('ℕ'),
                                    'Z' => out.push('ℤ'),
                                    'Q' => out.push('ℚ'),
                                    'C' => out.push('ℂ'),
                                    'P' => out.push('ℙ'),
                                    'E' => out.push('𝔼'),
                                    other => out.push(other),
                                }
                            }
                        }
                        "text" | "textrm" | "textup" | "mbox" => {
                            let inner = parse_tex_group(&chars, &mut i);
                            out.push_str(&inner);
                        }
                        "mathrm" | "mathbf" | "mathit" | "mathcal" | "mathsf" | "mathtt"
                        | "operatorname" | "boldsymbol" | "bm" => {
                            let inner = parse_tex_group(&chars, &mut i);
                            out.push_str(&format_tex_inner(&inner, depth + 1));
                        }
                        "hat" | "bar" | "overline" | "vec" | "tilde" | "dot" => {
                            let inner =
                                format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                            let combining = match cmd.as_str() {
                                "hat" => '\u{0302}',
                                "bar" | "overline" => '\u{0304}',
                                "vec" => '\u{20D7}',
                                "tilde" => '\u{0303}',
                                _ => '\u{0307}',
                            };
                            let mut trimmed_chars = inner.trim().chars();
                            if let Some(first) = trimmed_chars.next() {
                                out.push(first);
                                out.push(combining);
                                for rest in trimmed_chars {
                                    out.push(rest);
                                }
                            }
                        }
                        "left" | "right" => {
                            while i < chars.len() && chars[i].is_ascii_whitespace() {
                                i += 1;
                            }
                            if i < chars.len() && chars[i] == '.' {
                                i += 1;
                            }
                        }
                        "big" | "Big" | "bigg" | "Bigg" | "limits" | "nolimits"
                        | "displaystyle" | "textstyle" | "scriptstyle" => {}
                        _ => {
                            if let Some(sym) = tex_command_symbol(cmd.as_str()) {
                                let needs_sep = out
                                    .chars()
                                    .last()
                                    .is_some_and(|c| c.is_ascii_alphanumeric())
                                    && sym
                                        .chars()
                                        .next()
                                        .is_some_and(|c| c.is_ascii_alphanumeric());
                                if needs_sep {
                                    out.push(' ');
                                }
                                out.push_str(sym);
                            } else {
                                out.push('\\');
                                out.push_str(&cmd);
                            }
                        }
                    }
                } else {
                    let esc = chars[i];
                    i += 1;
                    match esc {
                        '\\' => out.push('\n'),
                        ',' | ';' | ':' | ' ' => out.push(' '),
                        '!' => {}
                        '|' => out.push('‖'),
                        '{' | '}' | '%' | '$' | '_' | '#' | '&' => out.push(esc),
                        other => out.push(other),
                    }
                }
            }
            '^' => {
                i += 1;
                let inner = format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                let inner_t = inner.trim();
                if let Some(sup) = to_superscript(inner_t) {
                    out.push_str(&sup);
                } else if !inner_t.is_empty() {
                    out.push('^');
                    if inner_t.chars().count() == 1 {
                        out.push_str(inner_t);
                    } else {
                        out.push('(');
                        out.push_str(inner_t);
                        out.push(')');
                    }
                }
            }
            '_' => {
                i += 1;
                let inner = format_tex_inner(&parse_tex_group(&chars, &mut i), depth + 1);
                let inner_t = inner.trim();
                if let Some(sub) = to_subscript(inner_t) {
                    out.push_str(&sub);
                } else if !inner_t.is_empty() {
                    out.push('_');
                    if inner_t.chars().count() == 1 {
                        out.push_str(inner_t);
                    } else {
                        out.push('(');
                        out.push_str(inner_t);
                        out.push(')');
                    }
                }
            }
            '{' | '}' => {
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_math_block(
    ui: &mut Ui,
    text: &str,
    pretty: &str,
    is_tex: bool,
    salt: usize,
    idx: usize,
    needle_lower: &str,
    active_local_match: Option<usize>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let accent = p.purple;
    let fill = p
        .field
        .lerp_to_gamma(accent, if dark { 0.08_f32 } else { 0.05_f32 });
    let toggle_id = ui.id().with(("html-math-show-tex", salt, idx));
    let mut show_tex = ui.data(|d| d.get_temp::<bool>(toggle_id)).unwrap_or(false);
    let can_toggle = is_tex || pretty != text;
    // If search hits raw TeX source but not the formatted Unicode string, reveal TeX so matches highlight.
    let force_tex_for_search = !needle_lower.is_empty()
        && count_ci(pretty, needle_lower) == 0
        && count_ci(text, needle_lower) > 0;
    let showing_raw = (show_tex && can_toggle) || force_tex_for_search;

    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(CornerRadius {
            nw: 2,
            sw: 2,
            ne: 6,
            se: 6,
        })
        .inner_margin(egui::Margin {
            left: 14,
            right: 10,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(1.0_f32);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                egui::Sides::new()
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            tinted_pill(ui, if showing_raw { "TeX" } else { "MATH" }, accent, p);
                        },
                        |ui| {
                            let copy_id = ui.id().with(("html-math-copy", salt, idx));
                            copy_button_with_feedback(ui, copy_id, "Copy", text, p).on_hover_text(
                                if is_tex {
                                    "Copy raw TeX source"
                                } else {
                                    "Copy math expression"
                                },
                            );
                            if can_toggle {
                                if compact_seg_button(ui, "TeX", showing_raw, p)
                                    .on_hover_text(if showing_raw {
                                        "Show formatted mathematical notation"
                                    } else {
                                        "View raw TeX source"
                                    })
                                    .clicked()
                                {
                                    show_tex = !show_tex;
                                    ui.data_mut(|d| d.insert_temp(toggle_id, show_tex));
                                }
                            }
                        },
                    );
                ui.add_space(4.0_f32);
                let (display_str, font_id, line_h) = if showing_raw {
                    (
                        text,
                        FontId::monospace(theme::MONO_TEXT),
                        theme::MONO_TEXT * 1.45_f32,
                    )
                } else {
                    (pretty, FontId::proportional(16.0_f32), 23.5_f32)
                };
                let fmt = egui::TextFormat {
                    font_id,
                    line_height: Some(line_h),
                    color: p.ink_on(p.text, fill),
                    ..Default::default()
                };
                let mut job = egui::text::LayoutJob::default();
                let mut local_cursor = 0_usize;
                append_highlighted_tracked(
                    &mut job,
                    display_str,
                    &fmt,
                    needle_lower,
                    active_local_match,
                    &mut local_cursor,
                    p,
                    dark,
                );
                ui.add(egui::Label::new(job).wrap().selectable(true));
            });
        });
    let r = resp.response.rect;
    let rail = Rect::from_min_max(
        r.min,
        egui::pos2((r.left() + 3.0_f32).min(r.right()), r.bottom()),
    );
    ui.painter()
        .rect_filled(rail, CornerRadius::same(2), accent);
    resp.response
}

#[allow(clippy::too_many_arguments)]
fn render_blocks(
    ui: &mut Ui,
    blocks: &[Block],
    needle_lower: &str,
    compact: bool,
    wrap_code: bool,
    salt: usize,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let body_size = if compact { 14.5_f32 } else { theme::BODY_TEXT };
    ui.vertical(|ui| {
        for (idx, block) in blocks.iter().enumerate() {
            let block_matches = if needle_lower.is_empty() {
                0
            } else {
                block.count_matches(needle_lower)
            };
            let _ = render_single_block(
                ui,
                idx,
                block,
                block_matches,
                None,
                needle_lower,
                compact,
                wrap_code,
                salt,
                body_size,
                p,
                dark,
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_single_block(
    ui: &mut Ui,
    idx: usize,
    block: &Block,
    block_matches: usize,
    active_local: Option<usize>,
    needle_lower: &str,
    compact: bool,
    wrap_code: bool,
    salt: usize,
    body_size: f32,
    p: theme::Palette,
    dark: bool,
) -> Option<egui::Response> {
    match block {
        Block::Title(text) => {
            if idx > 0 {
                ui.add_space(if compact { 6.0_f32 } else { 12.0_f32 });
            }
            let font_id = if !compact && is_serif_safe(text) {
                FontId::new(30.0_f32, theme::font_display())
            } else {
                FontId::new(
                    if compact { 19.5_f32 } else { 24.5_f32 },
                    theme::font_semibold(),
                )
            };
            let fmt = egui::TextFormat {
                font_id,
                color: p.text,
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::default();
            let mut local = 0_usize;
            append_highlighted_tracked(
                &mut job,
                text,
                &fmt,
                needle_lower,
                active_local,
                &mut local,
                p,
                dark,
            );
            let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
            paint_heading_underline(ui, p);
            ui.add_space(if compact { 4.0_f32 } else { 8.0_f32 });
            Some(resp)
        }
        Block::Heading {
            level,
            text,
            italic,
        } => {
            if idx > 0 {
                ui.add_space(match *level {
                    1 | 2 => {
                        if compact {
                            7.0_f32
                        } else {
                            12.0_f32
                        }
                    }
                    3 => {
                        if compact {
                            5.0_f32
                        } else {
                            9.0_f32
                        }
                    }
                    _ => {
                        if compact {
                            4.0_f32
                        } else {
                            7.0_f32
                        }
                    }
                });
            }
            let h1_serif = *level == 1 && !compact && is_serif_safe(text);
            let display_family = if *italic {
                theme::font_display_italic()
            } else {
                theme::font_display()
            };
            let (font_id, color) = match *level {
                1 => (
                    if h1_serif {
                        FontId::new(26.0_f32, display_family)
                    } else {
                        FontId::new(
                            if compact { 19.0_f32 } else { 23.5_f32 },
                            theme::font_semibold(),
                        )
                    },
                    p.text,
                ),
                2 => (
                    FontId::new(
                        if compact { 17.5_f32 } else { 21.0_f32 },
                        theme::font_semibold(),
                    ),
                    p.text,
                ),
                3 => (
                    FontId::new(
                        if compact { 15.5_f32 } else { 17.5_f32 },
                        theme::font_semibold(),
                    ),
                    p.text,
                ),
                4 => (
                    FontId::new(
                        if compact { 14.5_f32 } else { 16.0_f32 },
                        theme::font_semibold(),
                    ),
                    p.text,
                ),
                5 => (FontId::new(14.5_f32, theme::font_semibold()), p.muted),
                _ => (FontId::new(13.5_f32, theme::font_semibold()), p.muted),
            };
            let fmt = egui::TextFormat {
                font_id,
                color,
                italics: *italic && !h1_serif,
                ..Default::default()
            };
            let mut job = egui::text::LayoutJob::default();
            let mut local = 0_usize;
            append_highlighted_tracked(
                &mut job,
                text,
                &fmt,
                needle_lower,
                active_local,
                &mut local,
                p,
                dark,
            );
            let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
            ui.add_space(if compact { 2.0_f32 } else { 4.0_f32 });
            Some(resp)
        }
        Block::Paragraph { spans } => {
            let (job, links) = build_spans_job(
                spans,
                body_size,
                false,
                needle_lower,
                active_local,
                p,
                dark,
            );
            let resp = render_rich_spans(ui, job, &links);
            ui.add_space(if compact { 4.0_f32 } else { 7.0_f32 });
            Some(resp)
        }
        Block::ListItem {
            depth,
            ordered,
            spans,
        } => {
            let indent = ((*depth).min(6) as f32) * 18.0_f32 + 4.0_f32;
            let (job, links) = build_spans_job(
                spans,
                body_size,
                false,
                needle_lower,
                active_local,
                p,
                dark,
            );
            let row = ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.add_space(indent);
                if let Some(num) = ordered {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{num}."))
                                .monospace()
                                .size((body_size - 2.0_f32).max(12.0_f32))
                                .color(p.muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                    );
                } else {
                    let glyph = match depth % 3 {
                        0 => "•",
                        1 => "◦",
                        _ => "▪",
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(glyph)
                                .size(body_size)
                                .color(p.accent.gamma_multiply(0.90_f32)),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                    );
                }
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    render_rich_spans(ui, job, &links);
                });
            });
            ui.add_space(if compact { 2.0_f32 } else { 4.0_f32 });
            Some(row.response)
        }
        Block::BlockQuote { depth, spans } => {
            let indent = ((*depth).saturating_sub(1).min(4) as f32) * 12.0_f32;
            let rail_color = if *depth <= 1 { p.accent } else { p.amber };
            let fill = p
                .panel
                .lerp_to_gamma(rail_color, if dark { 0.08_f32 } else { 0.055_f32 });
            let (job, links) = build_spans_job(
                spans,
                body_size,
                true,
                needle_lower,
                active_local,
                p,
                dark,
            );
            let saved_spacing_x = ui.spacing().item_spacing.x;
            let row = ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                if indent > 0.0_f32 {
                    ui.add_space(indent);
                }
                let resp = egui::Frame::new()
                    .fill(fill)
                    .stroke(Stroke::new(0.75_f32, p.hairline))
                    .corner_radius(CornerRadius {
                        nw: 2,
                        sw: 2,
                        ne: 6,
                        se: 6,
                    })
                    .inner_margin(egui::Margin {
                        left: 14,
                        right: 12,
                        top: 8,
                        bottom: 8,
                    })
                    .show(ui, |ui| {
                        let inner_w = ui.available_width().max(1.0_f32);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.x = saved_spacing_x;
                            ui.set_width(inner_w);
                            render_rich_spans(ui, job, &links);
                        });
                    });
                let r = resp.response.rect;
                let rail = Rect::from_min_max(
                    r.min,
                    egui::pos2((r.left() + 3.0_f32).min(r.right()), r.bottom()),
                );
                ui.painter()
                    .rect_filled(rail, CornerRadius::same(2), rail_color);
            });
            ui.add_space(if compact { 5.0_f32 } else { 8.0_f32 });
            Some(row.response)
        }
        Block::CodeBlock { language, text } => {
            let lang = language.as_deref().unwrap_or("text");
            let lang_badge = document::language_label(lang);
            let line_count = text.split('\n').count().max(1);
            let border_color = if active_local.is_some() {
                p.accent
            } else {
                p.border
            };
            let plate = egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(1.0_f32, border_color))
                .corner_radius(6)
                .inner_margin(1)
                .show(ui, |ui| {
                    let inner_w = ui.available_width().max(1.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                        let header_resp = egui::Frame::new()
                            .fill(p.header)
                            .corner_radius(CornerRadius {
                                nw: 5,
                                ne: 5,
                                sw: 0,
                                se: 0,
                            })
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                let header_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(header_w);
                                    egui::Sides::new()
                                        .shrink_left()
                                        .spacing(8.0_f32)
                                        .show(
                                            ui,
                                            |ui| {
                                                tinted_pill(ui, &lang_badge, p.accent, p);
                                                ui.label(
                                                    RichText::new(if line_count == 1 {
                                                        "1 line".to_owned()
                                                    } else {
                                                        format!("{line_count} lines")
                                                    })
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                                );
                                                if !needle_lower.is_empty() && block_matches > 0 {
                                                    if let Some(local) = active_local {
                                                        tinted_pill(
                                                            ui,
                                                            &format!(
                                                                "match {}/{block_matches}",
                                                                local + 1
                                                            ),
                                                            p.accent,
                                                            p,
                                                        );
                                                    } else {
                                                        tinted_pill(
                                                            ui,
                                                            &format!(
                                                                "{block_matches} {}",
                                                                if block_matches == 1 {
                                                                    "match"
                                                                } else {
                                                                    "matches"
                                                                }
                                                            ),
                                                            p.amber,
                                                            p,
                                                        );
                                                    }
                                                }
                                            },
                                            |ui| {
                                                let copy_id = ui
                                                    .id()
                                                    .with(("html-code-copy", salt, idx));
                                                copy_button_with_feedback(
                                                    ui, copy_id, "Copy", text, p,
                                                )
                                                .on_hover_text("Copy code block");
                                            },
                                        );
                                });
                            });
                        let hr = header_resp.response.rect;
                        ui.painter().line_segment(
                            [
                                egui::pos2(hr.left(), hr.bottom()),
                                egui::pos2(hr.right(), hr.bottom()),
                            ],
                            Stroke::new(1.0_f32, p.hairline),
                        );
                        if wrap_code {
                            document::code_view(ui, text, lang, true, 1);
                        } else {
                            egui::ScrollArea::horizontal()
                                .id_salt(("html-pre", salt, idx, text.len()))
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        document::code_view(ui, text, lang, false, 1);
                                    });
                                });
                        }
                    });
                });
            design::specimen_card_chrome(
                ui.painter(),
                plate.response.rect,
                6.0_f32,
                None,
                p,
                dark,
            );
            ui.add_space(if compact { 5.0_f32 } else { 9.0_f32 });
            Some(plate.response)
        }
        Block::Math {
            text,
            pretty,
            is_tex,
        } => {
            let resp = render_math_block(
                ui,
                text,
                pretty,
                *is_tex,
                salt,
                idx,
                needle_lower,
                active_local,
                p,
                dark,
            );
            ui.add_space(if compact { 5.0_f32 } else { 8.0_f32 });
            Some(resp)
        }
        Block::Table(table) => {
            let resp = render_table(
                ui,
                table,
                salt.wrapping_mul(1009) ^ idx,
                needle_lower,
                active_local,
                p,
                dark,
            );
            ui.add_space(if compact { 5.0_f32 } else { 9.0_f32 });
            Some(resp)
        }
        Block::InlineImage(img) => {
            let resp = render_inline_image(
                ui,
                img,
                salt,
                idx,
                needle_lower,
                active_local,
                compact,
                p,
                dark,
            );
            ui.add_space(if compact { 5.0_f32 } else { 8.0_f32 });
            Some(resp)
        }
        Block::ImagePlaceholder { alt, src } => {
            let resp = render_image_placeholder(
                ui,
                alt,
                src.as_deref(),
                salt,
                idx,
                needle_lower,
                active_local,
                p,
                dark,
            );
            ui.add_space(if compact { 4.0_f32 } else { 7.0_f32 });
            Some(resp)
        }
        Block::Rule => {
            paint_rule(ui, p);
            None
        }
    }
}

fn estimate_html_block_height(block: &Block, content_w: f32) -> f32 {
    let chars_per_line = (content_w / 8.4_f32).max(20.0_f32);
    match block {
        Block::Title(t) => {
            let lines = ((t.chars().count() as f32) / (content_w / 14.0_f32).max(12.0_f32))
                .ceil()
                .max(1.0_f32);
            lines * 36.0_f32 + 24.0_f32
        }
        Block::Heading { level, text, .. } => {
            let cw = match *level {
                1 => 13.0_f32,
                2 => 11.0_f32,
                _ => 9.5_f32,
            };
            let lh = match *level {
                1 => 30.0_f32,
                2 => 26.0_f32,
                _ => 22.0_f32,
            };
            let lines = ((text.chars().count() as f32) / (content_w / cw).max(14.0_f32))
                .ceil()
                .max(1.0_f32);
            lines * lh + 16.0_f32
        }
        Block::Paragraph { spans } => {
            let chars: usize = spans.iter().map(|s| s.text.chars().count()).sum();
            let newlines: usize = spans
                .iter()
                .map(|s| s.text.bytes().filter(|&b| b == b'\n').count())
                .sum();
            let lines = ((chars as f32) / chars_per_line)
                .ceil()
                .max(1.0_f32)
                + newlines as f32;
            lines * 23.0_f32 + 9.0_f32
        }
        Block::ListItem { spans, .. } => {
            let chars: usize = spans.iter().map(|s| s.text.chars().count()).sum();
            let lines = ((chars as f32) / (chars_per_line - 4.0_f32).max(14.0_f32))
                .ceil()
                .max(1.0_f32);
            lines * 23.0_f32 + 6.0_f32
        }
        Block::BlockQuote { spans, .. } => {
            let chars: usize = spans.iter().map(|s| s.text.chars().count()).sum();
            let lines = ((chars as f32) / (chars_per_line - 6.0_f32).max(14.0_f32))
                .ceil()
                .max(1.0_f32);
            lines * 23.0_f32 + 26.0_f32
        }
        Block::CodeBlock { text, .. } => {
            let lines = text.bytes().filter(|&b| b == b'\n').count().saturating_add(1);
            (lines.min(400) as f32) * 19.0_f32 + 44.0_f32
        }
        Block::Math { pretty, .. } => {
            let lines = pretty
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                .saturating_add(1);
            (lines as f32) * 24.0_f32 + 44.0_f32
        }
        Block::Table(t) => (t.rows.len().max(1) as f32) * 28.0_f32 + 20.0_f32,
        Block::InlineImage(img) => {
            let nat_w = (img.orig_w.max(1)) as f32;
            let nat_h = (img.orig_h.max(1)) as f32;
            let scale = ((content_w - 18.0_f32).max(48.0_f32) / nat_w)
                .min(520.0_f32 / nat_h)
                .min(1.0_f32);
            nat_h * scale + 44.0_f32
        }
        Block::ImagePlaceholder { alt, .. } => {
            if alt.is_empty() {
                44.0_f32
            } else {
                64.0_f32
            }
        }
        Block::Rule => 20.0_f32,
    }
}

fn render_outline_popup_entries(
    ui: &mut Ui,
    headings: &[(usize, u8, String)],
    p: theme::Palette,
) -> Option<usize> {
    let mut clicked = None;
    let row_h = 22.0_f32;
    ui.spacing_mut().item_spacing.y = 2.0_f32;
    for (block_idx, level, title) in headings {
        let indent = match *level {
            1 => 0.0_f32,
            2 => 10.0_f32,
            _ => 20.0_f32,
        };
        let row_w = ui.available_width().max(120.0_f32);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title.clone())
        });
        let hovered = resp.hovered() || resp.has_focus();
        if ui.is_rect_visible(rect) {
            if hovered {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(4), p.hover);
            }
            let text_col = if hovered {
                p.ink_on(p.text, p.hover)
            } else if *level <= 2 {
                p.text
            } else {
                p.muted
            };
            let rt = match *level {
                1 => design::semibold(title, 12.5_f32).color(text_col),
                2 => design::medium(title, 12.0_f32).color(text_col),
                _ => RichText::new(title).size(11.5_f32).color(text_col),
            };
            let pad_l = 5.0_f32 + indent;
            let text_max_w = (rect.width() - pad_l - 5.0_f32).max(16.0_f32);
            let galley = egui::WidgetText::from(rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                text_max_w,
                egui::FontSelection::Default,
            );
            ui.painter().galley(
                egui::pos2(rect.left() + pad_l, rect.center().y - galley.size().y * 0.5_f32),
                galley,
                text_col,
            );
        }
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(title)
            .clicked()
        {
            clicked = Some(*block_idx);
        }
    }
    clicked
}

fn render_empty_or_notice_plate(
    ui: &mut Ui,
    badge: &str,
    badge_color: Color32,
    headline: &str,
    detail: &str,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let plate = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(20, 18))
        .show(ui, |ui| {
            let inner_w = ui.available_width().min(READING_PLATE_MAX_W).max(1.0_f32);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.horizontal_wrapped(|ui| {
                    tinted_pill(ui, badge, badge_color, p);
                    ui.label(design::semibold(headline, 15.5_f32).color(p.text));
                });
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        });
    design::specimen_card_chrome(
        ui.painter(),
        plate.response.rect,
        8.0_f32,
        Some(badge_color),
        p,
        dark,
    );
}

fn render_reading_plate(
    ui: &mut Ui,
    top_margin: i8,
    inner: impl FnOnce(&mut Ui, f32),
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let avail = ui.available_width().max(1.0_f32);
    let plate_w = avail.min(READING_PLATE_MAX_W);
    let pad_x = ((avail - plate_w) * 0.5_f32).max(0.0_f32);
    let content_w = (plate_w - 50.0_f32).max(120.0_f32);
    let saved_spacing_x = ui.spacing().item_spacing.x;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0_f32;
        if pad_x > 1.0_f32 {
            ui.add_space(pad_x);
        }
        let plate = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin {
                left: 24,
                right: 24,
                top: top_margin,
                bottom: 20,
            })
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = saved_spacing_x;
                    ui.set_width(content_w);
                    inner(ui, content_w);
                });
            });
        design::specimen_card_chrome(ui.painter(), plate.response.rect, 8.0_f32, None, p, dark);
    });
}

fn render_source_plate(
    ui: &mut Ui,
    shown: &str,
    wrap: bool,
    start_line: usize,
    salt: impl std::hash::Hash,
    fill_vertical: bool,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let plate = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(0)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                if wrap {
                    egui::ScrollArea::vertical()
                        .id_salt(("html-src-wrap", salt))
                        .auto_shrink([false, !fill_vertical])
                        .show(ui, |ui| {
                            document::code_view(ui, shown, "html", true, start_line);
                        });
                } else {
                    egui::ScrollArea::both()
                        .id_salt(("html-src", salt))
                        .auto_shrink([false, !fill_vertical])
                        .show(ui, |ui| {
                            document::code_view(ui, shown, "html", false, start_line);
                        });
                }
            });
        });
    design::specimen_card_chrome(ui.painter(), plate.response.rect, 6.0_f32, None, p, dark);
}

// ---------------------------------------------------------------------------
// Public Legacy Caller: `Document` (artifacts)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HtmlSearchCache {
    query_lower: String,
    source_matches: Option<usize>,
    total_block_matches: usize,
    /// `(block_idx, block_matches, cum_matches_before)`
    matching_blocks: Vec<(usize, usize, usize)>,
    valid: bool,
}

#[derive(Default)]
struct HtmlLayoutCache {
    query_lower: String,
    width_bucket: u32,
    wrap_code: bool,
    heights: Vec<f32>,
    prefix: Vec<f32>,
    prefix_dirty: bool,
}

impl HtmlLayoutCache {
    fn ensure_for(
        &mut self,
        query_lower: &str,
        width_bucket: u32,
        wrap_code: bool,
        count: usize,
        estimate: impl Fn(usize) -> f32,
    ) {
        let reset = self.heights.len() != count
            || self.query_lower != query_lower
            || self.width_bucket != width_bucket
            || self.wrap_code != wrap_code;
        if reset {
            self.query_lower.clear();
            self.query_lower.push_str(query_lower);
            self.width_bucket = width_bucket;
            self.wrap_code = wrap_code;
            self.heights.clear();
            self.heights.reserve(count);
            for i in 0..count {
                self.heights.push(estimate(i).max(16.0_f32));
            }
            self.rebuild_prefix();
        } else if self.prefix_dirty {
            self.rebuild_prefix();
        }
    }

    fn rebuild_prefix(&mut self) {
        self.prefix.clear();
        self.prefix.reserve(self.heights.len() + 1);
        let mut acc = 0.0_f32;
        self.prefix.push(0.0_f32);
        for &h in &self.heights {
            acc += h;
            self.prefix.push(acc);
        }
        self.prefix_dirty = false;
    }

    fn visible_range(&self, vis_min_y: f32, vis_max_y: f32) -> (usize, usize) {
        let n = self.heights.len();
        if n == 0 {
            return (0, 0);
        }
        let first = self.prefix[1..=n].partition_point(|&end_y| end_y < vis_min_y);
        let last = self.prefix[..n].partition_point(|&start_y| start_y <= vis_max_y);
        (first.min(n), last.min(n))
    }

    fn record_height(&mut self, idx: usize, measured: f32) {
        if let Some(slot) = self.heights.get_mut(idx) {
            let clamped = measured.max(4.0_f32);
            if (*slot - clamped).abs() > 0.5_f32 {
                *slot = clamped;
                self.prefix_dirty = true;
            }
        }
    }
}

pub(super) struct Document {
    source: String,
    reading: Reader,
    search_cache: HtmlSearchCache,
    layout_cache: HtmlLayoutCache,
    pending_jump_block: Option<usize>,
}

impl Document {
    pub fn new(source: String) -> Self {
        let reading = Reader::parse_with_limit(
            &source,
            source.len().saturating_mul(2).max(64 * 1024),
            FULL_MAX_BLOCKS,
        );
        Self {
            source,
            reading,
            search_cache: HtmlSearchCache::default(),
            layout_cache: HtmlLayoutCache::default(),
            pending_jump_block: None,
        }
    }

    fn ensure_search_cache(&mut self, query: &str, include_source: bool) {
        let needle = query.trim().to_lowercase();
        if !self.search_cache.valid || self.search_cache.query_lower != needle {
            self.search_cache.matching_blocks.clear();
            self.search_cache.total_block_matches = 0;
            self.search_cache.source_matches = None;
            if !needle.is_empty() {
                let mut acc = 0_usize;
                for (idx, block) in self.reading.blocks.iter().enumerate() {
                    let count = block.count_matches(&needle);
                    if count > 0 {
                        self.search_cache.matching_blocks.push((idx, count, acc));
                        acc += count;
                    }
                }
                self.search_cache.total_block_matches = acc;
            }
            self.search_cache.query_lower = needle;
            self.search_cache.valid = true;
        }
        if include_source && self.search_cache.source_matches.is_none() {
            let src_count = if self.search_cache.query_lower.is_empty() {
                0
            } else {
                count_ci(&self.source, &self.search_cache.query_lower)
            };
            self.search_cache.source_matches = Some(src_count);
        }
    }

    pub fn find_match_count(&self, query: &str) -> usize {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return 0;
        }
        if self.search_cache.valid && self.search_cache.query_lower == needle {
            return self.search_cache.total_block_matches;
        }
        self.reading.total_matches(&needle)
    }

    pub fn show_hosted(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        show_source: &mut bool,
        query: &str,
        wrap: bool,
    ) {
        self.show_hosted_with_match(ui, id, show_source, query, 0, false, wrap);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_hosted_with_match(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        show_source: &mut bool,
        query: &str,
        active_match: usize,
        scroll_to_active: bool,
        wrap: bool,
    ) {
        ui.push_id(("html-doc-hosted", id), |ui| {
            let page_id = ui.id().with("page");
            let mut page = ui.data(|d| d.get_temp::<usize>(page_id)).unwrap_or(0);
            let mut wrap_val = wrap;
            let mut search_val = query.to_owned();
            let active = (!query.trim().is_empty()).then_some(active_match);
            let mut scroll_pending = scroll_to_active;
            self.show_with_state(
                ui,
                show_source,
                &mut page,
                &mut wrap_val,
                &mut search_val,
                false,
                true,
                active,
                &mut scroll_pending,
            );
            ui.data_mut(|d| d.insert_temp(page_id, page));
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_with_state(
        &mut self,
        ui: &mut Ui,
        source: &mut bool,
        page: &mut usize,
        wrap: &mut bool,
        search: &mut String,
        source_truncated: bool,
        hosted_chrome: bool,
        active_match: Option<usize>,
        scroll_to_active: &mut bool,
    ) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        self.ensure_search_cache(search, *source);
        let match_count = if *source {
            self.search_cache.source_matches.unwrap_or(0)
        } else {
            self.search_cache.total_block_matches
        };
        let has_outline = !*source && self.reading.headings.len() >= 2;
        let mut jumped_block: Option<usize> = None;

        if !hosted_chrome {
            let search_before = search.clone();
            let has_query = !self.search_cache.query_lower.is_empty();
            html_toolbar(ui, |ui| {
                let reading_clicked = ui.selectable_value(source, false, "Document").changed();
                let html_clicked = ui.selectable_value(source, true, "HTML source").changed();
                if reading_clicked || html_clicked {
                    *page = 0;
                }
                ui.separator();
                tinted_pill(ui, "HTML", p.accent, p);
                neutral_pill(ui, "Passive", p);
                if !*source && self.reading.table_count > 0 {
                    neutral_pill(
                        ui,
                        &format!(
                            "{} {}",
                            self.reading.table_count,
                            if self.reading.table_count == 1 {
                                "table"
                            } else {
                                "tables"
                            }
                        ),
                        p,
                    );
                }
                if has_outline {
                    let outline_lbl = format!("Outline ({})", self.reading.headings.len());
                    let outline_popup_id = ui.id().with("html-toolbar-outline-popup");
                    let outline_open = egui::Popup::is_id_open(ui.ctx(), outline_popup_id);
                    let outline_btn = compact_seg_button(ui, &outline_lbl, outline_open, p)
                        .on_hover_text("Jump to heading");
                    egui::Popup::from_toggle_button_response(&outline_btn)
                        .id(outline_popup_id)
                        .gap(4.0_f32)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .width(248.0_f32)
                        .show(|ui| {
                            ui.label(design::caption("Outline", p.muted));
                            ui.add_space(4.0_f32);
                            egui::ScrollArea::vertical()
                                .id_salt("html-toolbar-outline-scroll")
                                .max_height(300.0_f32)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    if let Some(target_idx) = render_outline_popup_entries(
                                        ui,
                                        &self.reading.headings,
                                        p,
                                    ) {
                                        jumped_block = Some(target_idx);
                                        ui.close();
                                    }
                                });
                        });
                }
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(search)
                        .desired_width(170.0_f32)
                        .hint_text("Find in document…"),
                );
                if has_query {
                    let match_label = format!(
                        "{match_count} {}",
                        if match_count == 1 { "match" } else { "matches" }
                    );
                    if match_count > 0 {
                        tinted_pill(ui, &match_label, p.amber, p);
                    } else {
                        neutral_pill(ui, &match_label, p);
                    }
                    if ui.small_button("×").on_hover_text("Clear search").clicked() {
                        search.clear();
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let copy_src_id = ui.id().with("html-doc-copy-src");
                    let copy_txt_id = ui.id().with("html-doc-copy-txt");
                    if *source {
                        copy_button_with_feedback(
                            ui,
                            copy_src_id,
                            "Copy source",
                            &self.source,
                            p,
                        )
                        .on_hover_text("Copy full HTML source");
                        let wrap_label = if *wrap {
                            design::semibold("Wrap", theme::SMALL_TEXT).color(p.accent)
                        } else {
                            design::medium("Wrap", theme::SMALL_TEXT).color(p.text)
                        };
                        if ui
                            .add(egui::Button::new(wrap_label).small().selected(*wrap))
                            .on_hover_text("Toggle soft line wrapping")
                            .clicked()
                        {
                            *wrap = !*wrap;
                        }
                    } else {
                        copy_button_with_feedback(
                            ui,
                            copy_src_id,
                            "Copy source",
                            &self.source,
                            p,
                        )
                        .on_hover_text("Copy raw HTML source");
                        copy_button_with_feedback(
                            ui,
                            copy_txt_id,
                            "Copy text",
                            &self.reading.plain_text(),
                            p,
                        )
                        .on_hover_text("Copy extracted plain text");
                    }
                });
            });

            if *search != search_before {
                self.ensure_search_cache(search, *source);
            }
            if jumped_block.is_some() {
                if !search.is_empty() {
                    search.clear();
                    self.ensure_search_cache(search, *source);
                }
                self.pending_jump_block = jumped_block;
            }

            ui.add_space(5.0_f32);
        }

        if let Some(notice) = html_truncation_notice(source_truncated, self.reading.truncated) {
            if !super::renderers::shell::shell_truncation_banner_active(ui.ctx()) {
                super::renderers::chrome_kit::amber_notice_banner(ui, &notice);
            }
        }

        if *source {
            if self.source.is_empty() {
                render_empty_or_notice_plate(
                    ui,
                    "EMPTY",
                    p.muted,
                    "Empty HTML file",
                    "This file contains no HTML markup.",
                );
                return;
            }
            let (shown, start_line) = if self.source.len() > 64 * 1024 {
                let slice = super::artifacts::source_page(ui, &self.source, page);
                let offset = (slice.as_ptr() as usize).saturating_sub(self.source.as_ptr() as usize);
                let line = if offset <= self.source.len() && self.source.is_char_boundary(offset) {
                    self.source[..offset].bytes().filter(|&b| b == b'\n').count() + 1
                } else {
                    1
                };
                (slice, line)
            } else {
                (self.source.as_str(), 1)
            };
            render_source_plate(ui, shown, *wrap, start_line, (*page, *wrap), true);
            return;
        }

        if self.reading.blocks.is_empty() {
            render_empty_or_notice_plate(
                ui,
                "HTML",
                p.muted,
                "No readable document text",
                "No visible body text was extracted from this document. Switch to HTML source to inspect its markup.",
            );
            return;
        }

        let searching = !self.search_cache.query_lower.is_empty();
        let display_count = if searching {
            self.search_cache.matching_blocks.len()
        } else {
            self.reading.blocks.len()
        };

        if searching && display_count == 0 {
            render_empty_or_notice_plate(
                ui,
                "FIND",
                p.muted,
                "No matching blocks",
                "No visible text, heading, list item, or table cell matches the current query.",
            );
            return;
        }

        let avail_viewport_w = ui.available_width().max(180.0_f32);
        let plate_w_est = avail_viewport_w.min(READING_PLATE_MAX_W);
        let pad_x_est = ((avail_viewport_w - plate_w_est) * 0.5_f32).max(0.0_f32);
        let content_w_est = (plate_w_est - 50.0_f32).max(120.0_f32);
        let show_floating_outline =
            hosted_chrome && has_outline && !searching && avail_viewport_w >= 430.0_f32;
        let top_margin: i8 = if show_floating_outline && pad_x_est < 128.0_f32 {
            36
        } else {
            20
        };

        let width_bucket = (content_w_est.round() as u32) / 16;
        let query_snapshot = self.search_cache.query_lower.clone();
        let blocks_ref = &self.reading.blocks;
        let matching_ref = &self.search_cache.matching_blocks;
        self.layout_cache.ensure_for(
            &query_snapshot,
            width_bucket,
            *wrap,
            display_count,
            |vis_idx| {
                let b_idx = if searching {
                    matching_ref[vis_idx].0
                } else {
                    vis_idx
                };
                estimate_html_block_height(&blocks_ref[b_idx], content_w_est)
            },
        );

        let total_matches = self.search_cache.total_block_matches;
        let clamped_active = active_match
            .filter(|_| searching && total_matches > 0)
            .map(|am| am % total_matches);

        // Compute target scroll offset for Outline jumps or Find match navigation across
        // virtualized off-screen blocks.
        let mut initial_scroll_y: Option<f32> = None;
        let mut refine_jump_vis_idx: Option<usize> = None;
        if let Some(target_block_idx) = self.pending_jump_block.take() {
            let target_vis = if searching {
                self.search_cache
                    .matching_blocks
                    .binary_search_by_key(&target_block_idx, |&(b_idx, _, _)| b_idx)
                    .ok()
            } else {
                (target_block_idx < display_count).then_some(target_block_idx)
            };
            if let Some(vis_i) = target_vis {
                let y = self
                    .layout_cache
                    .prefix
                    .get(vis_i)
                    .copied()
                    .unwrap_or(0.0_f32);
                initial_scroll_y = Some((y + top_margin as f32 - 8.0_f32).max(0.0_f32));
                refine_jump_vis_idx = Some(vis_i);
            }
        } else if *scroll_to_active {
            if let Some(am) = clamped_active {
                let vis_i = self
                    .search_cache
                    .matching_blocks
                    .partition_point(|&(_, cnt, cum)| cum + cnt <= am);
                if vis_i < display_count {
                    let y = self
                        .layout_cache
                        .prefix
                        .get(vis_i)
                        .copied()
                        .unwrap_or(0.0_f32);
                    initial_scroll_y = Some((y + top_margin as f32 - 80.0_f32).max(0.0_f32));
                }
            }
        }

        let scroll_id = if searching {
            egui::Id::new(("html-reading-search", query_snapshot.as_str()))
        } else {
            egui::Id::new("html-reading-virtual")
        };
        let mut scroll_area = egui::ScrollArea::vertical()
            .id_salt(scroll_id)
            .auto_shrink([false, false]);
        if let Some(offset_y) = initial_scroll_y {
            scroll_area = scroll_area.vertical_scroll_offset(offset_y);
        }

        let wrap_code = *wrap;
        let salt = if searching { 77 } else { 10 };
        let body_size = theme::BODY_TEXT;
        let overscan = 420.0_f32;
        let y_header_offset = top_margin as f32 + 1.0_f32;

        let scroll_out = scroll_area.show_viewport(ui, |ui, viewport| {
            let vis_min_y = (viewport.min.y - y_header_offset - overscan).max(0.0_f32);
            let vis_max_y = (viewport.max.y - y_header_offset + overscan).max(0.0_f32);
            let (first_vis, last_vis) = self.layout_cache.visible_range(vis_min_y, vis_max_y);
            let top_skip_h = self
                .layout_cache
                .prefix
                .get(first_vis)
                .copied()
                .unwrap_or(0.0_f32);
            let total_h = self.layout_cache.prefix.last().copied().unwrap_or(0.0_f32);
            let end_vis_y = self
                .layout_cache
                .prefix
                .get(last_vis)
                .copied()
                .unwrap_or(total_h);
            let bottom_skip_h = (total_h - end_vis_y).max(0.0_f32);

            ui.vertical(|ui| {
                render_reading_plate(ui, top_margin, |ui, content_w| {
                    if top_skip_h > 0.5_f32 {
                        ui.allocate_space(egui::vec2(content_w, top_skip_h));
                    }
                    for vis_idx in first_vis..last_vis {
                        let (block_idx, block_matches, cum_before) = if searching {
                            self.search_cache.matching_blocks[vis_idx]
                        } else {
                            (vis_idx, 0, 0)
                        };
                        let active_local = clamped_active.and_then(|am| {
                            (block_matches > 0
                                && am >= cum_before
                                && am < cum_before + block_matches)
                                .then(|| am - cum_before)
                        });
                        let y_before = ui.cursor().top();
                        let anchor_resp = render_single_block(
                            ui,
                            vis_idx,
                            &self.reading.blocks[block_idx],
                            block_matches,
                            active_local,
                            &query_snapshot,
                            false,
                            wrap_code,
                            salt,
                            body_size,
                            p,
                            dark,
                        );
                        let measured_h = ui.cursor().top() - y_before;
                        self.layout_cache.record_height(vis_idx, measured_h);

                        if refine_jump_vis_idx == Some(vis_idx) {
                            if let Some(resp) = &anchor_resp {
                                resp.scroll_to_me(Some(Align::TOP));
                            }
                            refine_jump_vis_idx = None;
                        }
                        if active_local.is_some() && *scroll_to_active {
                            if let Some(resp) = anchor_resp {
                                resp.scroll_to_me(Some(Align::Center));
                                *scroll_to_active = false;
                            }
                        }
                    }
                    if bottom_skip_h > 0.5_f32 {
                        ui.allocate_space(egui::vec2(content_w, bottom_skip_h));
                    }
                });
                ui.add_space(12.0_f32);
            });
        });

        // Hosted floating top-right Outline jump popover pill (when HTML has >= 2 headings).
        if show_floating_outline {
            let vis = scroll_out.inner_rect.intersect(ui.clip_rect());
            let top_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
            if vis.is_positive()
                && vis.width() >= 200.0_f32
                && vis.height() >= 40.0_f32 + top_inset
            {
                let pill_h = 24.0_f32;
                let top = vis.top() + 8.0_f32 + top_inset;
                let pill_rect = Rect::from_min_max(
                    egui::pos2(vis.left() + 8.0_f32, top),
                    egui::pos2(
                        (vis.right() - 16.0_f32).max(vis.left() + 80.0_f32),
                        (top + pill_h).min(vis.bottom()),
                    ),
                );
                let outline_popup_id = ui.id().with("html-floating-outline-popup");
                let outline_open = egui::Popup::is_id_open(ui.ctx(), outline_popup_id);
                let base_bg = if outline_open {
                    p.panel
                        .lerp_to_gamma(p.accent, if dark { 0.24_f32 } else { 0.14_f32 })
                } else {
                    p.panel
                };
                let fill = Color32::from_rgba_unmultiplied(
                    base_bg.r(),
                    base_bg.g(),
                    base_bg.b(),
                    if dark { 228 } else { 238 },
                );
                let stroke = if outline_open {
                    Stroke::new(0.9_f32, p.accent.gamma_multiply(0.55_f32))
                } else {
                    Stroke::new(0.85_f32, p.border)
                };
                let ink = if outline_open {
                    p.ink_on(p.accent, fill)
                } else {
                    p.ink_on(p.text, fill)
                };
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("html-floating-outline-pill")
                        .max_rect(pill_rect)
                        .layout(egui::Layout::right_to_left(Align::Center)),
                );
                child.spacing_mut().interact_size.y = pill_h;
                child.spacing_mut().button_padding = egui::vec2(9.0_f32, 2.0_f32);
                let pill_text = format!("Outline ({})", self.reading.headings.len());
                let pill_lbl = if outline_open {
                    design::semibold(pill_text, 11.5_f32).color(ink)
                } else {
                    design::medium(pill_text, 11.5_f32).color(ink)
                };
                let resp = child
                    .add(
                        egui::Button::new(pill_lbl)
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(CornerRadius::same(12))
                            .min_size(egui::vec2(0.0_f32, pill_h))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Jump to document heading");
                egui::Popup::from_toggle_button_response(&resp)
                    .id(outline_popup_id)
                    .gap(4.0_f32)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .width(248.0_f32)
                    .show(|ui| {
                        ui.label(design::caption("Outline", p.muted));
                        ui.add_space(4.0_f32);
                        egui::ScrollArea::vertical()
                            .id_salt("html-floating-outline-scroll")
                            .max_height(300.0_f32)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                if let Some(target_idx) = render_outline_popup_entries(
                                    ui,
                                    &self.reading.headings,
                                    p,
                                ) {
                                    self.pending_jump_block = Some(target_idx);
                                    ui.close();
                                }
                            });
                    });
            }
        }
    }
}

/// Pre-parsed passive HTML fragment (used by Jupyter notebook `text/html` outputs
/// such as DataFrames and rich HTML displays without re-parsing on every frame).
pub(crate) struct PassiveFragment {
    reader: Reader,
}

impl PassiveFragment {
    pub(crate) fn parse(html: &str) -> Self {
        Self {
            reader: Reader::parse_with_limit(html, 256 * 1024, 240),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.reader.blocks.is_empty()
    }

    pub(crate) fn plain_text(&self) -> String {
        self.reader.plain_text()
    }

    pub(crate) fn count_matches(&self, needle_lower: &str) -> usize {
        self.reader.total_matches(needle_lower)
    }

    pub(crate) fn show(&self, ui: &mut Ui, needle_lower: &str, salt: usize) {
        if self.reader.blocks.is_empty() {
            return;
        }
        render_blocks(ui, &self.reader.blocks, needle_lower, true, false, salt);
    }
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` entry (`builtin.html`)
// ---------------------------------------------------------------------------

pub(crate) struct HtmlDocRenderer {
    descriptor: RendererDescriptor,
}

impl HtmlDocRenderer {
    pub(crate) fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.html",
                "Document",
                RendererGroup::Primary,
                88,
                Some(MAX_RENDERER_BYTES),
                true,
                "Passive editorial HTML reader with tables, lists, blockquotes, and highlighted source",
            ),
        }
    }
}

pub(crate) fn renderer() -> Arc<dyn FileRenderer> {
    Arc::new(HtmlDocRenderer::new())
}

impl FileRenderer for HtmlDocRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let fmt = probe.format_id.to_ascii_lowercase();
        let ext = probe.ext.to_ascii_lowercase();
        if matches!(fmt.as_str(), "html" | "htm" | "xhtml")
            || matches!(ext.as_str(), "html" | "htm" | "xhtml")
            || probe.declared_mime.eq_ignore_ascii_case("text/html")
            || probe.declared_mime.eq_ignore_ascii_case("application/xhtml+xml")
        {
            return Some(88);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (source, truncated) = input.read_text_capped(MAX_RENDERER_BYTES)?;
        Ok(Box::new(HtmlRenderedView {
            doc: Document::new(source),
            truncated,
            show_source: false,
            page: 0,
            wrap: false,
            search: String::new(),
            active_match: 0,
            scroll_to_active: false,
            hosted_chrome: true,
        }))
    }
}

struct HtmlRenderedView {
    doc: Document,
    truncated: bool,
    show_source: bool,
    page: usize,
    wrap: bool,
    search: String,
    active_match: usize,
    scroll_to_active: bool,
    hosted_chrome: bool,
}

impl HtmlRenderedView {
    fn total_match_count(&self) -> usize {
        if self.show_source {
            let needle = self.search.trim().to_lowercase();
            if needle.is_empty() {
                return 0;
            }
            if self.doc.search_cache.valid && self.doc.search_cache.query_lower == needle {
                if let Some(count) = self.doc.search_cache.source_matches {
                    return count;
                }
            }
            count_ci(&self.doc.source, &needle)
        } else {
            self.doc.find_match_count(&self.search)
        }
    }
}

impl RenderedView for HtmlRenderedView {
    fn renderer_id(&self) -> &str {
        "builtin.html"
    }

    fn label(&self) -> &str {
        "Document"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: true,
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn find_next(&mut self) {
        let count = self.total_match_count();
        if count > 0 {
            self.active_match = (self.active_match + 1) % count;
            self.scroll_to_active = true;
        }
    }

    fn find_prev(&mut self) {
        let count = self.total_match_count();
        if count > 0 {
            self.active_match = if self.active_match == 0 {
                count - 1
            } else {
                self.active_match - 1
            };
            self.scroll_to_active = true;
        }
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        let needle = self.search.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let count = self.total_match_count();
        if count == 0 {
            Some((0, 0))
        } else {
            Some(((self.active_match % count) + 1, count))
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(query) => {
                if self.search != query {
                    self.search = query;
                    self.page = 0;
                    self.active_match = 0;
                    self.scroll_to_active = true;
                    self.doc.ensure_search_cache(&self.search, self.show_source);
                }
            }
            ViewCommand::Copy => {
                let text = if self.show_source {
                    self.doc.source.clone()
                } else {
                    self.doc.reading.plain_text()
                };
                ctx.copy_text(text);
            }
            ViewCommand::ToggleWrap => {
                self.wrap = !self.wrap;
            }
            ViewCommand::ResetZoom => {}
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = vec![
            MetadataChip::tinted("HTML", theme::ACCENT),
            MetadataChip::plain("Passive"),
        ];
        let blocks = self.doc.reading.blocks.len();
        chips.push(MetadataChip::plain(format!(
            "{blocks} {}",
            if blocks == 1 { "block" } else { "blocks" }
        )));
        if self.doc.reading.table_count > 0 {
            let t = self.doc.reading.table_count;
            chips.push(MetadataChip::plain(format!(
                "{t} {}",
                if t == 1 { "table" } else { "tables" }
            )));
        }
        if self.doc.reading.link_count > 0 {
            let l = self.doc.reading.link_count;
            chips.push(MetadataChip::plain(format!(
                "{l} {}",
                if l == 1 { "link" } else { "links" }
            )));
        }
        if self.doc.reading.image_count > 0 {
            let i = self.doc.reading.image_count;
            chips.push(MetadataChip::plain(format!(
                "{i} {}",
                if i == 1 { "image" } else { "images" }
            )));
        }
        if self.truncated {
            chips.push(MetadataChip::tinted(
                "Truncated at 8 MiB",
                super::renderers::chrome_kit::AMBER_TONE,
            ));
        }
        if self.doc.reading.truncated {
            chips.push(MetadataChip::tinted(
                "Capped at 8k blocks",
                super::renderers::chrome_kit::AMBER_TONE,
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        html_truncation_notice(self.truncated, self.doc.reading.truncated)
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let active_match = (!self.search.trim().is_empty()).then_some(self.active_match);
        self.doc.show_with_state(
            ui,
            &mut self.show_source,
            &mut self.page,
            &mut self.wrap,
            &mut self.search,
            self.truncated,
            self.hosted_chrome,
            active_match,
            &mut self.scroll_to_active,
        );
    }
}

fn html_truncation_notice(source_truncated: bool, reading_truncated: bool) -> Option<String> {
    match (source_truncated, reading_truncated) {
        (true, true) => Some(
            "Showing first 8 MiB of HTML file and first 8,000 rendered blocks — trailing content and search matches are omitted."
                .to_owned(),
        ),
        (true, false) => Some(
            "Showing first 8 MiB of this HTML file — trailing content and search matches are omitted."
                .to_owned(),
        ),
        (false, true) => Some(
            "Rendered HTML document capped at 8,000 blocks — switch to HTML Source to inspect the remaining markup."
                .to_owned(),
        ),
        (false, false) => None,
    }
}
