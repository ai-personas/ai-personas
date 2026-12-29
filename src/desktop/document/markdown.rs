//! Markdown document and message rendering, inline HTML support, Find highlighting, and plates.
use super::edition_links;
use super::inline_media::{
    is_safe_data_image_uri, load_inline_svg_texture, render_prose_image_block,
    render_svg_preview_mat, resolve_local_image_uri, MAX_INLINE_SVG_BYTES,
};
use super::issued_text::{self, Files, Runs};
use super::syntax::{ascii_lower_stack, code_view_sized, decimal_digits, language_label_cow};
use super::tables::{
    render_table_block, table_cell_format, TableCell, TableCellImage, TableState,
};
use super::{
    cached_markdown_events, content_digest, content_digest_128, evict_oldest_entries,
    ContentKey128, MarkdownRenderReport, MarkdownStyle, MarkdownViewOptions, SectionMarkerTone,
    MAX_CACHED_MARKDOWN_BYTES,
};
use crate::desktop::renderers::{chrome_kit, diagram, search_kit};
use crate::desktop::{design, html_view, theme};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Rect, RichText, Stroke, Ui,
};
use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Tag, TagEnd};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const MAX_INLINE_DIAGRAM_BYTES: usize = 128 * 1024;
const MAX_HTML_FRAGMENT_CACHE_ENTRIES: usize = 64;
const MAX_HTML_FRAGMENT_TOTAL_BYTES: usize = 2 * 1024 * 1024;

struct HtmlFragmentEntry {
    fragment: Arc<html_view::PassiveFragment>,
    bytes: usize,
    stamp: u64,
}

#[derive(Default)]
struct HtmlFragmentCache {
    clock: u64,
    total_bytes: usize,
    entries: HashMap<ContentKey128, HtmlFragmentEntry>,
}

fn html_fragment_cache() -> &'static Mutex<HtmlFragmentCache> {
    static CACHE: OnceLock<Mutex<HtmlFragmentCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HtmlFragmentCache::default()))
}

fn cached_html_fragment(html: &str) -> Arc<html_view::PassiveFragment> {
    if html.len() > MAX_CACHED_MARKDOWN_BYTES {
        return Arc::new(html_view::PassiveFragment::parse(html));
    }
    let key = content_digest_128(html);
    {
        let mut guard = html_fragment_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = &mut *guard;
        if let Some(entry) = cache.entries.get_mut(&key) {
            cache.clock = cache.clock.wrapping_add(1);
            entry.stamp = cache.clock;
            return Arc::clone(&entry.fragment);
        }
    }
    let fragment = Arc::new(html_view::PassiveFragment::parse(html));
    let bytes = html.len().saturating_mul(2).saturating_add(256);
    if bytes > MAX_HTML_FRAGMENT_TOTAL_BYTES {
        return fragment;
    }
    let mut guard = html_fragment_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = &mut *guard;
    if let Some(prev) = cache.entries.remove(&key) {
        cache.total_bytes = cache.total_bytes.saturating_sub(prev.bytes);
    }
    if cache.entries.len() >= MAX_HTML_FRAGMENT_CACHE_ENTRIES {
        for evicted in evict_oldest_entries(
            &mut cache.entries,
            |entry| entry.stamp,
            MAX_HTML_FRAGMENT_CACHE_ENTRIES * 3 / 4,
        ) {
            cache.total_bytes = cache.total_bytes.saturating_sub(evicted.bytes);
        }
    }
    if cache.total_bytes.saturating_add(bytes) > MAX_HTML_FRAGMENT_TOTAL_BYTES
        && !cache.entries.is_empty()
    {
        let mut ranked: Vec<(u64, ContentKey128)> = cache
            .entries
            .iter()
            .map(|(&k, v)| (v.stamp, k))
            .collect();
        ranked.sort_unstable_by_key(|&(stamp, _)| stamp);
        for (_, old_key) in ranked {
            if cache.total_bytes.saturating_add(bytes) <= MAX_HTML_FRAGMENT_TOTAL_BYTES {
                break;
            }
            if let Some(old) = cache.entries.remove(&old_key) {
                cache.total_bytes = cache.total_bytes.saturating_sub(old.bytes);
            }
        }
    }
    cache.clock = cache.clock.wrapping_add(1);
    let stamp = cache.clock;
    cache.entries.insert(
        key,
        HtmlFragmentEntry {
            fragment: Arc::clone(&fragment),
            bytes,
            stamp,
        },
    );
    cache.total_bytes = cache.total_bytes.saturating_add(bytes);
    fragment
}

pub fn markdown(ui: &mut Ui, text: &str) {
    markdown_at(ui, text, None);
}

pub fn markdown_at(ui: &mut Ui, text: &str, base: Option<&std::path::Path>) {
    let _ = render_markdown_inner(ui, text, Reading::File(base), MarkdownViewOptions::default());
}

pub fn message_markdown(ui: &mut Ui, text: &str) {
    let _ = render_markdown_inner(ui, text, Reading::Message, MarkdownViewOptions::default());
}

pub(crate) fn markdown_document(
    ui: &mut Ui,
    text: &str,
    base: Option<&std::path::Path>,
    options: MarkdownViewOptions<'_>,
) -> MarkdownRenderReport {
    let (_, report) = render_markdown_inner(ui, text, Reading::File(base), options);
    report
}

/// The reading view interprets Markdown. The transcript uses the submitted
/// string directly, including its line breaks and any formatting characters.
pub fn message_edition(ui: &mut Ui, id: egui::Id, text: &str, start_as_sent: bool) {
    let p = theme::palette(ui);
    let mut literal = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(start_as_sent);
    ui.horizontal_wrapped(|ui| {
        let tab_size = ui
            .style()
            .text_styles
            .get(&egui::TextStyle::Button)
            .map(|f| f.size)
            .filter(|s| s.is_finite() && *s > 0.0_f32)
            .unwrap_or(theme::BUTTON_TEXT);
        let is_literal = literal;
        ui.selectable_value(
            &mut literal,
            false,
            if !is_literal {
                design::semibold("Reading view", tab_size)
            } else {
                design::medium("Reading view", tab_size)
            },
        );
        ui.selectable_value(
            &mut literal,
            true,
            if is_literal {
                design::semibold("As sent", tab_size)
            } else {
                design::medium("As sent", tab_size)
            },
        );
        if literal {
            ui.small(format!("{} UTF-8 bytes", text.len()));
            if ui.small_button("Copy exact text").clicked() {
                ui.ctx().copy_text(text.to_owned());
            }
        }
    });
    ui.data_mut(|d| d.insert_temp(id, literal));
    if literal {
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .inner_margin(8)
            .corner_radius(6)
            .show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt(id.with("lines"))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).monospace())
                                .selectable(true)
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    });
            });
    } else {
        message_markdown(ui, text);
    }
}

enum Reading<'a> {
    File(Option<&'a std::path::Path>),
    Message,
    Issued(std::ops::Range<usize>, Files<'a>),
}

/// Parse the whole document (reference definitions may be in another section).
/// Issued documents have no local base, remote actions or executable content.
/// Return only an index into this edition's file list; opening requires a
/// fresh read by the delivery desk. No other destination is actionable.
pub(crate) fn issued_section(
    ui: &mut Ui,
    text: &str,
    section: std::ops::Range<usize>,
    files: Files<'_>,
) -> Option<usize> {
    render_markdown_inner(
        ui,
        text,
        Reading::Issued(section, files),
        MarkdownViewOptions::default(),
    )
    .0
}

fn paint_markdown_rule(ui: &mut Ui, p: theme::Palette, style: MarkdownStyle) {
    let scale = style.scale();
    ui.add_space(6.0_f32 * scale);
    let avail = ui.available_width().max(20.0_f32);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(avail, 8.0_f32 * scale), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, p.hairline),
    );
    ui.add_space(6.0_f32 * scale);
}

fn paint_heading_underline(ui: &mut Ui, p: theme::Palette, style: MarkdownStyle) {
    let scale = style.scale();
    let avail = ui.available_width().max(16.0_f32);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(avail, 4.0_f32 * scale), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, p.hairline),
    );
    let cap_end = (rect.left() + 42.0_f32 * scale).min(rect.right());
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(cap_end, y)],
        Stroke::new(1.75_f32, p.accent.gamma_multiply(0.75_f32)),
    );
}

pub(super) fn paint_vector_checkbox(
    painter: &egui::Painter,
    rect: Rect,
    checked: bool,
    p: theme::Palette,
    dark: bool,
) {
    let radius = CornerRadius::same(3);
    if checked {
        let fill = if dark {
            Color32::from_rgb(46, 152, 98)
        } else {
            p.green
        };
        painter.rect_filled(rect, radius, fill);
        let w = rect.width();
        let h = rect.height();
        let p0 = egui::pos2(rect.left() + w * 0.23_f32, rect.top() + h * 0.53_f32);
        let p1 = egui::pos2(rect.left() + w * 0.43_f32, rect.top() + h * 0.73_f32);
        let p2 = egui::pos2(rect.left() + w * 0.77_f32, rect.top() + h * 0.29_f32);
        let stroke = Stroke::new((w * 0.14_f32).clamp(1.4_f32, 2.2_f32), Color32::WHITE);
        painter.add(egui::Shape::line(vec![p0, p1, p2], stroke));
    } else {
        painter.rect_filled(rect, radius, p.field);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.25_f32, p.border),
            egui::StrokeKind::Inside,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListItemPrefix {
    Bullet { depth: usize },
    Ordered { depth: usize, number: u64 },
    Checkbox { depth: usize, checked: bool },
    Continuation { depth: usize },
}

impl ListItemPrefix {
    fn depth(self) -> usize {
        match self {
            Self::Bullet { depth }
            | Self::Ordered { depth, .. }
            | Self::Checkbox { depth, .. }
            | Self::Continuation { depth } => depth,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct InlineHtmlStyle {
    pub(super) sup: usize,
    pub(super) sub: usize,
    pub(super) kbd: usize,
    pub(super) mark: usize,
    pub(super) underline: usize,
    pub(super) strong: usize,
    pub(super) em: usize,
    pub(super) strike: usize,
    pub(super) code: usize,
}

impl InlineHtmlStyle {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Clone, PartialEq, Eq)]
enum InlineTarget<'a> {
    Plain,
    IssuedFile(usize),
    WebLink(Cow<'a, str>),
    PassiveLink(Cow<'a, str>),
}

#[derive(Default)]
pub(super) struct InlineParagraph<'a> {
    segments: Vec<(InlineTarget<'a>, egui::text::LayoutJob)>,
    list_prefix: Option<ListItemPrefix>,
}

impl<'a> InlineParagraph<'a> {
    pub(super) fn segments_empty(&self) -> bool {
        self.segments.iter().all(|(_, job)| job.is_empty())
    }

    fn is_empty(&self) -> bool {
        self.segments_empty() && !matches!(self.list_prefix, Some(ListItemPrefix::Checkbox { .. }))
    }

    fn set_halign(&mut self, halign: Align) {
        for (_, job) in &mut self.segments {
            job.halign = halign;
        }
    }

    fn part(&mut self, target: InlineTarget<'a>) -> &mut egui::text::LayoutJob {
        if self.segments.last().is_none_or(|(last, _)| *last != target) {
            self.segments.push((target, egui::text::LayoutJob::default()));
        }
        &mut self.segments.last_mut().expect("just added or matched").1
    }

    fn has_external_links(&self) -> bool {
        self.segments.iter().any(|(target, job)| {
            !job.is_empty()
                && matches!(
                    target,
                    InlineTarget::WebLink(_) | InlineTarget::PassiveLink(_)
                )
        })
    }

    fn into_runs(self) -> Runs<egui::text::LayoutJob> {
        let mut runs = Runs::<egui::text::LayoutJob>::default();
        for (target, job) in self.segments {
            if job.is_empty() {
                continue;
            }
            let bound = match target {
                InlineTarget::IssuedFile(idx) => Some(idx),
                _ => None,
            };
            let dst = runs.part(bound);
            if dst.is_empty() {
                *dst = job;
            } else {
                for sec in job.sections {
                    let slice = &job.text[sec.byte_range];
                    dst.append(slice, sec.leading_space, sec.format);
                }
            }
        }
        runs
    }

    fn show(self, ui: &mut Ui, files: &[(String, String)]) -> Option<usize> {
        if self.segments_empty() {
            return None;
        }
        if !self.has_external_links() {
            return self.into_runs().show(ui, files, Into::into);
        }
        let mut follow = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            for (target, job) in self.segments {
                if job.is_empty() {
                    continue;
                }
                match target {
                    InlineTarget::Plain => {
                        ui.add(egui::Label::new(job).wrap().selectable(true));
                    }
                    InlineTarget::IssuedFile(idx) => {
                        if let Some((path, reference)) = files.get(idx) {
                            if ui
                                .add(egui::Link::new(job))
                                .on_hover_text(format!(
                                    "Inspect in this edition\n{path}\n{reference}"
                                ))
                                .clicked()
                            {
                                follow = Some(idx);
                            }
                        } else {
                            ui.add(egui::Label::new(job).wrap().selectable(true));
                        }
                    }
                    InlineTarget::WebLink(url) => {
                        let url_str = url.as_ref();
                        let resp = ui.add(egui::Link::new(job));
                        resp.context_menu(|ui| {
                            if ui.button("Copy link URL").clicked() {
                                ui.ctx().copy_text(url_str.to_owned());
                                ui.close();
                            }
                        });
                        if resp.clicked_with_open_in_background() {
                            if let Some(validated) = validated_external_http_url(url_str) {
                                ui.ctx().open_url(egui::OpenUrl {
                                    url: validated,
                                    new_tab: true,
                                });
                            }
                        } else if resp.clicked() {
                            if let Some(validated) = validated_external_http_url(url_str) {
                                ui.ctx().open_url(egui::OpenUrl {
                                    url: validated,
                                    new_tab: false,
                                });
                            }
                        }
                        resp.on_hover_text(url_str);
                    }
                    InlineTarget::PassiveLink(url) => {
                        let resp = ui.add(egui::Label::new(job).wrap().selectable(true));
                        if !url.is_empty() {
                            resp.on_hover_text(url.as_ref());
                        }
                    }
                }
            }
        });
        follow
    }

    pub(super) fn show_cell(
        mut self,
        ui: &mut Ui,
        width: f32,
        col_align: Align,
        files: &[(String, String)],
    ) -> Option<usize> {
        self.set_halign(col_align);
        if !self.has_external_links() {
            return self.into_runs().show_cell(ui, width, files, Into::into);
        }
        ui.with_layout(egui::Layout::top_down(col_align), |ui| {
            ui.set_max_width(width);
            self.show(ui, files)
        })
        .inner
    }
}

fn alert_style(kind: BlockQuoteKind, p: theme::Palette) -> (&'static str, Color32) {
    match kind {
        BlockQuoteKind::Note => ("NOTE", Color32::from_rgb(96, 156, 224)),
        BlockQuoteKind::Tip => ("TIP", theme::GREEN),
        BlockQuoteKind::Important => ("IMPORTANT", Color32::from_rgb(166, 134, 218)),
        BlockQuoteKind::Warning => ("WARNING", p.amber),
        BlockQuoteKind::Caution => ("CAUTION", Color32::from_rgb(228, 108, 102)),
    }
}

pub(super) fn math_colors(p: theme::Palette, dark: bool) -> (Color32, Color32, Color32) {
    let seed = Color32::from_rgb(104, 152, 224);
    let bg = p
        .field
        .lerp_to_gamma(seed, if dark { 0.14_f32 } else { 0.085_f32 });
    let fg = p.ink_on(
        if dark {
            Color32::from_rgb(176, 212, 250)
        } else {
            theme::BLUE
        },
        bg,
    );
    let rail = p.ink(seed);
    (bg, fg, rail)
}

fn strong_ink(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(255, 253, 248)
    } else {
        Color32::from_rgb(10, 11, 9)
    }
}

pub(super) fn body_ink(p: theme::Palette, dark: bool, is_strong: bool) -> Color32 {
    if is_strong {
        strong_ink(dark)
    } else {
        p.text
    }
}

fn parse_frontmatter_entries(raw: &str) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let item = trim_yaml_quotes(item.trim());
            if let Some((_, val)) = entries.last_mut() {
                if val.is_empty() {
                    val.push_str(item);
                } else {
                    val.push_str(", ");
                    val.push_str(item);
                }
                continue;
            }
        }
        if let Some((key, rest)) = trimmed.split_once(':') {
            let key = key.trim();
            if !key.is_empty() {
                let val = trim_yaml_quotes(rest.trim()).to_owned();
                entries.push((key.to_owned(), val));
            }
        } else if let Some((_, val)) = entries.last_mut() {
            if !val.is_empty() {
                val.push(' ');
            }
            val.push_str(trimmed);
        }
    }
    entries
}

fn trim_yaml_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn count_frontmatter_entries(raw: &str) -> usize {
    let mut count = 0_usize;
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if count > 0 && trimmed.starts_with("- ") {
            continue;
        }
        if let Some((key, _)) = trimmed.split_once(':') {
            if !key.trim().is_empty() {
                count += 1;
            }
        }
    }
    count
}

fn render_frontmatter_card(
    ui: &mut Ui,
    raw: &str,
    meta_index: usize,
    p: theme::Palette,
    dark: bool,
    style: MarkdownStyle,
) {
    let scale = style.scale();
    let mono_scale = style.mono_scale();
    let entry_count = count_frontmatter_entries(raw);
    let header_label = if entry_count == 0 {
        Cow::Borrowed("FRONTMATTER")
    } else {
        Cow::Owned(format!(
            "FRONTMATTER  ·  {} {}",
            entry_count,
            if entry_count == 1 { "field" } else { "fields" }
        ))
    };
    let card = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0_f32));
            egui::CollapsingHeader::new(
                design::mono_bold(
                    header_label.as_ref(),
                    (10.5_f32 * mono_scale).clamp(8.5_f32, 24.0_f32),
                )
                .color(p.muted),
            )
            .id_salt(("md-frontmatter", meta_index, raw.len()))
            .default_open(false)
            .show(ui, |ui| {
                let entries = parse_frontmatter_entries(raw);
                ui.add_space(3.0_f32 * scale);
                if entries.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(raw.trim())
                                .monospace()
                                .size((11.5_f32 * mono_scale).clamp(9.0_f32, 26.0_f32))
                                .color(p.muted),
                        )
                        .wrap()
                        .selectable(true),
                    );
                } else {
                    let max_key = entries
                        .iter()
                        .map(|(k, _)| k.chars().count())
                        .max()
                        .unwrap_or(6)
                        .clamp(6, 22);
                    let key_w = (max_key as f32 * 7.6_f32 * mono_scale + 12.0_f32 * scale)
                        .clamp(64.0_f32 * scale, 180.0_f32 * scale);
                    for (key, val) in &entries {
                        ui.horizontal_top(|ui| {
                            ui.add_sized(
                                [key_w, 18.0_f32 * scale],
                                egui::Label::new(
                                    design::mono_bold(
                                        key.as_str(),
                                        (11.0_f32 * mono_scale).clamp(8.5_f32, 24.0_f32),
                                    )
                                    .color(p.ink_on(p.accent, p.field)),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if val.is_empty() { "—" } else { val.as_str() })
                                        .size(style.table_body_size())
                                        .color(p.text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    }
                }
            });
        });
    design::specimen_card_chrome(ui.painter(), card.response.rect, 6.0_f32, None, p, dark);
    ui.add_space(6.0_f32 * scale);
}

fn find_matches_ci(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    search_kit::find_matches_ci(haystack, needle)
}

#[allow(clippy::too_many_arguments)]
fn append_with_find(
    job: &mut egui::text::LayoutJob,
    text: &str,
    base_fmt: egui::TextFormat,
    query: &str,
    active_match: usize,
    match_counter: &mut usize,
    hit_active: &mut bool,
    p: theme::Palette,
    dark: bool,
) {
    if query.is_empty() || text.is_empty() {
        job.append(text, 0.0_f32, base_fmt);
        return;
    }
    let spans = find_matches_ci(text, query);
    if spans.is_empty() {
        job.append(text, 0.0_f32, base_fmt);
        return;
    }
    let mut cursor = 0_usize;
    for (start, end) in spans {
        if start > cursor {
            job.append(&text[cursor..start], 0.0_f32, base_fmt.clone());
        }
        let is_active = *match_counter == active_match;
        *match_counter += 1;
        if is_active {
            *hit_active = true;
        }
        // Use calibrated find highlight colors directly on Pass 1 so MarkdownDocView
        // avoids re-shaping every matching prose/heading/table galley on Pass 2.
        let bg = if dark {
            if is_active {
                Color32::from_rgb(236, 182, 86)
            } else {
                Color32::from_rgb(112, 84, 42)
            }
        } else if is_active {
            Color32::from_rgb(245, 194, 78)
        } else {
            Color32::from_rgb(248, 224, 152)
        };
        let fg = if is_active {
            p.ink_on(Color32::from_rgb(20, 19, 16), bg)
        } else if dark {
            p.ink_on(Color32::from_rgb(255, 249, 238), bg)
        } else {
            p.ink_on(p.text, bg)
        };
        let mut hl_fmt = base_fmt.clone();
        hl_fmt.background = bg;
        hl_fmt.color = fg;
        if hl_fmt.line_height.is_some() && hl_fmt.valign == Align::BOTTOM {
            hl_fmt.line_height = None;
            hl_fmt.valign = Align::TOP;
        }
        hl_fmt.expand_bg = hl_fmt.expand_bg.max(if is_active { 1.0_f32 } else { 0.75_f32 });
        job.append(&text[start..end], 0.0_f32, hl_fmt);
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0_f32, base_fmt);
    }
}

fn validated_external_http_url(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    Some(parsed.into())
}

fn current_inline_target<'a>(
    bound: Option<usize>,
    active_link: Option<&(Cow<'a, str>, bool)>,
    is_issued: bool,
    preserve_lines: bool,
) -> InlineTarget<'a> {
    if let Some(idx) = bound {
        return InlineTarget::IssuedFile(idx);
    }
    if let Some((url, _)) = active_link {
        let url_str = url.as_ref();
        if !is_issued
            && validated_external_http_url(url_str).is_some()
            && (!preserve_lines || edition_links::target(url_str).is_none())
        {
            return InlineTarget::WebLink(url.clone());
        }
        return InlineTarget::PassiveLink(url.clone());
    }
    InlineTarget::Plain
}

fn strip_html_comments(input: &str) -> Cow<'_, str> {
    if !input.contains("<!--") {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn decode_basic_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            if semi <= 12 {
                let ent = &after[..semi];
                let decoded: Option<Cow<'static, str>> = match ent {
                    "amp" => Some(Cow::Borrowed("&")),
                    "lt" => Some(Cow::Borrowed("<")),
                    "gt" => Some(Cow::Borrowed(">")),
                    "quot" => Some(Cow::Borrowed("\"")),
                    "apos" => Some(Cow::Borrowed("'")),
                    "nbsp" => Some(Cow::Borrowed(" ")),
                    "mdash" => Some(Cow::Borrowed("—")),
                    "ndash" => Some(Cow::Borrowed("–")),
                    "hellip" => Some(Cow::Borrowed("…")),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        u32::from_str_radix(&ent[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| Cow::Owned(c.to_string()))
                    }
                    _ if ent.starts_with('#') => ent[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| Cow::Owned(c.to_string())),
                    _ => None,
                };
                if let Some(val) = decoded {
                    out.push_str(&val);
                    rest = &after[semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn find_tag_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0_usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_ci_tag(haystack: &str, needle_ascii: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle_ascii.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    let mut i = 0_usize;
    while i + nb.len() <= hb.len() {
        if hb[i..i + nb.len()].eq_ignore_ascii_case(nb)
            && matches!(
                hb.get(i + nb.len()).copied(),
                Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
            )
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_html_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let nb = name.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    while i < len {
        let iter_start = i;
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let attr_name = &bytes[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val_slice = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len || bytes[i] == b'>' {
                None
            } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < len {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let val = attrs[val_start..i].trim_end_matches('/');
                Some(val)
            }
        } else {
            None
        };
        if !attr_name.is_empty() && attr_name.eq_ignore_ascii_case(nb) {
            return val_slice.map(decode_basic_html_entities);
        }
        if i <= iter_start {
            i += 1;
        }
    }
    None
}

fn has_html_bool_attr(attrs: &str, name: &str) -> bool {
    let bytes = attrs.as_bytes();
    let nb = name.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    while i < len {
        let iter_start = i;
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let attr_name = &bytes[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && bytes[i] != b'>' {
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let q = bytes[i];
                    i += 1;
                    while i < len && bytes[i] != q {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                } else {
                    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                }
            }
        }
        if !attr_name.is_empty() && attr_name.eq_ignore_ascii_case(nb) {
            return true;
        }
        if i <= iter_start {
            i += 1;
        }
    }
    false
}

/// Extract all non-empty `src` attribute values from `<img ...>` tags inside an
/// HTML fragment (case-insensitive) for local image cache invalidation.
pub(super) fn extract_html_img_srcs(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(pos) = find_ci_tag(rest, "<img") {
        let tail = &rest[pos..];
        let Some(end) = find_tag_end(tail) else {
            break;
        };
        let attrs = &tail[4..end];
        if let Some(src) = extract_html_attr(attrs, "src") {
            let trimmed = src.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
        rest = &tail[end + 1..];
    }
    out
}

fn strip_html_tags_to_text(html: &str) -> String {
    let no_comments = strip_html_comments(html);
    let mut out = String::with_capacity(no_comments.len());
    let mut rest = no_comments.as_ref();
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt..];
        if let Some(gt) = find_tag_end(after) {
            rest = &after[gt + 1..];
        } else {
            out.push_str(after);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    let decoded = decode_basic_html_entities(&out);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_known_html_tag(lower_name: &str) -> bool {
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

enum InlineHtmlAction<'a> {
    Consumed,
    LineBreak,
    Rule,
    Image { src: String, alt: String },
    OpenLink(String),
    CloseLink,
    OpenDetails { open: bool },
    CloseDetails,
    Literal(&'a str),
}

fn classify_inline_html<'a>(raw: &'a str, html: &mut InlineHtmlStyle) -> InlineHtmlAction<'a> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return InlineHtmlAction::Consumed;
    }
    if trimmed.starts_with("<!--") || trimmed.starts_with("<!") || trimmed.starts_with("<?") {
        return InlineHtmlAction::Consumed;
    }
    if !(trimmed.starts_with('<') && trimmed.ends_with('>')) {
        return InlineHtmlAction::Literal(raw);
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
        return InlineHtmlAction::Literal(raw);
    }
    let raw_name = &rest[..name_end];
    if !raw_name.as_bytes()[0].is_ascii_alphabetic() {
        return InlineHtmlAction::Literal(raw);
    }
    let attrs_raw = &rest[name_end..];
    // Tag name must be followed by end-of-tag, whitespace, or `/`.
    if !attrs_raw.is_empty()
        && !attrs_raw.starts_with(|c: char| c.is_ascii_whitespace() || c == '/')
    {
        return InlineHtmlAction::Literal(raw);
    }
    let self_closing = !is_closing && attrs_raw.trim_end().ends_with('/');
    let mut lower_buf = [0_u8; 16];
    for (dst, &src) in lower_buf.iter_mut().zip(raw_name.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&lower_buf[..name_end]).unwrap_or("");
    if !is_known_html_tag(lower) {
        return InlineHtmlAction::Literal(raw);
    }
    // Preserve uppercase single-letter type parameters like `<S>`, `<B>`, `<I>`, `<P>`, `<U>`, `<A>`, `<Q>`
    // when written without attributes in prose (e.g. `Box<S>`, `Arc<A>`, `Pin<P>`).
    if raw_name.len() == 1
        && raw_name.as_bytes()[0].is_ascii_uppercase()
        && !is_closing
        && !self_closing
        && attrs_raw.trim().is_empty()
    {
        return InlineHtmlAction::Literal(raw);
    }

    let toggle = |counter: &mut usize| {
        if is_closing {
            *counter = counter.saturating_sub(1);
        } else if !self_closing {
            *counter += 1;
        }
    };

    match lower {
        "br" => {
            if is_closing {
                InlineHtmlAction::Consumed
            } else {
                InlineHtmlAction::LineBreak
            }
        }
        "hr" => {
            if is_closing {
                InlineHtmlAction::Consumed
            } else {
                InlineHtmlAction::Rule
            }
        }
        "img" => {
            if is_closing {
                InlineHtmlAction::Consumed
            } else if let Some(src) = extract_html_attr(attrs_raw, "src") {
                let src = src.trim().to_owned();
                if src.is_empty() {
                    InlineHtmlAction::Consumed
                } else {
                    let alt = extract_html_attr(attrs_raw, "alt").unwrap_or_default();
                    InlineHtmlAction::Image { src, alt }
                }
            } else {
                InlineHtmlAction::Consumed
            }
        }
        "a" => {
            if is_closing {
                InlineHtmlAction::CloseLink
            } else if let Some(href) = extract_html_attr(attrs_raw, "href") {
                let href = href.trim().to_owned();
                if href.is_empty() {
                    InlineHtmlAction::Consumed
                } else {
                    InlineHtmlAction::OpenLink(href)
                }
            } else {
                InlineHtmlAction::Consumed
            }
        }
        "sup" => {
            toggle(&mut html.sup);
            InlineHtmlAction::Consumed
        }
        "sub" => {
            toggle(&mut html.sub);
            InlineHtmlAction::Consumed
        }
        "kbd" => {
            toggle(&mut html.kbd);
            InlineHtmlAction::Consumed
        }
        "mark" => {
            toggle(&mut html.mark);
            InlineHtmlAction::Consumed
        }
        "u" | "ins" => {
            toggle(&mut html.underline);
            InlineHtmlAction::Consumed
        }
        "b" | "strong" => {
            toggle(&mut html.strong);
            InlineHtmlAction::Consumed
        }
        "i" | "em" => {
            toggle(&mut html.em);
            InlineHtmlAction::Consumed
        }
        "s" | "del" | "strike" => {
            toggle(&mut html.strike);
            InlineHtmlAction::Consumed
        }
        "code" | "tt" | "samp" => {
            toggle(&mut html.code);
            InlineHtmlAction::Consumed
        }
        "details" => {
            if is_closing {
                InlineHtmlAction::CloseDetails
            } else {
                InlineHtmlAction::OpenDetails {
                    open: has_html_bool_attr(attrs_raw, "open"),
                }
            }
        }
        _ => InlineHtmlAction::Consumed,
    }
}

fn is_standalone_hr_html(cleaned: &str) -> bool {
    let Some(inner) = cleaned
        .trim()
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map(str::trim)
    else {
        return false;
    };
    inner
        .as_bytes()
        .get(..2)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"hr"))
        && inner
            .as_bytes()
            .get(2)
            .is_none_or(|&b| b.is_ascii_whitespace() || b == b'/')
        && !inner.contains('<')
}

fn parse_standalone_html_img(cleaned: &str) -> Option<(String, String)> {
    // Recognize standalone `<img ...>` or `<p|div|center|figure|a ...><img ...></...>` blocks.
    let img_start = find_ci_tag(cleaned, "<img")?;
    let img_tail = &cleaned[img_start..];
    let img_end = find_tag_end(img_tail)?;
    let img_tag = &img_tail[..=img_end];
    let before = &cleaned[..img_start];
    let after = &img_tail[img_end + 1..];
    // Ensure there is no visible text or second `<img>` outside wrapper tags.
    if find_ci_tag(after, "<img").is_some()
        || !strip_html_tags_to_text(before).is_empty()
        || !strip_html_tags_to_text(after).is_empty()
    {
        return None;
    }
    let attrs = &img_tag[4..img_tag.len() - 1];
    let src = extract_html_attr(attrs, "src")?.trim().to_owned();
    if src.is_empty() {
        return None;
    }
    let alt = extract_html_attr(attrs, "alt").unwrap_or_default();
    Some((src, alt))
}

struct DetailsFrame {
    open: bool,
    slot: Option<egui::layers::ShapeIdx>,
    top_y: f32,
    card_left: f32,
    card_right: f32,
}

#[allow(clippy::too_many_arguments)]
fn open_details_frame(
    ui: &mut Ui,
    details_index: &mut usize,
    parent_hidden: bool,
    default_open: bool,
    summary_text: &str,
    quote_depth: usize,
    nesting_depth: usize,
    p: theme::Palette,
    dark: bool,
    style: MarkdownStyle,
) -> DetailsFrame {
    *details_index += 1;
    if parent_hidden {
        return DetailsFrame {
            open: false,
            slot: None,
            top_y: 0.0_f32,
            card_left: 0.0_f32,
            card_right: 0.0_f32,
        };
    }
    let scale = style.scale();
    let details_id = ui.id().with(("md-details", *details_index));
    let mut open = ui
        .data(|d| d.get_temp::<bool>(details_id))
        .unwrap_or(default_open);
    let quote_indent = (quote_depth as f32) * style.quote_indent_step();
    let quote_right = if quote_depth > 0 {
        10.0_f32 * scale
    } else {
        0.0_f32
    };
    let nest_indent = (nesting_depth as f32) * 12.0_f32 * scale;
    let nest_right = (nesting_depth as f32) * 10.0_f32 * scale;
    let left_indent = quote_indent + nest_indent;
    let right_pad = quote_right + nest_right;

    let card_left = ui.max_rect().left() + left_indent;
    let card_right = (ui.max_rect().right() - right_pad).max(card_left + 48.0_f32);
    let card_w = (card_right - card_left).max(48.0_f32);

    ui.add_space(3.0_f32 * scale);
    let slot = ui.painter().add(egui::Shape::Noop);
    let top_y = ui.cursor().top();
    let hover_slot = ui.painter().add(egui::Shape::Noop);

    let title = if summary_text.trim().is_empty() {
        "Details"
    } else {
        summary_text.trim()
    };

    let header_rect = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0_f32;
            if left_indent > 0.0_f32 {
                ui.add_space(left_indent);
            }
            ui.allocate_ui_with_layout(
                egui::vec2(card_w, 0.0_f32),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(card_w);
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0_f32;
                                let tri_box = (14.0_f32 * scale).clamp(11.0_f32, 22.0_f32);
                                let line_h = (style.body_size * 1.25_f32).max(tri_box);
                                let (tri_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(tri_box, line_h),
                                    egui::Sense::hover(),
                                );
                                let cx = tri_rect.center().x;
                                let cy = tri_rect.top() + line_h * 0.50_f32;
                                let r = (3.6_f32 * scale).clamp(2.5_f32, 6.0_f32);
                                let pts = if open {
                                    vec![
                                        egui::pos2(cx - r, cy - r * 0.55_f32),
                                        egui::pos2(cx + r, cy - r * 0.55_f32),
                                        egui::pos2(cx, cy + r * 0.75_f32),
                                    ]
                                } else {
                                    vec![
                                        egui::pos2(cx - r * 0.55_f32, cy - r),
                                        egui::pos2(cx + r * 0.75_f32, cy),
                                        egui::pos2(cx - r * 0.55_f32, cy + r),
                                    ]
                                };
                                let tri_color = if open { p.accent } else { p.muted };
                                ui.painter().add(egui::Shape::convex_polygon(
                                    pts,
                                    tri_color,
                                    Stroke::NONE,
                                ));
                                ui.add_space(6.0_f32 * scale);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(
                                            title,
                                            (style.body_size * 0.92_f32).clamp(11.0_f32, 24.0_f32),
                                        )
                                        .color(if open { strong_ink(dark) } else { p.text }),
                                    )
                                    .wrap()
                                    .selectable(false),
                                );
                            });
                        })
                        .response
                        .rect
                },
            )
            .inner
        })
        .inner;

    let interact_rect = Rect::from_min_max(
        egui::pos2(card_left, header_rect.top()),
        egui::pos2(card_right, header_rect.bottom()),
    );
    let resp = ui.interact(interact_rect, details_id.with("hdr"), egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let hover_corners = if open {
            CornerRadius {
                nw: 5,
                ne: 5,
                sw: 0,
                se: 0,
            }
        } else {
            CornerRadius::same(5)
        };
        ui.painter().set(
            hover_slot,
            egui::epaint::RectShape::filled(
                interact_rect.shrink(1.0_f32),
                hover_corners,
                p.hover.gamma_multiply(0.55_f32),
            ),
        );
    }
    if resp.clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_temp(details_id, open));
    }

    if open {
        let sep_y = ui.cursor().top();
        ui.painter().line_segment(
            [
                egui::pos2(card_left + 1.0_f32, sep_y),
                egui::pos2(card_right - 1.0_f32, sep_y),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );
        ui.add_space(6.0_f32 * scale);
    }

    DetailsFrame {
        open,
        slot: Some(slot),
        top_y,
        card_left,
        card_right,
    }
}

fn close_details_frame(
    ui: &mut Ui,
    frame: DetailsFrame,
    p: theme::Palette,
    dark: bool,
    style: MarkdownStyle,
) {
    let Some(slot) = frame.slot else {
        return;
    };
    let scale = style.scale();
    if frame.open {
        ui.add_space(6.0_f32 * scale);
    }
    let bottom_y = ui.cursor().top().max(frame.top_y + 24.0_f32 * scale);
    let card_rect = Rect::from_min_max(
        egui::pos2(frame.card_left, frame.top_y),
        egui::pos2(frame.card_right, bottom_y),
    );
    let fill = if frame.open {
        p.panel
            .lerp_to_gamma(p.field, if dark { 0.80_f32 } else { 0.85_f32 })
    } else {
        p.field
    };
    let border = if frame.open { p.border } else { p.hairline };
    let corners = CornerRadius::same(6);
    ui.painter().set(
        slot,
        egui::Shape::Vec(vec![
            egui::epaint::RectShape::filled(card_rect, corners, fill).into(),
            egui::epaint::RectShape::stroke(
                card_rect,
                corners,
                Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            )
            .into(),
        ]),
    );
    ui.add_space(5.0_f32 * scale);
}

#[allow(clippy::too_many_arguments)]
fn render_html_body_chunk(
    ui: &mut Ui,
    chunk: &str,
    base: Option<&std::path::Path>,
    quote_depth: usize,
    details_depth: usize,
    query_lower: &str,
    match_counter: &mut usize,
    html_block_index: &mut usize,
    p: theme::Palette,
    style: MarkdownStyle,
) {
    let trimmed = chunk.trim();
    if trimmed.is_empty() {
        return;
    }
    let scale = style.scale();
    let left_indent =
        (quote_depth as f32) * style.quote_indent_step() + (details_depth as f32) * 12.0_f32 * scale;
    let right_pad = (if quote_depth > 0 {
        10.0_f32 * scale
    } else {
        0.0_f32
    }) + (if details_depth > 0 {
        12.0_f32 * scale
    } else {
        0.0_f32
    });

    if is_standalone_hr_html(trimmed) {
        if left_indent > 0.0_f32 {
            let max_w = (ui.available_width() - left_indent - right_pad).max(60.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                ui.add_space(left_indent);
                ui.vertical(|ui| {
                    ui.set_width(max_w);
                    paint_markdown_rule(ui, p, style);
                });
            });
        } else {
            paint_markdown_rule(ui, p, style);
        }
        return;
    }

    if let Some((src, alt)) = parse_standalone_html_img(trimmed) {
        if render_prose_image_block(
            ui,
            &src,
            &alt,
            base,
            quote_depth,
            details_depth,
            style,
            p,
        ) {
            ui.add_space(4.0_f32 * scale);
            return;
        }
    }

    let frag = cached_html_fragment(trimmed);
    if frag.is_empty() {
        return;
    }
    *html_block_index += 1;
    if !query_lower.is_empty() {
        *match_counter += frag.count_matches(query_lower);
    }
    let salt = *html_block_index;
    if left_indent > 0.0_f32 {
        let max_w = (ui.available_width() - left_indent - right_pad).max(80.0_f32);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0_f32;
            ui.add_space(left_indent);
            ui.vertical(|ui| {
                ui.set_width(max_w);
                frag.show(ui, query_lower, salt);
            });
        });
    } else {
        frag.show(ui, query_lower, salt);
    }
    ui.add_space(3.0_f32 * scale);
}

#[allow(clippy::too_many_arguments)]
fn process_html_block(
    ui: &mut Ui,
    raw: &str,
    details_stack: &mut Vec<DetailsFrame>,
    details_index: &mut usize,
    base: Option<&std::path::Path>,
    quote_depth: usize,
    query_lower: &str,
    match_counter: &mut usize,
    html_block_index: &mut usize,
    p: theme::Palette,
    dark: bool,
    style: MarkdownStyle,
) {
    let cleaned_cow = strip_html_comments(raw);
    let mut rest = cleaned_cow.as_ref();
    while !rest.trim().is_empty() {
        let next_open = find_ci_tag(rest, "<details");
        let next_close = find_ci_tag(rest, "</details");
        match (next_open, next_close) {
            (None, None) => {
                if !details_stack.iter().any(|d| !d.open) {
                    render_html_body_chunk(
                        ui,
                        rest,
                        base,
                        quote_depth,
                        details_stack.len(),
                        query_lower,
                        match_counter,
                        html_block_index,
                        p,
                        style,
                    );
                }
                break;
            }
            (Some(o), Some(c)) if c <= o => {
                let before = &rest[..c];
                if !before.trim().is_empty() && !details_stack.iter().any(|d| !d.open) {
                    render_html_body_chunk(
                        ui,
                        before,
                        base,
                        quote_depth,
                        details_stack.len(),
                        query_lower,
                        match_counter,
                        html_block_index,
                        p,
                        style,
                    );
                }
                let close_slice = &rest[c..];
                if let Some(close_end) = find_tag_end(close_slice) {
                    rest = &close_slice[close_end + 1..];
                } else {
                    rest = "";
                }
                if let Some(frame) = details_stack.pop() {
                    close_details_frame(ui, frame, p, dark, style);
                }
            }
            (Some(o), _) => {
                let before = &rest[..o];
                if !before.trim().is_empty() && !details_stack.iter().any(|d| !d.open) {
                    render_html_body_chunk(
                        ui,
                        before,
                        base,
                        quote_depth,
                        details_stack.len(),
                        query_lower,
                        match_counter,
                        html_block_index,
                        p,
                        style,
                    );
                }
                let tag_slice = &rest[o..];
                let Some(tag_end) = find_tag_end(tag_slice) else {
                    break;
                };
                let attrs = &tag_slice["<details".len()..tag_end];
                let default_open = has_html_bool_attr(attrs, "open");
                let mut after_open = &tag_slice[tag_end + 1..];
                let mut summary_text = String::new();
                // Extract `<summary>...</summary>` if present before nested `<details` or `</details>`.
                let bound_limit = find_ci_tag(after_open, "<details")
                    .into_iter()
                    .chain(find_ci_tag(after_open, "</details"))
                    .min()
                    .unwrap_or(after_open.len());
                let search_window = &after_open[..bound_limit];
                if let Some(sum_start) = find_ci_tag(search_window, "<summary") {
                    if search_window[..sum_start].trim().is_empty() {
                        let sum_slice = &search_window[sum_start..];
                        if let Some(sum_open_end) = find_tag_end(sum_slice) {
                            let inner_start = sum_start + sum_open_end + 1;
                            let remaining = &search_window[inner_start..];
                            if let Some(sum_close) = find_ci_tag(remaining, "</summary") {
                                let raw_summary = &remaining[..sum_close];
                                summary_text = strip_html_tags_to_text(raw_summary);
                                let close_slice = &after_open[inner_start + sum_close..];
                                if let Some(close_end) = find_tag_end(close_slice) {
                                    after_open = &close_slice[close_end + 1..];
                                } else {
                                    after_open = "";
                                }
                            }
                        }
                    }
                }
                let parent_hidden = details_stack.iter().any(|d| !d.open);
                let nesting_depth = details_stack.len();
                let frame = open_details_frame(
                    ui,
                    details_index,
                    parent_hidden,
                    default_open,
                    &summary_text,
                    quote_depth,
                    nesting_depth,
                    p,
                    dark,
                    style,
                );
                details_stack.push(frame);
                rest = after_open;
            }
            (None, Some(c)) => {
                let before = &rest[..c];
                if !before.trim().is_empty() && !details_stack.iter().any(|d| !d.open) {
                    render_html_body_chunk(
                        ui,
                        before,
                        base,
                        quote_depth,
                        details_stack.len(),
                        query_lower,
                        match_counter,
                        html_block_index,
                        p,
                        style,
                    );
                }
                let close_slice = &rest[c..];
                if let Some(close_end) = find_tag_end(close_slice) {
                    rest = &close_slice[close_end + 1..];
                } else {
                    rest = "";
                }
                if let Some(frame) = details_stack.pop() {
                    close_details_frame(ui, frame, p, dark, style);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeBlockPreviewKind {
    None,
    Diagram,
    Svg,
}

fn attach_list_prefix(
    para: &mut InlineParagraph<'_>,
    pending_item_prefix: &mut Option<ListItemPrefix>,
    lists: &[Option<u64>],
) {
    if para.list_prefix.is_none() {
        if let Some(prefix) = pending_item_prefix.take() {
            para.list_prefix = Some(prefix);
        } else if !lists.is_empty() {
            para.list_prefix = Some(ListItemPrefix::Continuation {
                depth: lists.len().saturating_sub(1),
            });
        }
    }
}

fn finish_section_marker(
    ui: &Ui,
    active: &mut Option<(egui::layers::ShapeIdx, f32, SectionMarkerTone)>,
    p: theme::Palette,
) {
    if let Some((slot, top_y, tone)) = active.take() {
        let bottom_y = (ui.cursor().top() - 2.0_f32).max(top_y + 12.0_f32);
        let rail_left = (ui.max_rect().left() - 8.5_f32).max(ui.clip_rect().left() + 1.5_f32);
        let rail_rect = Rect::from_min_max(
            egui::pos2(rail_left, top_y),
            egui::pos2(rail_left + 2.5_f32, bottom_y),
        );
        let raw_color = match tone {
            SectionMarkerTone::Added => theme::GREEN,
            SectionMarkerTone::Modified => p.amber,
        };
        ui.painter().set(
            slot,
            egui::epaint::RectShape::filled(rail_rect, CornerRadius::same(1), p.ink(raw_color)),
        );
    }
}

fn render_markdown_inner(
    ui: &mut Ui,
    text: &str,
    reading: Reading<'_>,
    options: MarkdownViewOptions<'_>,
) -> (Option<usize>, MarkdownRenderReport) {
    let dark = ui.visuals().dark_mode;
    let preserve_lines = matches!(reading, Reading::Message);
    let base = match &reading {
        Reading::File(path) => *path,
        _ => None,
    };
    let p = theme::palette(ui);
    let style = options.style.unwrap_or_else(|| MarkdownStyle::from_ui(ui));
    let scale = style.scale();
    let mono_scale = style.mono_scale();
    let link_color = p.ink(ui.visuals().hyperlink_color);
    let issued = match &reading {
        Reading::Issued(_, files) => Some(files),
        _ => None,
    };
    let names = issued.map_or(&[][..], |f| f.names);
    let follow = std::cell::Cell::new(None);
    let parsed_events = cached_markdown_events(text);
    let mut cursor = issued_text::Cursor::default();
    let mut para = InlineParagraph::default();
    let mut heading: Option<HeadingLevel> = None;
    let mut h13_ordinal = 0_usize;
    let mut active_section_marker: Option<(egui::layers::ShapeIdx, f32, SectionMarkerTone)> = None;
    let mut strong = 0_usize;
    let mut emphasis = 0_usize;
    let mut strike = 0_usize;
    let mut html_style = InlineHtmlStyle::default();
    let mut quote = 0_usize;
    let mut quote_frames: Vec<(
        egui::layers::ShapeIdx,
        f32,
        usize,
        usize,
        Option<BlockQuoteKind>,
    )> = Vec::new();
    let mut lists: Vec<Option<u64>> = vec![];
    let mut pending_item_prefix: Option<ListItemPrefix> = None;
    let mut active_link: Option<(Cow<'_, str>, bool)> = None;
    let mut active_image: Option<(String, Cow<'_, str>)> = None;
    let mut code_block: Option<(&str, Cow<'_, str>)> = None;
    let mut metadata_block: Option<Cow<'_, str>> = None;
    let mut html_block: Option<String> = None;
    let mut details_stack: Vec<DetailsFrame> = Vec::new();
    let mut table: Option<TableState<'_>> = None;
    let mut code_index = 0_usize;
    let mut math_index = 0_usize;
    let mut meta_index = 0_usize;
    let mut details_index = 0_usize;
    let mut html_block_index = 0_usize;
    let mut match_counter = 0_usize;
    let mut hit_active_in_para = false;
    let query = options.find_query;
    let query_lower = if query.is_empty() {
        String::new()
    } else {
        query.to_lowercase()
    };

    let flush = |ui: &mut Ui,
                 para: &mut InlineParagraph<'_>,
                 quote_depth: usize,
                 details_depth: usize,
                 scroll_hit: &mut bool|
     -> bool {
        if *scroll_hit && options.scroll_to_match {
            ui.scroll_to_cursor(Some(Align::Center));
        }
        *scroll_hit = false;
        let current = std::mem::take(para);
        if current.is_empty() {
            return false;
        }
        let quote_indent = (quote_depth as f32) * style.quote_indent_step();
        let details_indent = (details_depth as f32) * 12.0_f32 * scale;
        let base_left = quote_indent + details_indent;
        let right_pad = (if quote_depth > 0 {
            10.0_f32 * scale
        } else {
            0.0_f32
        }) + (if details_depth > 0 {
            12.0_f32 * scale
        } else {
            0.0_f32
        });

        if let Some(prefix) = current.list_prefix {
            let depth = prefix.depth();
            let level_indent = (depth as f32) * 18.0_f32 * scale;
            let gutter_w = match prefix {
                ListItemPrefix::Bullet { .. } | ListItemPrefix::Continuation { .. } => {
                    16.0_f32 * scale
                }
                ListItemPrefix::Checkbox { .. } => 21.0_f32 * scale,
                ListItemPrefix::Ordered { number, .. } => {
                    let digits = decimal_digits(number as usize).max(1);
                    ((digits as f32) * 8.2_f32 * scale + 12.0_f32 * scale).max(22.0_f32 * scale)
                }
            };
            let line_h = style.line_height();
            let total_left = base_left + level_indent + gutter_w;
            let max_w = (ui.available_width() - total_left - right_pad).max(60.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                if base_left + level_indent > 0.0_f32 {
                    ui.add_space(base_left + level_indent);
                }
                let (gutter_rect, _) =
                    ui.allocate_exact_size(egui::vec2(gutter_w, line_h), egui::Sense::hover());
                let cy = gutter_rect.top() + line_h * 0.48_f32;
                match prefix {
                    ListItemPrefix::Bullet { depth } => {
                        let cx = gutter_rect.left() + gutter_w * 0.42_f32;
                        let r = (2.6_f32 * scale).clamp(1.8_f32, 4.5_f32);
                        let bullet_color = p.accent.gamma_multiply(0.90_f32);
                        if depth % 2 == 0 {
                            ui.painter().circle_filled(egui::pos2(cx, cy), r, bullet_color);
                        } else {
                            ui.painter().circle_stroke(
                                egui::pos2(cx, cy),
                                r,
                                Stroke::new(1.25_f32, bullet_color),
                            );
                        }
                    }
                    ListItemPrefix::Ordered { number, .. } => {
                        let num_font = FontId::monospace(style.inline_code_size());
                        ui.painter().text(
                            egui::pos2(gutter_rect.right() - 5.0_f32 * scale, cy),
                            egui::Align2::RIGHT_CENTER,
                            format!("{number}."),
                            num_font,
                            p.muted,
                        );
                    }
                    ListItemPrefix::Checkbox { checked, .. } => {
                        let box_side = (13.5_f32 * scale).clamp(10.0_f32, 22.0_f32);
                        let bx = gutter_rect.left() + 1.0_f32;
                        let by = cy - box_side * 0.5_f32;
                        let box_rect = Rect::from_min_size(
                            egui::pos2(bx, by),
                            egui::vec2(box_side, box_side),
                        );
                        paint_vector_checkbox(ui.painter(), box_rect, checked, p, dark);
                    }
                    ListItemPrefix::Continuation { .. } => {}
                }
                if !current.segments_empty() {
                    ui.vertical(|ui| {
                        ui.set_max_width(max_w);
                        if let Some(i) = current.show(ui, names) {
                            follow.set(Some(i));
                        }
                    });
                }
            });
            return true;
        }

        if base_left <= 0.0_f32 {
            if let Some(i) = current.show(ui, names) {
                follow.set(Some(i));
            }
        } else {
            let max_w = (ui.available_width() - base_left - right_pad).max(80.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;
                ui.add_space(base_left);
                ui.vertical(|ui| {
                    ui.set_max_width(max_w);
                    if let Some(i) = current.show(ui, names) {
                        follow.set(Some(i));
                    }
                });
            });
        }
        true
    };

    for (event, span) in parsed_events.iter() {
        if matches!(&reading, Reading::Issued(section, _) if !section.contains(&span.start)) {
            continue;
        }
        let Some(mark) = cursor.mark(event, span.start, issued) else {
            continue;
        };
        let bound = mark.file;

        if let Some(raw_html) = &mut html_block {
            match event {
                Event::End(TagEnd::HtmlBlock) => {
                    if let Some(buf) = html_block.take() {
                        process_html_block(
                            ui,
                            &buf,
                            &mut details_stack,
                            &mut details_index,
                            base,
                            quote,
                            &query_lower,
                            &mut match_counter,
                            &mut html_block_index,
                            p,
                            dark,
                            style,
                        );
                    }
                }
                Event::Html(t) | Event::Text(t) => {
                    raw_html.push_str(t.as_ref());
                }
                _ => {}
            }
            continue;
        }

        if details_stack.iter().any(|d| !d.open) {
            match event {
                Event::Start(Tag::HtmlBlock) => {
                    html_block = Some(String::new());
                }
                Event::Html(t) => {
                    process_html_block(
                        ui,
                        t.as_ref(),
                        &mut details_stack,
                        &mut details_index,
                        base,
                        quote,
                        &query_lower,
                        &mut match_counter,
                        &mut html_block_index,
                        p,
                        dark,
                        style,
                    );
                }
                Event::InlineHtml(t) => {
                    let mut dummy_style = InlineHtmlStyle::default();
                    match classify_inline_html(t.as_ref(), &mut dummy_style) {
                        InlineHtmlAction::OpenDetails { open } => {
                            let frame = open_details_frame(
                                ui,
                                &mut details_index,
                                true,
                                open,
                                "",
                                quote,
                                details_stack.len(),
                                p,
                                dark,
                                style,
                            );
                            details_stack.push(frame);
                        }
                        InlineHtmlAction::CloseDetails => {
                            if let Some(frame) = details_stack.pop() {
                                close_details_frame(ui, frame, p, dark, style);
                            }
                        }
                        _ => {}
                    }
                }
                Event::Start(Tag::Heading {
                    level: HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3,
                    ..
                }) => {
                    h13_ordinal += 1;
                }
                _ => {}
            }
            continue;
        }

        if let Some(raw_meta) = &mut metadata_block {
            match event {
                Event::End(TagEnd::MetadataBlock(_)) => {
                    meta_index += 1;
                    render_frontmatter_card(ui, raw_meta.as_ref(), meta_index, p, dark, style);
                    metadata_block = None;
                }
                Event::Text(t) => {
                    if raw_meta.is_empty() {
                        *raw_meta = Cow::Borrowed(t.as_ref());
                    } else {
                        raw_meta.to_mut().push_str(t.as_ref());
                    }
                }
                _ => {}
            }
            continue;
        }

        if let Some((language, source)) = &mut code_block {
            match event {
                Event::End(TagEnd::CodeBlock) => {
                    code_index += 1;
                    let block_id = ui.id().with(("md-code-block", code_index));
                    let wrap_id = block_id.with("wrap");
                    let mut wrap = ui.data(|d| d.get_temp::<bool>(wrap_id)).unwrap_or(false);
                    let lang_badge = language_label_cow(language);
                    let source_str = source.as_ref();
                    let lines_n = source_str
                        .strip_suffix('\n')
                        .unwrap_or(source_str)
                        .as_bytes()
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count()
                        + 1;
                    let line_stat = if lines_n == 1 {
                        Cow::Borrowed("1 line")
                    } else {
                        Cow::Owned(format!("{lines_n} lines"))
                    };

                    let mut lang_buf = [0_u8; 16];
                    let preview_kind = match ascii_lower_stack(language, &mut lang_buf) {
                        Some("mermaid" | "mmd" | "dot" | "graphviz" | "gv")
                            if !source_str.trim().is_empty()
                                && source_str.len() <= MAX_INLINE_DIAGRAM_BYTES =>
                        {
                            CodeBlockPreviewKind::Diagram
                        }
                        Some("svg")
                            if !source_str.trim().is_empty()
                                && source_str.len() <= MAX_INLINE_SVG_BYTES =>
                        {
                            CodeBlockPreviewKind::Svg
                        }
                        _ => CodeBlockPreviewKind::None,
                    };
                    let source_digest = content_digest(source_str);
                    let mode_id = block_id.with("preview_mode");
                    let diagram_fail_id = block_id.with("diagram_failed");
                    let svg_preview = if matches!(preview_kind, CodeBlockPreviewKind::Svg) {
                        load_inline_svg_texture(ui.ctx(), source_str)
                    } else {
                        None
                    };
                    let diagram_prev_failed =
                        matches!(preview_kind, CodeBlockPreviewKind::Diagram)
                            && ui.data(|d| d.get_temp::<(u64, usize)>(diagram_fail_id))
                                == Some((source_digest, source_str.len()));
                    let can_preview = match preview_kind {
                        CodeBlockPreviewKind::Diagram => !diagram_prev_failed,
                        CodeBlockPreviewKind::Svg => svg_preview.is_some(),
                        CodeBlockPreviewKind::None => false,
                    };
                    let mut show_source = if can_preview {
                        ui.data(|d| d.get_temp::<bool>(mode_id)).unwrap_or(false)
                    } else {
                        true
                    };
                    let mut diagram_failed_now = false;

                    {
                        let mut render_plate = |ui: &mut Ui| {
                            let plate = egui::Frame::new()
                                .fill(p.field)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(6)
                                .inner_margin(1)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                                    egui::Frame::new()
                                        .fill(p.header)
                                        .corner_radius(CornerRadius {
                                            nw: 5,
                                            ne: 5,
                                            sw: 0,
                                            se: 0,
                                        })
                                        .inner_margin(egui::Margin::symmetric(10, 5))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width().max(1.0_f32));
                                            let showing_source = show_source;
                                            let header_w = ui.available_width();
                                            let badge_font_size =
                                                (10.5_f32 * mono_scale).clamp(8.5_f32, 22.0_f32);
                                            let stat_font_size =
                                                (11.5_f32 * mono_scale).clamp(9.0_f32, 24.0_f32);
                                            let btn_size =
                                                (12.0_f32 * scale).clamp(10.0_f32, 18.0_f32);
                                            let left_gap = 6.0_f32 * scale;
                                            let btn_gap = 4.0_f32 * scale;
                                            let sides_spacing = 10.0_f32 * scale;
                                            let row_h = (22.0_f32 * scale).max(18.0_f32);

                                            let badge_w = (lang_badge.chars().count() as f32)
                                                * (badge_font_size * 0.64_f32)
                                                + 14.0_f32;
                                            let stat_w = (line_stat.chars().count() as f32)
                                                * (stat_font_size * 0.64_f32);
                                            let btn_pad =
                                                ui.spacing().button_padding.x * 2.0_f32 + 2.0_f32;
                                            let preview_btn_w = 3.85_f32 * btn_size + btn_pad;
                                            let source_btn_w = 3.45_f32 * btn_size + btn_pad;
                                            let wrap_btn_w = 2.65_f32 * btn_size + btn_pad;
                                            let copy_btn_w = 2.60_f32 * btn_size + btn_pad;

                                            let toggle_group_w =
                                                preview_btn_w + btn_gap + source_btn_w;
                                            let source_tools_w = wrap_btn_w + btn_gap + copy_btn_w;
                                            let preview_full_row_w = badge_w
                                                + sides_spacing
                                                + toggle_group_w
                                                + btn_gap
                                                + copy_btn_w;
                                            // Omit Copy on narrow preview-mode headers so
                                            // `[MERMAID]  [Preview] [Source]` stays on one crisp
                                            // row in nested Quick-Peek cards (~222-226px); wide
                                            // panes (>= 285px) and Source mode always keep Copy.
                                            let show_copy = !can_preview
                                                || showing_source
                                                || header_w
                                                    >= (285.0_f32 * scale).max(preview_full_row_w);

                                            let right_actions_w =
                                                match (can_preview, showing_source, show_copy) {
                                                    (true, true, _) => {
                                                        toggle_group_w + btn_gap + source_tools_w
                                                    }
                                                    (true, false, true) => {
                                                        toggle_group_w + btn_gap + copy_btn_w
                                                    }
                                                    (true, false, false) => toggle_group_w,
                                                    (false, _, _) => source_tools_w,
                                                };
                                            let single_row_min_w =
                                                badge_w + sides_spacing + right_actions_w;
                                            let fits_single_row = header_w >= single_row_min_w;
                                            // In narrow Source mode for previewable blocks, keep
                                            // `[LANG]  [Preview] [Source]` anchored on row 1 and
                                            // place `[Wrap] [Copy]` on row 2 when row 1 fits.
                                            let split_source_tools = !fits_single_row
                                                && can_preview
                                                && showing_source
                                                && header_w
                                                    >= badge_w + sides_spacing + toggle_group_w;

                                            let stat_min_w = if can_preview {
                                                if showing_source {
                                                    420.0_f32
                                                } else {
                                                    380.0_f32
                                                }
                                            } else {
                                                340.0_f32
                                            } * scale;
                                            let show_stat = fits_single_row
                                                && header_w >= stat_min_w
                                                && header_w
                                                    >= badge_w
                                                        + left_gap
                                                        + stat_w
                                                        + sides_spacing
                                                        + right_actions_w;

                                            let render_left = |ui: &mut Ui| {
                                                ui.spacing_mut().item_spacing.x = left_gap;
                                                egui::Frame::new()
                                                    .fill(p.plinth)
                                                    .stroke(Stroke::new(0.75_f32, p.hairline))
                                                    .corner_radius(4)
                                                    .inner_margin(egui::Margin::symmetric(6, 1))
                                                    .show(ui, |ui| {
                                                        ui.label(
                                                            design::mono_bold(
                                                                lang_badge.as_ref(),
                                                                badge_font_size,
                                                            )
                                                            .color(p.ink_on(p.accent, p.plinth)),
                                                        );
                                                    });
                                                if show_stat {
                                                    ui.label(
                                                        RichText::new(line_stat.as_ref())
                                                            .monospace()
                                                            .size(stat_font_size)
                                                            .color(p.muted),
                                                    );
                                                }
                                            };
                                            let copy_btn_id = block_id.with("copy_feedback");
                                            let render_copy_btn = |ui: &mut Ui| {
                                                chrome_kit::copy_button_with_feedback(
                                                    ui,
                                                    copy_btn_id,
                                                    "Copy",
                                                    source_str,
                                                    p,
                                                )
                                                .on_hover_text("Copy code block");
                                            };
                                            let render_wrap_btn = |ui: &mut Ui, wrap: &mut bool| {
                                                let wrap_label = if *wrap {
                                                    design::semibold("Wrap", btn_size)
                                                        .color(p.ink_on(p.accent, p.selection))
                                                } else {
                                                    design::medium("Wrap", btn_size).color(p.muted)
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(wrap_label)
                                                            .small()
                                                            .selected(*wrap),
                                                    )
                                                    .on_hover_text("Toggle soft line wrapping")
                                                    .clicked()
                                                {
                                                    *wrap = !*wrap;
                                                }
                                            };
                                            let render_source_btn =
                                                |ui: &mut Ui, show_source: &mut bool| {
                                                    let src_label = if *show_source {
                                                        design::semibold("Source", btn_size)
                                                            .color(p.ink_on(p.accent, p.selection))
                                                    } else {
                                                        design::medium("Source", btn_size)
                                                            .color(p.muted)
                                                    };
                                                    if ui
                                                        .add(
                                                            egui::Button::new(src_label)
                                                                .small()
                                                                .selected(*show_source),
                                                        )
                                                        .on_hover_text("View source code")
                                                        .clicked()
                                                    {
                                                        *show_source = true;
                                                    }
                                                };
                                            let render_preview_btn =
                                                |ui: &mut Ui, show_source: &mut bool| {
                                                    let prev_label = if !*show_source {
                                                        design::semibold("Preview", btn_size)
                                                            .color(p.ink_on(p.accent, p.selection))
                                                    } else {
                                                        design::medium("Preview", btn_size)
                                                            .color(p.muted)
                                                    };
                                                    if ui
                                                        .add(
                                                            egui::Button::new(prev_label)
                                                                .small()
                                                                .selected(!*show_source),
                                                        )
                                                        .on_hover_text("View rendered preview")
                                                        .clicked()
                                                    {
                                                        *show_source = false;
                                                    }
                                                };

                                            if fits_single_row {
                                                egui::Sides::new()
                                                    .height(row_h)
                                                    .spacing(sides_spacing)
                                                    .shrink_left()
                                                    .show(ui, render_left, |ui| {
                                                        // Right side of egui::Sides lays out RTL (first = rightmost).
                                                        ui.spacing_mut().item_spacing.x = btn_gap;
                                                        if show_copy {
                                                            render_copy_btn(ui);
                                                        }
                                                        if showing_source {
                                                            render_wrap_btn(ui, &mut wrap);
                                                        }
                                                        if can_preview {
                                                            render_source_btn(ui, &mut show_source);
                                                            render_preview_btn(
                                                                ui,
                                                                &mut show_source,
                                                            );
                                                        }
                                                    });
                                            } else if split_source_tools {
                                                egui::Sides::new()
                                                    .height(row_h)
                                                    .spacing(sides_spacing)
                                                    .shrink_left()
                                                    .show(ui, render_left, |ui| {
                                                        // Right side of egui::Sides lays out RTL (first = rightmost).
                                                        ui.spacing_mut().item_spacing.x = btn_gap;
                                                        render_source_btn(ui, &mut show_source);
                                                        render_preview_btn(ui, &mut show_source);
                                                    });
                                                ui.add_space(4.0_f32 * scale);
                                                if header_w >= source_tools_w {
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(header_w, row_h),
                                                        egui::Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x =
                                                                btn_gap;
                                                            render_copy_btn(ui);
                                                            render_wrap_btn(ui, &mut wrap);
                                                        },
                                                    );
                                                } else {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            egui::vec2(btn_gap, 4.0_f32 * scale);
                                                        render_wrap_btn(ui, &mut wrap);
                                                        render_copy_btn(ui);
                                                    });
                                                }
                                            } else {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(left_gap, 4.0_f32 * scale);
                                                    render_left(ui);
                                                });
                                                ui.add_space(4.0_f32 * scale);
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(btn_gap, 4.0_f32 * scale);
                                                    if can_preview {
                                                        render_preview_btn(ui, &mut show_source);
                                                        render_source_btn(ui, &mut show_source);
                                                    }
                                                    if showing_source {
                                                        render_wrap_btn(ui, &mut wrap);
                                                    }
                                                    if show_copy {
                                                        render_copy_btn(ui);
                                                    }
                                                });
                                            }
                                        });
                                    let sep_y = ui.cursor().top();
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(ui.max_rect().left(), sep_y),
                                            egui::pos2(ui.max_rect().right(), sep_y),
                                        ],
                                        Stroke::new(1.0_f32, p.hairline),
                                    );
                                    if !show_source {
                                        match preview_kind {
                                            CodeBlockPreviewKind::Diagram => {
                                                let ok =
                                                    diagram::render_inline_diagram(
                                                        ui,
                                                        source_str,
                                                        language,
                                                        block_id.with("diagram"),
                                                    );
                                                if !ok {
                                                    diagram_failed_now = true;
                                                }
                                            }
                                            CodeBlockPreviewKind::Svg => {
                                                if let Some((ref tex, natural_size)) = svg_preview {
                                                    egui::Frame::NONE
                                                        .inner_margin(egui::Margin::same(10))
                                                        .show(ui, |ui| {
                                                            let inner_avail =
                                                                ui.available_width().max(40.0_f32);
                                                            ui.vertical_centered(|ui| {
                                                                render_svg_preview_mat(
                                                                    ui,
                                                                    tex,
                                                                    natural_size,
                                                                    inner_avail,
                                                                    "",
                                                                    p,
                                                                );
                                                            });
                                                        });
                                                } else {
                                                    diagram_failed_now = true;
                                                }
                                            }
                                            CodeBlockPreviewKind::None => {
                                                diagram_failed_now = true;
                                            }
                                        }
                                    }
                                    if show_source || diagram_failed_now {
                                        let gutter_corners = CornerRadius {
                                            nw: 0,
                                            ne: 0,
                                            sw: 5,
                                            se: 0,
                                        };
                                        if wrap {
                                            code_view_sized(
                                                ui,
                                                source_str,
                                                language,
                                                true,
                                                1,
                                                style.mono_size,
                                                gutter_corners,
                                            );
                                        } else {
                                            egui::ScrollArea::horizontal()
                                                .id_salt((
                                                    "code-plate",
                                                    code_index,
                                                    source_str.len(),
                                                ))
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    code_view_sized(
                                                        ui,
                                                        source_str,
                                                        language,
                                                        false,
                                                        1,
                                                        style.mono_size,
                                                        gutter_corners,
                                                    )
                                                });
                                        }
                                    }
                                });
                            design::specimen_card_chrome(
                                ui.painter(),
                                plate.response.rect,
                                6.0_f32,
                                None,
                                p,
                                dark,
                            );
                        };
                        let details_depth = details_stack.len();
                        let left_indent = (quote as f32) * style.quote_indent_step()
                            + (details_depth as f32) * 12.0_f32 * scale;
                        let right_pad = (if quote > 0 {
                            10.0_f32 * scale
                        } else {
                            0.0_f32
                        }) + (if details_depth > 0 {
                            12.0_f32 * scale
                        } else {
                            0.0_f32
                        });
                        if left_indent > 0.0_f32 {
                            let max_w =
                                (ui.available_width() - left_indent - right_pad).max(120.0_f32);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0_f32;
                                ui.add_space(left_indent);
                                ui.vertical(|ui| {
                                    ui.set_width(max_w);
                                    render_plate(ui);
                                });
                            });
                        } else {
                            render_plate(ui);
                        }
                    }

                    ui.data_mut(|d| {
                        d.insert_temp(wrap_id, wrap);
                        if can_preview {
                            d.insert_temp(mode_id, show_source);
                        }
                        if diagram_failed_now {
                            d.insert_temp(diagram_fail_id, (source_digest, source_str.len()));
                        }
                    });
                    if diagram_failed_now {
                        ui.ctx().request_repaint();
                    }
                    ui.add_space(5.0_f32 * scale);
                    code_block = None;
                }
                Event::Text(t) => {
                    if source.is_empty() {
                        *source = Cow::Borrowed(t.as_ref());
                    } else {
                        source.to_mut().push_str(t.as_ref());
                    }
                }
                _ => {}
            }
            continue;
        }

        if let Some(tbl) = &mut table {
            if let Some((alt_buf, _)) = &mut active_image {
                match event {
                    Event::Text(t) | Event::Code(t) | Event::InlineMath(t) => {
                        alt_buf.push_str(t.as_ref());
                        continue;
                    }
                    Event::SoftBreak | Event::HardBreak => {
                        alt_buf.push(' ');
                        continue;
                    }
                    Event::End(TagEnd::Image) => {}
                    Event::End(TagEnd::TableCell) | Event::End(TagEnd::Table) => {
                        active_image = None;
                    }
                    _ => continue,
                }
            }

            match event {
                Event::Start(Tag::TableHead) => {
                    tbl.in_head = true;
                    tbl.rows.push(vec![]);
                }
                Event::End(TagEnd::TableHead) => {
                    tbl.in_head = false;
                }
                Event::Start(Tag::TableRow) => {
                    tbl.rows.push(vec![]);
                }
                Event::Start(Tag::TableCell) => {
                    strong = 0;
                    emphasis = 0;
                    strike = 0;
                    html_style.reset();
                    active_link = None;
                    active_image = None;
                    let is_header = tbl.in_head;
                    if let Some(row) = tbl.rows.last_mut() {
                        row.push(TableCell::new(is_header));
                    }
                }
                Event::End(TagEnd::TableCell) => {
                    strong = 0;
                    emphasis = 0;
                    strike = 0;
                    html_style.reset();
                    active_link = None;
                    active_image = None;
                }
                Event::Start(Tag::Strong) => strong += 1,
                Event::End(TagEnd::Strong) => strong = strong.saturating_sub(1),
                Event::Start(Tag::Emphasis) => emphasis += 1,
                Event::End(TagEnd::Emphasis) => emphasis = emphasis.saturating_sub(1),
                Event::Start(Tag::Strikethrough) => strike += 1,
                Event::End(TagEnd::Strikethrough) => strike = strike.saturating_sub(1),
                Event::Start(Tag::Link { dest_url, .. }) => {
                    active_link = Some((Cow::Borrowed(dest_url.as_ref()), false));
                }
                Event::End(TagEnd::Link) => {
                    if let Some((url, had_text)) = active_link.take() {
                        if !had_text && !url.is_empty() {
                            if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                                let pair = (url, true);
                                let target = current_inline_target(
                                    bound,
                                    Some(&pair),
                                    issued.is_some(),
                                    preserve_lines,
                                );
                                let fmt = table_cell_format(
                                    p,
                                    dark,
                                    style,
                                    cell.is_header,
                                    false,
                                    false,
                                    strong,
                                    emphasis,
                                    strike,
                                    html_style,
                                    true,
                                    link_color,
                                );
                                let url_str = pair.0.as_ref();
                                let is_mono = html_style.code > 0 || html_style.kbd > 0;
                                let is_strong =
                                    cell.is_header || strong > 0 || html_style.strong > 0;
                                cell.record_metrics(url_str, is_mono, is_strong);
                                append_with_find(
                                    cell.content.part(target),
                                    url_str,
                                    fmt,
                                    query,
                                    options.active_match,
                                    &mut match_counter,
                                    &mut tbl.hit_active,
                                    p,
                                    dark,
                                );
                            }
                        }
                    }
                }
                Event::Start(Tag::Image { dest_url, .. }) => {
                    active_image = Some((String::new(), Cow::Borrowed(dest_url.as_ref())));
                }
                Event::End(TagEnd::Image) => {
                    if let Some((label, target)) = active_image.take() {
                        if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                            let target_str = target.as_ref();
                            let can_render_thumb = issued.is_none()
                                && (base
                                    .and_then(|b| resolve_local_image_uri(b, target_str))
                                    .is_some()
                                    || is_safe_data_image_uri(target_str));
                            if can_render_thumb {
                                cell.record_image_thumb();
                                cell.images.push(TableCellImage {
                                    target: target.into_owned(),
                                    alt: label,
                                });
                            } else {
                                let caption = if label.trim().is_empty() {
                                    format!("[image: {target_str}]")
                                } else {
                                    format!("[image: {}]", label.trim())
                                };
                                let img_target = if active_link.is_some() {
                                    if let Some((_, had_text)) = &mut active_link {
                                        *had_text = true;
                                    }
                                    current_inline_target(
                                        bound,
                                        active_link.as_ref(),
                                        issued.is_some(),
                                        preserve_lines,
                                    )
                                } else if issued.is_none()
                                    && validated_external_http_url(target_str).is_some()
                                {
                                    InlineTarget::WebLink(target)
                                } else {
                                    InlineTarget::PassiveLink(target)
                                };
                                let is_link = matches!(
                                    img_target,
                                    InlineTarget::WebLink(_) | InlineTarget::IssuedFile(_)
                                );
                                let img_bg = if dark { p.plinth } else { p.header };
                                cell.record_metrics(&caption, true, false);
                                cell.content.part(img_target).append(
                                    &caption,
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::monospace(style.table_mono_size()),
                                        color: if is_link {
                                            p.ink_on(link_color, img_bg)
                                        } else {
                                            p.muted
                                        },
                                        background: img_bg,
                                        expand_bg: 1.5_f32,
                                        ..Default::default()
                                    },
                                );
                            }
                        }
                    }
                }
                Event::TaskListMarker(done) => {
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        if cell.checkbox.is_none() && cell.content.segments_empty() {
                            cell.checkbox = Some(*done);
                            cell.plain_len += 3;
                        } else {
                            let marker = if *done { "☑ " } else { "☐ " };
                            let fmt = table_cell_format(
                                p,
                                dark,
                                style,
                                cell.is_header,
                                false,
                                false,
                                strong,
                                emphasis,
                                strike,
                                html_style,
                                false,
                                link_color,
                            );
                            let is_mono = html_style.code > 0 || html_style.kbd > 0;
                            let is_strong =
                                cell.is_header || strong > 0 || html_style.strong > 0;
                            cell.record_metrics(marker, is_mono, is_strong);
                            cell.content.part(InlineTarget::Plain).append(
                                marker,
                                0.0_f32,
                                fmt,
                            );
                        }
                    }
                }
                Event::Text(t) => {
                    let t = t.as_ref();
                    if let Some((_, had_text)) = &mut active_link {
                        *had_text = true;
                    }
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        let target = current_inline_target(
                            bound,
                            active_link.as_ref(),
                            issued.is_some(),
                            preserve_lines,
                        );
                        let is_link = !matches!(target, InlineTarget::Plain);
                        let fmt = table_cell_format(
                            p,
                            dark,
                            style,
                            cell.is_header,
                            false,
                            false,
                            strong,
                            emphasis,
                            strike,
                            html_style,
                            is_link,
                            link_color,
                        );
                        let is_mono = html_style.code > 0 || html_style.kbd > 0;
                        let is_strong = cell.is_header || strong > 0 || html_style.strong > 0;
                        cell.record_metrics(t, is_mono, is_strong);
                        append_with_find(
                            cell.content.part(target),
                            t,
                            fmt,
                            query,
                            options.active_match,
                            &mut match_counter,
                            &mut tbl.hit_active,
                            p,
                            dark,
                        );
                    }
                }
                Event::InlineHtml(t) => {
                    let raw = t.as_ref();
                    match classify_inline_html(raw, &mut html_style) {
                        InlineHtmlAction::Consumed
                        | InlineHtmlAction::OpenDetails { .. }
                        | InlineHtmlAction::CloseDetails => {}
                        InlineHtmlAction::LineBreak | InlineHtmlAction::Rule => {
                            if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                                let target = current_inline_target(
                                    bound,
                                    active_link.as_ref(),
                                    issued.is_some(),
                                    preserve_lines,
                                );
                                let is_link = !matches!(target, InlineTarget::Plain);
                                let fmt = table_cell_format(
                                    p,
                                    dark,
                                    style,
                                    cell.is_header,
                                    false,
                                    false,
                                    strong,
                                    emphasis,
                                    strike,
                                    html_style,
                                    is_link,
                                    link_color,
                                );
                                cell.break_word();
                                cell.content.part(target).append("\n", 0.0_f32, fmt);
                            }
                        }
                        InlineHtmlAction::OpenLink(href) => {
                            active_link = Some((Cow::Owned(href), false));
                        }
                        InlineHtmlAction::CloseLink => {
                            if let Some((url, had_text)) = active_link.take() {
                                if !had_text && !url.is_empty() {
                                    if let Some(cell) =
                                        tbl.rows.last_mut().and_then(|r| r.last_mut())
                                    {
                                        let pair = (url, true);
                                        let target = current_inline_target(
                                            bound,
                                            Some(&pair),
                                            issued.is_some(),
                                            preserve_lines,
                                        );
                                        let fmt = table_cell_format(
                                            p,
                                            dark,
                                            style,
                                            cell.is_header,
                                            false,
                                            false,
                                            strong,
                                            emphasis,
                                            strike,
                                            html_style,
                                            true,
                                            link_color,
                                        );
                                        let url_str = pair.0.as_ref();
                                        let is_mono =
                                            html_style.code > 0 || html_style.kbd > 0;
                                        let is_strong = cell.is_header
                                            || strong > 0
                                            || html_style.strong > 0;
                                        cell.record_metrics(url_str, is_mono, is_strong);
                                        append_with_find(
                                            cell.content.part(target),
                                            url_str,
                                            fmt,
                                            query,
                                            options.active_match,
                                            &mut match_counter,
                                            &mut tbl.hit_active,
                                            p,
                                            dark,
                                        );
                                    }
                                }
                            }
                        }
                        InlineHtmlAction::Image { src, alt } => {
                            if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                                let can_render_thumb = issued.is_none()
                                    && (base
                                        .and_then(|b| resolve_local_image_uri(b, &src))
                                        .is_some()
                                        || is_safe_data_image_uri(&src));
                                if can_render_thumb {
                                    cell.record_image_thumb();
                                    cell.images.push(TableCellImage { target: src, alt });
                                } else {
                                    let caption = if alt.trim().is_empty() {
                                        format!("[image: {src}]")
                                    } else {
                                        format!("[image: {}]", alt.trim())
                                    };
                                    let img_target = if active_link.is_some() {
                                        if let Some((_, had_text)) = &mut active_link {
                                            *had_text = true;
                                        }
                                        current_inline_target(
                                            bound,
                                            active_link.as_ref(),
                                            issued.is_some(),
                                            preserve_lines,
                                        )
                                    } else if issued.is_none()
                                        && validated_external_http_url(&src).is_some()
                                    {
                                        InlineTarget::WebLink(Cow::Owned(src))
                                    } else {
                                        InlineTarget::PassiveLink(Cow::Owned(src))
                                    };
                                    let is_link = matches!(
                                        img_target,
                                        InlineTarget::WebLink(_) | InlineTarget::IssuedFile(_)
                                    );
                                    let img_bg = if dark { p.plinth } else { p.header };
                                    cell.record_metrics(&caption, true, false);
                                    cell.content.part(img_target).append(
                                        &caption,
                                        0.0_f32,
                                        egui::TextFormat {
                                            font_id: FontId::monospace(style.table_mono_size()),
                                            color: if is_link {
                                                p.ink_on(link_color, img_bg)
                                            } else {
                                                p.muted
                                            },
                                            background: img_bg,
                                            expand_bg: 1.5_f32,
                                            ..Default::default()
                                        },
                                    );
                                }
                            }
                        }
                        InlineHtmlAction::Literal(lit) => {
                            if let Some((_, had_text)) = &mut active_link {
                                *had_text = true;
                            }
                            if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                                let target = current_inline_target(
                                    bound,
                                    active_link.as_ref(),
                                    issued.is_some(),
                                    preserve_lines,
                                );
                                let is_link = !matches!(target, InlineTarget::Plain);
                                let fmt = table_cell_format(
                                    p,
                                    dark,
                                    style,
                                    cell.is_header,
                                    false,
                                    false,
                                    strong,
                                    emphasis,
                                    strike,
                                    html_style,
                                    is_link,
                                    link_color,
                                );
                                let is_mono = html_style.code > 0 || html_style.kbd > 0;
                                let is_strong =
                                    cell.is_header || strong > 0 || html_style.strong > 0;
                                cell.record_metrics(lit, is_mono, is_strong);
                                append_with_find(
                                    cell.content.part(target),
                                    lit,
                                    fmt,
                                    query,
                                    options.active_match,
                                    &mut match_counter,
                                    &mut tbl.hit_active,
                                    p,
                                    dark,
                                );
                            }
                        }
                    }
                }
                Event::Code(t) => {
                    let t = t.as_ref();
                    if let Some((_, had_text)) = &mut active_link {
                        *had_text = true;
                    }
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        let target = current_inline_target(
                            bound,
                            active_link.as_ref(),
                            issued.is_some(),
                            preserve_lines,
                        );
                        let is_link = !matches!(target, InlineTarget::Plain);
                        let fmt = table_cell_format(
                            p,
                            dark,
                            style,
                            cell.is_header,
                            true,
                            false,
                            strong,
                            emphasis,
                            strike,
                            html_style,
                            is_link,
                            link_color,
                        );
                        let is_strong = cell.is_header || strong > 0 || html_style.strong > 0;
                        cell.record_metrics(t, true, is_strong);
                        append_with_find(
                            cell.content.part(target),
                            t,
                            fmt,
                            query,
                            options.active_match,
                            &mut match_counter,
                            &mut tbl.hit_active,
                            p,
                            dark,
                        );
                    }
                }
                Event::InlineMath(t) | Event::DisplayMath(t) => {
                    let t = t.as_ref();
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        let fmt = table_cell_format(
                            p,
                            dark,
                            style,
                            cell.is_header,
                            false,
                            true,
                            strong,
                            emphasis,
                            strike,
                            html_style,
                            false,
                            link_color,
                        );
                        let is_strong = cell.is_header || strong > 0 || html_style.strong > 0;
                        cell.record_metrics(t, true, is_strong);
                        append_with_find(
                            cell.content.part(InlineTarget::Plain),
                            t,
                            fmt,
                            query,
                            options.active_match,
                            &mut match_counter,
                            &mut tbl.hit_active,
                            p,
                            dark,
                        );
                    }
                }
                Event::FootnoteReference(label) => {
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        let tag = format!("[{}]", label.as_ref());
                        cell.record_metrics(&tag, true, false);
                        cell.content.part(InlineTarget::Plain).append(
                            &tag,
                            0.0_f32,
                            egui::TextFormat {
                                font_id: FontId::new(
                                    (9.5_f32 * mono_scale).clamp(8.5_f32, 22.0_f32),
                                    theme::font_mono_bold(),
                                ),
                                color: p.ink(p.accent),
                                valign: Align::TOP,
                                ..Default::default()
                            },
                        );
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some(cell) = tbl.rows.last_mut().and_then(|r| r.last_mut()) {
                        let fmt = table_cell_format(
                            p,
                            dark,
                            style,
                            cell.is_header,
                            false,
                            false,
                            strong,
                            emphasis,
                            strike,
                            html_style,
                            false,
                            link_color,
                        );
                        cell.break_word();
                        cell.content.part(InlineTarget::Plain).append(" ", 0.0_f32, fmt);
                    }
                }
                Event::End(TagEnd::Table) => {
                    strong = 0;
                    emphasis = 0;
                    strike = 0;
                    html_style.reset();
                    active_link = None;
                    active_image = None;
                    if tbl.hit_active && options.scroll_to_match {
                        ui.scroll_to_cursor(Some(Align::Center));
                    }
                    let alignments = tbl.alignments;
                    let rows = std::mem::take(&mut tbl.rows);
                    if let Some(i) = render_table_block(
                        ui,
                        alignments,
                        rows,
                        base,
                        quote,
                        details_stack.len(),
                        names,
                        style,
                        p,
                        dark,
                    ) {
                        follow.set(Some(i));
                    }
                    table = None;
                }
                _ => {}
            }
            continue;
        }

        if let Some((alt_buf, _)) = &mut active_image {
            match event {
                Event::Text(t) | Event::Code(t) | Event::InlineMath(t) => {
                    alt_buf.push_str(t.as_ref());
                    continue;
                }
                Event::SoftBreak | Event::HardBreak => {
                    alt_buf.push(' ');
                    continue;
                }
                Event::End(TagEnd::Image) => {}
                _ => continue,
            }
        }

        let in_alert = quote_frames.last().and_then(|f| f.4).is_some();
        let format_for = move |mono: bool, is_link: bool| {
            let eff_strong = strong > 0 || html_style.strong > 0;
            let eff_em = emphasis > 0 || html_style.em > 0;
            let eff_strike = strike > 0 || html_style.strike > 0;
            let eff_mono = mono || html_style.code > 0;
            let eff_kbd = html_style.kbd > 0;
            let eff_mark = html_style.mark > 0;
            let eff_sup = html_style.sup > 0;
            let eff_sub = html_style.sub > 0 && !eff_sup;
            let eff_underline = html_style.underline > 0;
            let is_pull_quote = quote > 0 && !in_alert;

            let (mut font_id, synthetic_italics) = if eff_kbd {
                (
                    FontId::new(
                        (style.mono_size * 0.90_f32).clamp(8.5_f32, 28.0_f32),
                        theme::font_mono_bold(),
                    ),
                    eff_em,
                )
            } else if eff_mono {
                let family = if eff_strong {
                    theme::font_mono_bold()
                } else {
                    FontFamily::Monospace
                };
                (FontId::new(style.inline_code_size(), family), eff_em)
            } else if let Some(level) = heading {
                let heading_size = match level {
                    HeadingLevel::H1 => 21.0_f32,
                    HeadingLevel::H2 => 17.5_f32,
                    HeadingLevel::H3 => 15.0_f32,
                    HeadingLevel::H4 => 13.5_f32,
                    HeadingLevel::H5 => 13.0_f32,
                    HeadingLevel::H6 => 12.5_f32,
                };
                (
                    FontId::new(heading_size * scale, theme::font_semibold()),
                    eff_em,
                )
            } else if is_pull_quote {
                if eff_strong {
                    (
                        FontId::new(style.body_size, theme::font_semibold()),
                        true,
                    )
                } else {
                    (FontId::new(style.body_size, theme::font_italic()), false)
                }
            } else if eff_strong {
                (
                    FontId::new(style.body_size, theme::font_semibold()),
                    eff_em,
                )
            } else if eff_em {
                (FontId::new(style.body_size, theme::font_italic()), false)
            } else {
                (FontId::proportional(style.body_size), false)
            };
            if eff_sup || eff_sub {
                font_id.size = (font_id.size * 0.72_f32).clamp(7.5_f32, 28.0_f32);
            }

            let code_bg = options
                .inline_code_bg
                .unwrap_or(if dark { p.plinth } else { p.header });
            let (background, color, expand_bg) = if eff_kbd {
                let kbd_bg = if dark {
                    p.hover.lerp_to_gamma(p.border, 0.35_f32)
                } else {
                    p.hover.lerp_to_gamma(p.border, 0.25_f32)
                };
                (
                    kbd_bg,
                    if is_link {
                        p.ink_on(link_color, kbd_bg)
                    } else {
                        p.ink_on(strong_ink(dark), kbd_bg)
                    },
                    2.4_f32,
                )
            } else if eff_mark {
                let mark_bg = p
                    .amber
                    .gamma_multiply(if dark { 0.30_f32 } else { 0.28_f32 });
                (
                    mark_bg,
                    if is_link {
                        p.ink_on(link_color, mark_bg)
                    } else {
                        p.ink_on(p.text, mark_bg)
                    },
                    0.5_f32,
                )
            } else if eff_mono {
                (
                    code_bg,
                    if is_link {
                        p.ink_on(link_color, code_bg)
                    } else {
                        p.ink_on(p.accent, code_bg)
                    },
                    2.0_f32,
                )
            } else {
                let ink = if is_link {
                    link_color
                } else if matches!(heading, Some(HeadingLevel::H5 | HeadingLevel::H6)) {
                    if eff_strong {
                        p.text
                    } else {
                        p.muted
                    }
                } else if heading.is_some() {
                    if eff_strong {
                        strong_ink(dark)
                    } else {
                        p.text
                    }
                } else if is_pull_quote {
                    if eff_strong {
                        strong_ink(dark)
                    } else {
                        p.text.lerp_to_gamma(p.muted, 0.22_f32)
                    }
                } else {
                    body_ink(p, dark, eff_strong)
                };
                (Color32::TRANSPARENT, ink, 0.0_f32)
            };
            // Do not force the full body `line_height` onto `<sup>`/`<sub>`: in `epaint`
            // `valign` offsets by `valign.to_factor() * (max_row_height - glyph.line_height)`,
            // so matching `max_row_height` zeroes the offset and leaves `<sub>` raised at the top.
            let line_height = if eff_sup {
                None
            } else if eff_sub {
                if heading.is_none() && !eff_mono && !eff_kbd {
                    None
                } else {
                    let factor = if eff_mono || eff_kbd {
                        1.08_f32
                    } else {
                        1.0_f32
                    };
                    Some(font_id.size * factor)
                }
            } else if heading.is_none() && !eff_mono && !eff_kbd && !eff_mark {
                Some(style.line_height().max(font_id.size * 1.35_f32))
            } else {
                None
            };
            let mut fmt = egui::TextFormat {
                font_id,
                extra_letter_spacing: if eff_kbd { 0.25_f32 } else { 0.0_f32 },
                line_height,
                color,
                italics: synthetic_italics,
                underline: if is_link {
                    Stroke::new(0.85_f32, color.gamma_multiply(0.55_f32))
                } else if eff_underline {
                    Stroke::new(1.0_f32, color.gamma_multiply(0.75_f32))
                } else {
                    Stroke::NONE
                },
                strikethrough: if eff_strike {
                    Stroke::new(1.0_f32, p.muted)
                } else {
                    Stroke::NONE
                },
                background,
                expand_bg,
                ..Default::default()
            };
            if eff_sup {
                fmt.valign = Align::TOP;
            } else if eff_sub {
                fmt.valign = Align::BOTTOM;
            } else if eff_kbd || eff_mono {
                fmt.valign = Align::Center;
            } else if eff_mark && heading.is_none() {
                // Keep `<mark>` baseline aligned with body text while bounding its
                // highlight box to natural glyph height so wrapped lines never collide.
                fmt.valign = Align::TOP;
            }
            fmt
        };

        let details_depth = details_stack.len();
        match event {
            Event::Start(Tag::MetadataBlock(_)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                metadata_block = Some(Cow::Borrowed(""));
            }
            Event::Start(Tag::HtmlBlock) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                html_block = Some(String::new());
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                let language = match kind {
                    CodeBlockKind::Fenced(l) => l.split_whitespace().next().unwrap_or(""),
                    _ => "",
                };
                code_block = Some((language, Cow::Borrowed("")));
            }
            Event::Start(Tag::Table(alignments)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                table = Some(TableState {
                    alignments: alignments.as_slice(),
                    rows: vec![],
                    in_head: false,
                    hit_active: false,
                });
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let level = *level;
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                if matches!(level, HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3) {
                    finish_section_marker(ui, &mut active_section_marker, p);
                }
                heading = Some(level);
                ui.add_space(
                    match level {
                        HeadingLevel::H1 => 10.0_f32,
                        HeadingLevel::H2 => 8.0_f32,
                        _ => 5.0_f32,
                    } * scale,
                );
                if matches!(level, HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3) {
                    let ord = h13_ordinal;
                    h13_ordinal += 1;
                    if options.scroll_to_heading == Some(ord) {
                        ui.scroll_to_cursor(Some(Align::TOP));
                    }
                    if let Some(&(_, tone)) = options
                        .section_markers
                        .iter()
                        .find(|&&(marker_ord, _)| marker_ord == ord)
                    {
                        let slot = ui.painter().add(egui::Shape::Noop);
                        let top_y = ui.cursor().top();
                        active_section_marker = Some((slot, top_y, tone));
                    }
                }
            }
            Event::End(TagEnd::Heading(level)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                heading = None;
                html_style.reset();
                if matches!(*level, HeadingLevel::H1)
                    && !preserve_lines
                    && quote == 0
                    && details_depth == 0
                {
                    paint_heading_underline(ui, p, style);
                }
                ui.add_space(4.0_f32 * scale);
            }
            Event::End(TagEnd::Paragraph)
                if flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para) =>
            {
                ui.add_space(3.0_f32 * scale);
            }
            Event::End(TagEnd::Item) => {
                let flushed = flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                pending_item_prefix = None;
                if flushed {
                    ui.add_space(3.0_f32 * scale);
                }
            }
            Event::Start(Tag::Strong) => strong += 1,
            Event::End(TagEnd::Strong) => strong = strong.saturating_sub(1),
            Event::Start(Tag::Emphasis) => emphasis += 1,
            Event::End(TagEnd::Emphasis) => emphasis = emphasis.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => strike += 1,
            Event::End(TagEnd::Strikethrough) => strike = strike.saturating_sub(1),
            Event::Start(Tag::BlockQuote(kind)) => {
                let kind = *kind;
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                quote += 1;
                ui.add_space(3.0_f32 * scale);
                let slot = ui.painter().add(egui::Shape::Noop);
                let top_y = ui.cursor().top();
                quote_frames.push((slot, top_y, quote, details_depth, kind));
                ui.add_space(6.0_f32 * scale);
                if let Some(alert) = kind {
                    let (tag_label, raw_tone) = alert_style(alert, p);
                    let tone = p.ink(raw_tone);
                    let pill_fill = tone.gamma_multiply(if dark { 0.18_f32 } else { 0.13_f32 });
                    let pill_ink = p.ink_on(raw_tone, pill_fill);
                    let indent = (quote as f32) * style.quote_indent_step()
                        + (details_depth as f32) * 12.0_f32 * scale;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        ui.add_space(indent);
                        egui::Frame::new()
                            .fill(pill_fill)
                            .stroke(Stroke::new(0.75_f32, tone.gamma_multiply(0.38_f32)))
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    design::mono_bold(
                                        tag_label,
                                        (11.0_f32 * mono_scale).clamp(8.5_f32, 22.0_f32),
                                    )
                                    .color(pill_ink),
                                );
                            });
                    });
                    ui.add_space(4.0_f32 * scale);
                }
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                ui.add_space(4.0_f32 * scale);
                if let Some((slot, top_y, depth, det_depth, kind)) = quote_frames.pop() {
                    let bottom_y = ui.cursor().top().max(top_y + 20.0_f32 * scale);
                    let det_pad = (det_depth as f32) * 12.0_f32 * scale;
                    let left = ui.max_rect().left()
                        + det_pad
                        + ((depth.saturating_sub(1)) as f32) * style.quote_indent_step();
                    let right = (ui.max_rect().right() - det_pad).max(left + 20.0_f32);
                    let plate_rect =
                        Rect::from_min_max(egui::pos2(left, top_y), egui::pos2(right, bottom_y));
                    let rail_w = if kind.is_some() { 3.5_f32 } else { 3.0_f32 };
                    let rail_rect = Rect::from_min_max(
                        egui::pos2(left, top_y),
                        egui::pos2((left + rail_w).min(right), bottom_y),
                    );
                    let (rail_color, plate_fill, border_color) = if let Some(alert) = kind {
                        let (_, raw_tone) = alert_style(alert, p);
                        let rail = p.ink(raw_tone);
                        let fill = p.panel.lerp_to_gamma(
                            raw_tone,
                            if dark { 0.10_f32 } else { 0.065_f32 },
                        );
                        let border =
                            rail.gamma_multiply(if dark { 0.34_f32 } else { 0.28_f32 });
                        (rail, fill, border)
                    } else {
                        let rail = if depth == 1 { p.accent } else { p.amber };
                        let fill = p.panel.lerp_to_gamma(
                            rail,
                            if dark { 0.07_f32 } else { 0.055_f32 },
                        );
                        (rail, fill, p.hairline)
                    };
                    let corners = CornerRadius {
                        nw: 2,
                        sw: 2,
                        ne: 5,
                        se: 5,
                    };
                    ui.painter().set(
                        slot,
                        egui::Shape::Vec(vec![
                            egui::epaint::RectShape::filled(plate_rect, corners, plate_fill).into(),
                            egui::epaint::RectShape::stroke(
                                plate_rect,
                                corners,
                                Stroke::new(0.75_f32, border_color),
                                egui::StrokeKind::Inside,
                            )
                            .into(),
                            egui::epaint::RectShape::filled(
                                rail_rect,
                                CornerRadius::same(2),
                                rail_color,
                            )
                            .into(),
                        ]),
                    );
                }
                quote = quote.saturating_sub(1);
                ui.add_space(4.0_f32 * scale);
            }
            Event::Start(Tag::List(start)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                lists.push(*start);
            }
            Event::End(TagEnd::List(_)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                pending_item_prefix = None;
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                let depth = lists.len().saturating_sub(1);
                let ordered_num = if let Some(Some(n)) = lists.last_mut() {
                    let current = *n;
                    *n += 1;
                    Some(current)
                } else {
                    None
                };
                pending_item_prefix = Some(match ordered_num {
                    Some(number) => ListItemPrefix::Ordered { depth, number },
                    None => ListItemPrefix::Bullet { depth },
                });
            }
            Event::TaskListMarker(done) => {
                let done = *done;
                let depth = pending_item_prefix
                    .take()
                    .map_or_else(|| lists.len().saturating_sub(1), ListItemPrefix::depth);
                para.list_prefix = Some(ListItemPrefix::Checkbox {
                    depth,
                    checked: done,
                });
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                ui.add_space(4.0_f32 * scale);
                let tag = format!("[^{}] ", label.as_ref());
                para.part(InlineTarget::Plain).append(
                    &tag,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(
                            (11.0_f32 * mono_scale).clamp(8.5_f32, 26.0_f32),
                            theme::font_mono_bold(),
                        ),
                        color: p.ink(p.accent),
                        ..Default::default()
                    },
                );
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                ui.add_space(3.0_f32 * scale);
            }
            Event::FootnoteReference(label) => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let tag = format!("[{}]", label.as_ref());
                para.part(InlineTarget::Plain).append(
                    &tag,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(
                            (10.0_f32 * mono_scale).clamp(8.5_f32, 24.0_f32),
                            theme::font_mono_bold(),
                        ),
                        color: p.ink(p.accent),
                        valign: Align::TOP,
                        ..Default::default()
                    },
                );
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                active_link = Some((Cow::Borrowed(dest_url.as_ref()), false));
            }
            Event::End(TagEnd::Link) => {
                if let Some((url, had_text)) = active_link.take() {
                    if !had_text && !url.is_empty() && !mark.closed_bound_link {
                        attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                        let pair = (url, true);
                        let target = current_inline_target(
                            bound,
                            Some(&pair),
                            issued.is_some(),
                            preserve_lines,
                        );
                        let is_link = !matches!(target, InlineTarget::Plain);
                        let url_str = pair.0.as_ref();
                        let fmt = format_for(false, is_link);
                        append_with_find(
                            para.part(target),
                            url_str,
                            fmt,
                            query,
                            options.active_match,
                            &mut match_counter,
                            &mut hit_active_in_para,
                            p,
                            dark,
                        );
                    }
                }
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                active_image = Some((String::new(), Cow::Borrowed(dest_url.as_ref())));
            }
            Event::End(TagEnd::Image) => {
                if let Some((label, target)) = active_image.take() {
                    let target_str = target.as_ref();
                    let can_render_block = issued.is_none()
                        && (base
                            .and_then(|b| resolve_local_image_uri(b, target_str))
                            .is_some()
                            || is_safe_data_image_uri(target_str));
                    if can_render_block {
                        flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                        let rendered = render_prose_image_block(
                            ui,
                            target_str,
                            &label,
                            base,
                            quote,
                            details_depth,
                            style,
                            p,
                        );
                        if !rendered {
                            attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                            let caption = if label.trim().is_empty() {
                                format!("[image: {target_str}]")
                            } else {
                                format!("[image: {}]", label.trim())
                            };
                            para.part(InlineTarget::PassiveLink(target)).append(
                                &caption,
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: FontId::monospace(style.table_mono_size()),
                                    color: p.muted,
                                    background: if dark { p.plinth } else { p.header },
                                    expand_bg: 1.5_f32,
                                    ..Default::default()
                                },
                            );
                        }
                    } else {
                        attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                        let caption = if label.trim().is_empty() {
                            format!("[image: {target_str}]")
                        } else {
                            format!("[image: {}]", label.trim())
                        };
                        let img_target = if active_link.is_some() {
                            if let Some((_, had_text)) = &mut active_link {
                                *had_text = true;
                            }
                            current_inline_target(
                                bound,
                                active_link.as_ref(),
                                issued.is_some(),
                                preserve_lines,
                            )
                        } else if issued.is_none()
                            && validated_external_http_url(target_str).is_some()
                        {
                            InlineTarget::WebLink(target)
                        } else {
                            InlineTarget::PassiveLink(target)
                        };
                        let is_link = matches!(
                            img_target,
                            InlineTarget::WebLink(_) | InlineTarget::IssuedFile(_)
                        );
                        let img_bg = if dark { p.plinth } else { p.header };
                        para.part(img_target).append(
                            &caption,
                            0.0_f32,
                            egui::TextFormat {
                                font_id: FontId::monospace(style.table_mono_size()),
                                color: if is_link {
                                    p.ink_on(link_color, img_bg)
                                } else {
                                    p.muted
                                },
                                background: img_bg,
                                expand_bg: 1.5_f32,
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            Event::InlineMath(t) => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let t = t.as_ref();
                let (math_bg, math_fg, _) = math_colors(p, dark);
                let eff_strong = strong > 0 || html_style.strong > 0;
                let eff_em = emphasis > 0 || html_style.em > 0;
                let fmt = egui::TextFormat {
                    font_id: FontId::new(
                        style.inline_code_size(),
                        if eff_strong {
                            theme::font_mono_bold()
                        } else {
                            FontFamily::Monospace
                        },
                    ),
                    color: math_fg,
                    italics: eff_em,
                    background: math_bg,
                    expand_bg: 2.0_f32,
                    valign: Align::Center,
                    ..Default::default()
                };
                append_with_find(
                    para.part(InlineTarget::Plain),
                    t,
                    fmt,
                    query,
                    options.active_match,
                    &mut match_counter,
                    &mut hit_active_in_para,
                    p,
                    dark,
                );
            }
            Event::DisplayMath(t) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                math_index += 1;
                let expr = t.as_ref().trim();
                let math_copy_id = ui.id().with(("md-math-plate-copy", math_index));
                let (math_bg, math_fg, math_rail) = math_colors(p, dark);
                let mut math_job = egui::text::LayoutJob::default();
                let mut hit_here = false;
                append_with_find(
                    &mut math_job,
                    expr,
                    egui::TextFormat {
                        font_id: FontId::monospace(
                            (13.0_f32 * mono_scale).clamp(10.0_f32, 32.0_f32),
                        ),
                        color: math_fg,
                        ..Default::default()
                    },
                    query,
                    options.active_match,
                    &mut match_counter,
                    &mut hit_here,
                    p,
                    dark,
                );
                if hit_here && options.scroll_to_match {
                    ui.scroll_to_cursor(Some(Align::Center));
                }
                let render_math_plate = |ui: &mut Ui| {
                    let plate = egui::Frame::new()
                        .fill(math_bg)
                        .stroke(Stroke::new(1.0_f32, math_rail.gamma_multiply(0.32_f32)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(1.0_f32));
                            ui.horizontal(|ui| {
                                ui.label(
                                    design::mono_bold(
                                        "MATH",
                                        (10.0_f32 * mono_scale).clamp(8.5_f32, 20.0_f32),
                                    )
                                    .color(math_rail),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(Align::Center),
                                    |ui| {
                                        chrome_kit::copy_button_with_feedback(
                                            ui,
                                            math_copy_id,
                                            "Copy",
                                            expr,
                                            p,
                                        )
                                        .on_hover_text("Copy TeX math expression");
                                    },
                                );
                            });
                            ui.add_space(2.0_f32 * scale);
                            egui::ScrollArea::horizontal()
                                .id_salt(("md-math-plate", math_index, expr.len()))
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(math_job)
                                            .selectable(true)
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                });
                        });
                    let rect = plate.response.rect;
                    let rail_rect = Rect::from_min_max(
                        rect.min,
                        egui::pos2((rect.left() + 3.0_f32).min(rect.right()), rect.bottom()),
                    );
                    ui.painter().rect_filled(
                        rail_rect,
                        CornerRadius {
                            nw: 6,
                            sw: 6,
                            ne: 0,
                            se: 0,
                        },
                        math_rail.gamma_multiply(0.75_f32),
                    );
                };
                let left_indent = (quote as f32) * style.quote_indent_step()
                    + (details_depth as f32) * 12.0_f32 * scale;
                let right_pad = (if quote > 0 {
                    10.0_f32 * scale
                } else {
                    0.0_f32
                }) + (if details_depth > 0 {
                    12.0_f32 * scale
                } else {
                    0.0_f32
                });
                if left_indent > 0.0_f32 {
                    let max_w = (ui.available_width() - left_indent - right_pad).max(120.0_f32);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        ui.add_space(left_indent);
                        ui.vertical(|ui| {
                            ui.set_width(max_w);
                            render_math_plate(ui);
                        });
                    });
                } else {
                    render_math_plate(ui);
                }
                ui.add_space(5.0_f32 * scale);
            }
            Event::Html(t) => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                process_html_block(
                    ui,
                    t.as_ref(),
                    &mut details_stack,
                    &mut details_index,
                    base,
                    quote,
                    &query_lower,
                    &mut match_counter,
                    &mut html_block_index,
                    p,
                    dark,
                    style,
                );
            }
            Event::InlineHtml(t) => {
                let raw = t.as_ref();
                match classify_inline_html(raw, &mut html_style) {
                    InlineHtmlAction::Consumed => {}
                    InlineHtmlAction::LineBreak => {
                        attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                        let target = current_inline_target(
                            bound,
                            active_link.as_ref(),
                            issued.is_some(),
                            preserve_lines,
                        );
                        let is_link = !matches!(target, InlineTarget::Plain);
                        para.part(target)
                            .append("\n", 0.0_f32, format_for(false, is_link));
                    }
                    InlineHtmlAction::Rule => {
                        flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                        let left_indent = (quote as f32) * style.quote_indent_step()
                            + (details_depth as f32) * 12.0_f32 * scale;
                        let right_pad = (if quote > 0 {
                            10.0_f32 * scale
                        } else {
                            0.0_f32
                        }) + (if details_depth > 0 {
                            12.0_f32 * scale
                        } else {
                            0.0_f32
                        });
                        if left_indent > 0.0_f32 {
                            let max_w =
                                (ui.available_width() - left_indent - right_pad).max(60.0_f32);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0_f32;
                                ui.add_space(left_indent);
                                ui.vertical(|ui| {
                                    ui.set_width(max_w);
                                    paint_markdown_rule(ui, p, style);
                                });
                            });
                        } else {
                            paint_markdown_rule(ui, p, style);
                        }
                    }
                    InlineHtmlAction::OpenLink(href) => {
                        active_link = Some((Cow::Owned(href), false));
                    }
                    InlineHtmlAction::CloseLink => {
                        if let Some((url, had_text)) = active_link.take() {
                            if !had_text && !url.is_empty() {
                                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                                let pair = (url, true);
                                let target = current_inline_target(
                                    bound,
                                    Some(&pair),
                                    issued.is_some(),
                                    preserve_lines,
                                );
                                let is_link = !matches!(target, InlineTarget::Plain);
                                let url_str = pair.0.as_ref();
                                let fmt = format_for(false, is_link);
                                append_with_find(
                                    para.part(target),
                                    url_str,
                                    fmt,
                                    query,
                                    options.active_match,
                                    &mut match_counter,
                                    &mut hit_active_in_para,
                                    p,
                                    dark,
                                );
                            }
                        }
                    }
                    InlineHtmlAction::Image { src, alt } => {
                        let can_render_block = issued.is_none()
                            && (base.and_then(|b| resolve_local_image_uri(b, &src)).is_some()
                                || is_safe_data_image_uri(&src));
                        let rendered = if can_render_block {
                            flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                            render_prose_image_block(
                                ui,
                                &src,
                                &alt,
                                base,
                                quote,
                                details_depth,
                                style,
                                p,
                            )
                        } else {
                            false
                        };
                        if !rendered {
                            attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                            let caption = if alt.trim().is_empty() {
                                format!("[image: {src}]")
                            } else {
                                format!("[image: {}]", alt.trim())
                            };
                            let img_target = if active_link.is_some() {
                                if let Some((_, had_text)) = &mut active_link {
                                    *had_text = true;
                                }
                                current_inline_target(
                                    bound,
                                    active_link.as_ref(),
                                    issued.is_some(),
                                    preserve_lines,
                                )
                            } else if issued.is_none()
                                && validated_external_http_url(&src).is_some()
                            {
                                InlineTarget::WebLink(Cow::Owned(src))
                            } else {
                                InlineTarget::PassiveLink(Cow::Owned(src))
                            };
                            let is_link = matches!(
                                img_target,
                                InlineTarget::WebLink(_) | InlineTarget::IssuedFile(_)
                            );
                            let img_bg = if dark { p.plinth } else { p.header };
                            para.part(img_target).append(
                                &caption,
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: FontId::monospace(style.table_mono_size()),
                                    color: if is_link {
                                        p.ink_on(link_color, img_bg)
                                    } else {
                                        p.muted
                                    },
                                    background: img_bg,
                                    expand_bg: 1.5_f32,
                                    ..Default::default()
                                },
                            );
                        }
                    }
                    InlineHtmlAction::OpenDetails { open } => {
                        flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                        let frame = open_details_frame(
                            ui,
                            &mut details_index,
                            false,
                            open,
                            "",
                            quote,
                            details_stack.len(),
                            p,
                            dark,
                            style,
                        );
                        details_stack.push(frame);
                    }
                    InlineHtmlAction::CloseDetails => {
                        flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                        if let Some(frame) = details_stack.pop() {
                            close_details_frame(ui, frame, p, dark, style);
                        }
                    }
                    InlineHtmlAction::Literal(lit) => {
                        attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                        if let Some((_, had_text)) = &mut active_link {
                            *had_text = true;
                        }
                        let target = current_inline_target(
                            bound,
                            active_link.as_ref(),
                            issued.is_some(),
                            preserve_lines,
                        );
                        let is_link = !matches!(target, InlineTarget::Plain);
                        let fmt = format_for(false, is_link);
                        append_with_find(
                            para.part(target),
                            lit,
                            fmt,
                            query,
                            options.active_match,
                            &mut match_counter,
                            &mut hit_active_in_para,
                            p,
                            dark,
                        );
                    }
                }
            }
            Event::Text(t) => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let t = t.as_ref();
                if let Some((_, had_text)) = &mut active_link {
                    *had_text = true;
                }
                let target = current_inline_target(
                    bound,
                    active_link.as_ref(),
                    issued.is_some(),
                    preserve_lines,
                );
                let is_link = !matches!(target, InlineTarget::Plain);
                let fmt = format_for(false, is_link);
                append_with_find(
                    para.part(target),
                    t,
                    fmt,
                    query,
                    options.active_match,
                    &mut match_counter,
                    &mut hit_active_in_para,
                    p,
                    dark,
                );
            }
            Event::Code(t) => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let t = t.as_ref();
                if let Some((_, had_text)) = &mut active_link {
                    *had_text = true;
                }
                let target = current_inline_target(
                    bound,
                    active_link.as_ref(),
                    issued.is_some(),
                    preserve_lines,
                );
                let is_link = !matches!(target, InlineTarget::Plain);
                let fmt = format_for(true, is_link);
                append_with_find(
                    para.part(target),
                    t,
                    fmt,
                    query,
                    options.active_match,
                    &mut match_counter,
                    &mut hit_active_in_para,
                    p,
                    dark,
                );
            }
            Event::SoftBreak => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let target = current_inline_target(
                    bound,
                    active_link.as_ref(),
                    issued.is_some(),
                    preserve_lines,
                );
                let is_link = !matches!(target, InlineTarget::Plain);
                para.part(target).append(
                    if preserve_lines { "\n" } else { " " },
                    0.0_f32,
                    format_for(false, is_link),
                );
            }
            Event::HardBreak => {
                attach_list_prefix(&mut para, &mut pending_item_prefix, &lists);
                let target = current_inline_target(
                    bound,
                    active_link.as_ref(),
                    issued.is_some(),
                    preserve_lines,
                );
                let is_link = !matches!(target, InlineTarget::Plain);
                para.part(target)
                    .append("\n", 0.0_f32, format_for(false, is_link));
            }
            Event::Rule => {
                flush(ui, &mut para, quote, details_depth, &mut hit_active_in_para);
                let left_indent = (quote as f32) * style.quote_indent_step()
                    + (details_depth as f32) * 12.0_f32 * scale;
                let right_pad = (if quote > 0 {
                    10.0_f32 * scale
                } else {
                    0.0_f32
                }) + (if details_depth > 0 {
                    12.0_f32 * scale
                } else {
                    0.0_f32
                });
                if left_indent > 0.0_f32 {
                    let max_w = (ui.available_width() - left_indent - right_pad).max(60.0_f32);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        ui.add_space(left_indent);
                        ui.vertical(|ui| {
                            ui.set_width(max_w);
                            paint_markdown_rule(ui, p, style);
                        });
                    });
                } else {
                    paint_markdown_rule(ui, p, style);
                }
            }
            _ => {}
        }
    }
    flush(
        ui,
        &mut para,
        quote,
        details_stack.len(),
        &mut hit_active_in_para,
    );
    while let Some(frame) = details_stack.pop() {
        close_details_frame(ui, frame, p, dark, style);
    }
    finish_section_marker(ui, &mut active_section_marker, p);
    (
        follow.get(),
        MarkdownRenderReport {
            match_count: match_counter,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_attr_scanners_terminate_on_malformed_gt_and_equals() {
        assert_eq!(extract_html_attr("> src=\"a.png\"", "src"), None);
        assert_eq!(extract_html_attr("foo=1> src=\"a.png\"", "src"), None);
        assert_eq!(extract_html_attr("= > src=\"a.png\"", "src"), None);
        assert_eq!(
            extract_html_attr("alt=\"hi\" src=\"chart.png\" > extra", "src").as_deref(),
            Some("chart.png")
        );
        assert!(!has_html_bool_attr("> open", "open"));
        assert!(!has_html_bool_attr("a=b> open", "open"));
        assert!(has_html_bool_attr("class=note open>", "open"));
        assert_eq!(
            extract_html_img_srcs("<p><IMG src=\"fig1.png\"><img src='fig2.svg' /></p>"),
            vec!["fig1.png".to_owned(), "fig2.svg".to_owned()]
        );
    }
}
