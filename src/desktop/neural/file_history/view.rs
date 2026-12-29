use super::*;
use crate::desktop::renderers::kicad::diff::{
    paint_kicad_diff_interactive, KicadDiffViewState,
};
use crate::desktop::renderers::{probe_path, ShellAction};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

const PAIR_STATE_LRU_CAP: usize = 4;
const MAX_CONCURRENT_IMAGE_DIFF_DECODES: usize = 2;

#[derive(Clone)]
struct PairStateLru<V> {
    entries: VecDeque<((String, String), V)>,
}

impl<V> Default for PairStateLru<V> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }
}

impl<V: Clone> PairStateLru<V> {
    fn get(&mut self, previous_ref: &str, current_ref: &str) -> Option<V> {
        let pos = self
            .entries
            .iter()
            .rposition(|((p, c), _)| p == previous_ref && c == current_ref)?;
        if pos + 1 < self.entries.len() {
            if let Some(entry) = self.entries.remove(pos) {
                self.entries.push_back(entry);
            }
        }
        self.entries.back().map(|(_, v)| v.clone())
    }

    fn insert(&mut self, previous_ref: &str, current_ref: &str, value: V) {
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|((p, c), _)| p == previous_ref && c == current_ref)
        {
            self.entries.remove(pos);
        }
        while self.entries.len() >= PAIR_STATE_LRU_CAP {
            self.entries.pop_front();
        }
        self.entries
            .push_back(((previous_ref.to_owned(), current_ref.to_owned()), value));
    }
}

fn kicad_ui_state_lru_id() -> egui::Id {
    egui::Id::new("file-history-kicad-diff-state-lru-v1")
}

fn image_diff_mode_lru_id() -> egui::Id {
    egui::Id::new("file-history-image-diff-mode-lru-v1")
}

#[derive(Clone, Copy)]
struct PixelDiffMetrics {
    resized: bool,
    overlap_changed_pct: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ImageDiffJobKey {
    previous_ref: String,
    current_ref: String,
    is_svg: bool,
}

struct DecodedImageDiffPayload {
    before: Option<Result<(egui::ColorImage, u32, u32), String>>,
    after: Result<(egui::ColorImage, u32, u32), String>,
}

#[derive(Default)]
struct ImageDiffAsyncInner {
    desired: Option<ImageDiffJobKey>,
    in_flight: HashSet<ImageDiffJobKey>,
    ready: Option<(ImageDiffJobKey, DecodedImageDiffPayload)>,
}

#[derive(Clone, Default)]
struct ImageDiffAsyncHandle(Arc<Mutex<ImageDiffAsyncInner>>);

fn image_diff_async_state_id() -> egui::Id {
    egui::Id::new("file-history-image-diff-async-v1")
}

type PixelDiffReadyEntry = (
    ImageDiffJobKey,
    Result<(egui::ColorImage, PixelDiffMetrics), String>,
);

#[derive(Default)]
struct PixelDiffAsyncInner {
    desired: Option<ImageDiffJobKey>,
    in_flight: HashSet<ImageDiffJobKey>,
    ready: Option<PixelDiffReadyEntry>,
}

#[derive(Clone, Default)]
struct PixelDiffAsyncHandle(Arc<Mutex<PixelDiffAsyncInner>>);

fn pixel_diff_async_state_id() -> egui::Id {
    egui::Id::new("file-history-pixel-diff-async-v1")
}

#[derive(Clone, Default)]
struct KicadComparisonUiState {
    kicad_diff_state: KicadDiffViewState,
    show_kicad_line_diff: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ImageDiffMode {
    #[default]
    SideBySide,
    PixelDiff,
    AfterOnly,
    BeforeOnly,
}

const IMAGE_DIFF_LRU_CAP: usize = 12;

#[derive(Clone)]
struct DecodedImageSide {
    texture: egui::TextureHandle,
    orig_w: u32,
    orig_h: u32,
}

#[derive(Clone)]
struct CachedImageDiff {
    before: Option<Result<DecodedImageSide, String>>,
    after: Result<DecodedImageSide, String>,
    pixel_diff: Option<Result<(egui::TextureHandle, PixelDiffMetrics), String>>,
}

#[derive(Clone)]
struct ImageDiffCacheEntry {
    previous_ref: String,
    current_ref: String,
    is_svg: bool,
    value: CachedImageDiff,
}

#[derive(Clone, Default)]
struct ImageDiffLruCache {
    entries: VecDeque<ImageDiffCacheEntry>,
}

impl ImageDiffLruCache {
    fn get(
        &mut self,
        previous_ref: &str,
        current_ref: &str,
        is_svg: bool,
    ) -> Option<CachedImageDiff> {
        let pos = self.entries.iter().rposition(|entry| {
            entry.is_svg == is_svg
                && entry.previous_ref == previous_ref
                && entry.current_ref == current_ref
        })?;
        if pos + 1 < self.entries.len() {
            if let Some(entry) = self.entries.remove(pos) {
                self.entries.push_back(entry);
            }
        }
        self.entries.back().map(|entry| entry.value.clone())
    }

    fn insert(
        &mut self,
        previous_ref: String,
        current_ref: String,
        is_svg: bool,
        value: CachedImageDiff,
    ) {
        if let Some(pos) = self.entries.iter().rposition(|entry| {
            entry.is_svg == is_svg
                && entry.previous_ref == previous_ref
                && entry.current_ref == current_ref
        }) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= IMAGE_DIFF_LRU_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back(ImageDiffCacheEntry {
            previous_ref,
            current_ref,
            is_svg,
            value,
        });
    }
}

fn image_diff_lru_cache_id() -> egui::Id {
    egui::Id::new("file-history-image-diff-lru")
}

fn revision(reference: &str) -> &str {
    reference.rsplit_once('@').map_or("?", |(_, n)| n)
}

fn compact_asset_ref(reference: &str) -> std::borrow::Cow<'_, str> {
    let body = reference.strip_prefix("asset:").unwrap_or(reference);
    if let Some((id, rev)) = body.rsplit_once('@') {
        if let Some(suffix) = id.strip_prefix("asset-") {
            if suffix.len() > 10
                && suffix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                let head: String = suffix.chars().take(8).collect();
                return std::borrow::Cow::Owned(format!("asset-{head}…@{rev}"));
            }
        }
        if id.len() > 12
            && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && id.bytes().any(|b| b.is_ascii_digit())
        {
            let head: String = id.chars().take(8).collect();
            return std::borrow::Cow::Owned(format!("asset:{head}…@{rev}"));
        }
        if id.chars().count() > 24 {
            let head: String = id.chars().take(16).collect();
            return std::borrow::Cow::Owned(format!("asset:{head}…@{rev}"));
        }
    }
    std::borrow::Cow::Borrowed(reference)
}

fn verb(tool: &str) -> &'static str {
    match tool {
        "asset.save" => "Saved",
        "asset.organize" => "Organized",
        "asset.register" => "Registered",
        "asset.import" => "Imported",
        _ => "Retained",
    }
}

fn link(ui: &mut Ui, label: &str, target: Option<&str>, action: &mut Option<Action>) {
    if let Some(target) = target {
        evidence_link(ui.link(label), target, action);
    }
}

fn evidence_link(response: egui::Response, target: &str, action: &mut Option<Action>) {
    response.context_menu(|ui| {
        if ui.button("Copy reference").clicked() {
            ui.ctx().copy_text(target.to_owned());
            ui.close();
        }
    });
    let response = response.on_hover_ui(|ui| {
        // Hashes have no natural breakpoints. Keep even an enlarged
        // preview inside the viewport; Copy reference is always exact.
        let bounds = ui.ctx().content_rect().size();
        let width = (bounds.x - 24.).clamp(1., 460.);
        ui.set_max_width(width);
        let mut job = egui::text::LayoutJob::simple(
            target.into(),
            FontId::monospace(12.),
            ui.visuals().text_color(),
            width,
        );
        job.wrap.break_anywhere = true;
        job.wrap.max_rows = ((bounds.y - 24.) / 18.).floor().clamp(1., 8.) as usize;
        ui.add(egui::Label::new(job).wrap().show_tooltip_when_elided(false));
    });
    if response.clicked() {
        *action = Some(Action::Open(Target::File(target.into())));
    }
}

// The same pane moves between columns and tabs. Keep scroll position and
// expanded sections with the edition, not its current place in the UI tree.
fn reading_pane(ui: &mut Ui, id: egui::Id, height: f32, contents: impl FnOnce(&mut Ui)) {
    let clamped = height.max(60.0_f32);
    ui.scope_builder(egui::UiBuilder::new().id(id), |ui| {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .min_scrolled_height(clamped)
            .max_height(clamped)
            .show(ui, contents);
    });
}

fn status_pill(ui: &mut Ui, text: &str, tone: Color32, surface: Color32, dark: bool) {
    let p = theme::palette(ui);
    let fill = surface.lerp_to_gamma(tone, if dark { 0.22_f32 } else { 0.14_f32 });
    let ink = p.ink_on(tone, fill);
    let border = ink.gamma_multiply(0.40_f32);
    let galley = egui::WidgetText::from(design::mono_bold(text, 10.0_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
    let pad = egui::vec2(5.5_f32, 2.0_f32);
    let sz = egui::vec2(
        galley.size().x + pad.x * 2.0_f32,
        galley.size().y + pad.y * 2.0_f32,
    );
    let (rect, _) = ui.allocate_exact_size(sz, egui::Sense::hover());
    ui.painter().rect(
        rect,
        4.0_f32,
        fill,
        Stroke::new(0.8_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
}

impl App {
    pub(super) fn file_history_contents(
        &mut self,
        ui: &mut Ui,
        width: f32,
        height: f32,
        action: &mut Option<Action>,
    ) -> bool {
        ui.set_width(width);
        let p = theme::palette(ui);
        let page = self
            .file_history
            .page
            .result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .cloned();

        let path_title = if self.file_history.opened_path.is_empty() {
            self.file_history.opened.as_str()
        } else {
            self.file_history.opened_path.as_str()
        };
        let subtitle = match page.as_ref().and_then(|pg| pg["total"].as_u64()) {
            Some(total) => format!(
                "{path_title}  ·  {}",
                counted(total, "retained revision", "retained revisions")
            ),
            None => path_title.to_owned(),
        };

        let closed = design::sheet_header_bar(ui, "File history", Some(&subtitle), true);

        let compact = width < 760.0_f32 || height < 340.0_f32;
        if compact && page.is_some() {
            let rev_label = format!("Revision {}", revision(&self.file_history.selected));
            let total = page
                .as_ref()
                .and_then(|pg| pg["total"].as_u64())
                .map(|n| n as usize);
            design::segmented_tabs(
                ui,
                "file-history-compact-tabs",
                &mut self.file_history.show_list,
                &[
                    (false, rev_label.as_str(), None),
                    (true, "All revisions", total),
                ],
                None,
            );
            ui.add_space(6.0_f32);
        }

        let body_height = ui.available_height().max(120.0_f32);
        let list_id = egui::Id::new(("file-history-list", &self.file_history.opened));
        let detail_id = egui::Id::new(("file-history-edition", &self.file_history.selected));

        if let Some(page) = page.filter(|_| !compact) {
            let split_id = egui::Id::new(("file-history-split", &self.file_history.opened));
            let default_left = (width * 0.30_f32).clamp(240.0_f32, 330.0_f32);
            let max_left = (width * 0.48_f32).max(240.0_f32);
            ui.allocate_ui_with_layout(
                egui::vec2(width, body_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_size(egui::vec2(width, body_height));
                    ui.set_max_size(egui::vec2(width, body_height));
                    egui::SidePanel::left(split_id)
                        .resizable(true)
                        .default_width(default_left)
                        .width_range(210.0_f32..=max_left)
                        .frame(egui::Frame::new().fill(p.canvas).inner_margin(egui::Margin {
                            left: 0,
                            right: 10,
                            top: 2,
                            bottom: 2,
                        }))
                        .show_inside(ui, |ui| {
                            let h = ui.available_height().max(80.0_f32);
                            reading_pane(ui, list_id, h, |ui| self.revision_list(ui, &page, action));
                        });
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(p.canvas).inner_margin(egui::Margin {
                            left: 10,
                            right: 0,
                            top: 2,
                            bottom: 2,
                        }))
                        .show_inside(ui, |ui| {
                            let avail = ui.available_size();
                            ui.scope_builder(
                                egui::UiBuilder::new().id(detail_id),
                                |ui| {
                                    ui.set_min_size(egui::vec2(avail.x.max(120.0_f32), avail.y.max(80.0_f32)));
                                    self.history_pane(ui, false, action);
                                },
                            );
                        });
                },
            );
        } else {
            let list = compact && self.file_history.show_list;
            reading_pane(ui, if list { list_id } else { detail_id }, body_height, |ui| {
                self.history_pane(ui, list, action)
            });
        }

        closed
    }

    fn history_pane(&mut self, ui: &mut Ui, list: bool, action: &mut Option<Action>) {
        let p = theme::palette(ui);
        let history = &self.file_history;
        let loaded = history.page.result.clone();
        let current_ref = loaded
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|page| page["current_reference"].as_str());
        let current_unavailable = loaded
            .as_ref()
            .is_some_and(|r| r.as_ref().is_ok_and(|page| page["current_reference"].is_null()));
        let viewing_opened = history.selected == history.opened;
        let opened_is_head = current_ref == Some(history.opened.as_str());
        let viewing_head = current_ref == Some(history.selected.as_str());
        let show_nav_strip = !viewing_head
            || !viewing_opened
            || !opened_is_head
            || current_unavailable
            || history.page.pending.is_some();
        if show_nav_strip {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let mut focus = |ui: &mut Ui, label: String, r: &str| {
                    if r == history.selected || history.page.pending.is_some() {
                        ui.label(RichText::new(label).size(12.5_f32).color(p.muted))
                            .on_hover_text(r);
                    } else if ui
                        .link(RichText::new(label).size(12.5_f32))
                        .on_hover_text(r)
                        .clicked()
                    {
                        *action = Some(Action::Select(r.into()));
                    }
                };
                if opened_is_head {
                    if let Some(current) = current_ref {
                        focus(
                            ui,
                            format!("Current head {}", revision(current)),
                            current,
                        );
                    }
                } else {
                    focus(
                        ui,
                        format!("Opened revision {}", revision(&history.opened)),
                        &history.opened,
                    );
                    if let Some(current) = current_ref {
                        ui.weak("·");
                        focus(ui, format!("Current head {}", revision(current)), current);
                    } else if current_unavailable {
                        ui.weak("·  Current head unavailable");
                    }
                }
                if history.page.pending.is_some() {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(13.0_f32), egui::Sense::hover());
                    design::calm_spinner(ui, rect, p.ink(theme::TEAL));
                }
            });
            ui.add_space(4.0_f32);
            design::divider_h(ui);
            ui.add_space(6.0_f32);
        }

        let page = match loaded {
            None => {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Reading retained revisions…",
                    "Verifying revision chain, authorship, and byte digests.",
                    |_| {},
                );
                return;
            }
            Some(Err(reason)) => {
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "File history unavailable",
                    &reason,
                    |ui| {
                        if ui
                            .button("Retry history")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            *action = Some(Action::RetryHistory);
                        }
                        link(ui, "Open exact file", Some(&history.opened), action);
                    },
                );
                return;
            }
            Some(Ok(page)) => page,
        };
        if list {
            self.revision_list(ui, &page, action);
        } else if let Some(row) = rows(&page).iter().find(|r| r["reference"] == history.selected) {
            self.revision_detail(ui, row, &page["active_warnings"], action);
        } else if history.page.pending.is_some() {
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(13.0_f32), egui::Sense::hover());
                design::calm_spinner(ui, rect, p.ink(theme::TEAL));
                ui.weak("Locating this revision…");
            });
        } else {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No revisions on this page",
                "This page has no retained file revisions.",
                |_| {},
            );
        }
    }

    fn revision_list(&self, ui: &mut Ui, page: &Value, action: &mut Option<Action>) {
        let total = page["total"].as_u64().unwrap_or(0) as usize;
        let offset = page["offset"].as_u64().unwrap_or(0) as usize;
        let meta = counted(total as u64, "revision", "revisions");
        design::section_header(ui, "Retained revisions", Some(&meta));

        if total > PAGE {
            let ready = self.file_history.page.pending.is_none();
            let range_text = format!(
                "{}–{} of {total}",
                offset + 1,
                (offset + PAGE).min(total)
            );
            let (prev, next) = design::editorial_pager(
                ui,
                &range_text,
                ready && offset > 0,
                ready && offset + PAGE < total,
            );
            if prev {
                *action = Some(Action::Page(offset.saturating_sub(PAGE)));
            } else if next {
                *action = Some(Action::Page(offset + PAGE));
            }
            ui.add_space(4.0_f32);
        }

        let dark = ui.visuals().dark_mode;
        let max_bytes: u64 = rows(page)
            .iter()
            .filter_map(|r| r["bytes"].as_u64())
            .max()
            .unwrap_or(0);
        for row in rows(page) {
            let reference = s(row, "reference");
            ui.push_id(reference, |ui| {
                ui.add_space(5.0_f32);
                let selected = reference == self.file_history.selected;
                let p = theme::palette(ui);
                let highlight = if selected {
                    p.panel
                        .lerp_to_gamma(p.accent, if dark { 0.16_f32 } else { 0.12_f32 })
                } else {
                    p.panel
                };
                let border = if selected {
                    p.border_for(p.accent)
                } else {
                    p.hairline
                };
                let text_ink = p.ink_on(p.text, highlight);
                let muted_ink = p.ink_on(p.muted, highlight);
                let delta_pill: Option<(String, Color32)> = match row["changes"]["content"].as_str() {
                    Some("created") => Some(("initial".to_owned(), TEAL)),
                    Some("unchanged") => Some(("meta only".to_owned(), p.muted)),
                    Some("changed") => match row["changes"]["bytes_delta"].as_i64() {
                        Some(d) if d > 0 => Some((format!("+{}", size(d as u64)), theme::GREEN)),
                        Some(d) if d < 0 => {
                            Some((format!("−{}", size(d.unsigned_abs())), theme::CORAL))
                        }
                        Some(0) => Some(("±0 B".to_owned(), theme::ACCENT)),
                        _ => Some(("changed".to_owned(), theme::ACCENT)),
                    },
                    _ if row["previous"].is_null() && row["bytes"].is_u64() => {
                        Some(("initial".to_owned(), TEAL))
                    }
                    _ => None,
                };

                let response = egui::Frame::new()
                    .fill(highlight)
                    .stroke(Stroke::new(if selected { 1.1_f32 } else { 0.85_f32 }, border))
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 8,
                        bottom: 10,
                    })
                    .corner_radius(6)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0_f32;

                        // Row 1: Revision title + crisp status & delta pills
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                            ui.label(
                                design::semibold(
                                    format!("Revision {}", revision(reference)),
                                    13.5_f32,
                                )
                                .color(text_ink),
                            );
                            if row["current"] == true {
                                status_pill(ui, "Current", theme::GREEN, highlight, dark);
                            }
                            if reference == self.file_history.opened {
                                status_pill(ui, "Opened", TEAL, highlight, dark);
                            }
                            if row["retired"] == true {
                                status_pill(ui, "Retired", p.muted, highlight, dark);
                            }
                            if row["pegboard"].is_object() {
                                status_pill(ui, "Pegboard", TEAL, highlight, dark);
                            }
                            if let Some((delta_lbl, delta_col)) = &delta_pill {
                                status_pill(ui, delta_lbl, *delta_col, highlight, dark);
                            }
                        });

                        // Row 2: Editor with Optical Astrolabe persona_sigil (`[sigil] Mira · Saved`)
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            match row["editor"]["person"].as_str() {
                                Some(who) => {
                                    let is_persona = self.is_persona(who);
                                    if is_persona {
                                        let (sig_rect, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(17.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_rect,
                                            who,
                                            row["editor"]["work"].as_str(),
                                        );
                                    }
                                    let who_col = if is_persona {
                                        p.ink_on(self.color(who), highlight)
                                    } else {
                                        text_ink
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(self.label(who), 12.0_f32)
                                                .color(who_col),
                                        )
                                        .truncate()
                                        .selectable(false)
                                        .sense(egui::Sense::hover()),
                                    );
                                    ui.label(
                                        RichText::new("·")
                                            .size(12.0_f32)
                                            .color(muted_ink),
                                    );
                                    ui.label(
                                        RichText::new(verb(s(row, "tool")))
                                            .size(12.0_f32)
                                            .color(muted_ink),
                                    );
                                }
                                None => {
                                    ui.label(
                                        RichText::new("Editor unverified")
                                            .size(12.0_f32)
                                            .color(muted_ink),
                                    );
                                }
                            }
                        });

                        // Row 3: Timestamp + human-readable file size
                        ui.horizontal(|ui| {
                            let bytes = row["bytes"].as_u64();
                            if let Some(b) = bytes {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(size(b))
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(muted_ink),
                                        )
                                        .on_hover_text(counted(b, "byte", "bytes"));
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                if let Some(stamp) = row["created_utc"].as_str() {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(stamp)
                                                                .monospace()
                                                                .size(10.5_f32)
                                                                .color(muted_ink),
                                                        )
                                                        .truncate()
                                                        .selectable(false)
                                                        .sense(egui::Sense::hover()),
                                                    );
                                                }
                                            },
                                        );
                                    },
                                );
                            } else if let Some(stamp) = row["created_utc"].as_str() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(stamp)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(muted_ink),
                                    )
                                    .truncate()
                                    .selectable(false)
                                    .sense(egui::Sense::hover()),
                                );
                            }
                        });
                    })
                    .response;
                design::specimen_card_chrome(
                    ui.painter(),
                    response.rect,
                    6.0_f32,
                    selected.then_some(p.accent),
                    p,
                    dark,
                );
                if max_bytes > 0 {
                    if let Some(b) = row["bytes"].as_u64() {
                        let frac = (b as f32 / max_bytes as f32).clamp(0.0_f32, 1.0_f32);
                        let inset_x = 10.0_f32;
                        let track_w = (response.rect.width() - inset_x * 2.0_f32).max(0.0_f32);
                        if track_w > 6.0_f32 {
                            let y_bot = response.rect.bottom() - 4.0_f32;
                            let y_top = y_bot - 2.0_f32;
                            let track = egui::Rect::from_min_max(
                                egui::pos2(response.rect.left() + inset_x, y_top),
                                egui::pos2(response.rect.right() - inset_x, y_bot),
                            );
                            ui.painter().rect_filled(
                                track,
                                1.0_f32,
                                p.border.gamma_multiply(0.32_f32),
                            );
                            let fill_w = if b > 0 {
                                (track_w * frac).max(3.0_f32)
                            } else {
                                0.0_f32
                            };
                            if fill_w > 0.0_f32 {
                                let bar_col = if selected {
                                    p.accent
                                } else {
                                    p.ink_on(TEAL, highlight).gamma_multiply(0.75_f32)
                                };
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_max(
                                        track.min,
                                        egui::pos2(track.left() + fill_w, track.bottom()),
                                    ),
                                    1.0_f32,
                                    bar_col,
                                );
                            }
                        }
                    }
                }
                let button = ui
                    .interact(response.rect, ui.id().with("select"), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(reference);
                button.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        selected,
                        format!("Revision {}", revision(reference)),
                    )
                });
                if button.has_focus() || (button.hovered() && !selected) {
                    ui.painter().rect_stroke(
                        response.rect,
                        6.0_f32,
                        Stroke::new(1.0_f32, p.accent),
                        egui::StrokeKind::Inside,
                    );
                }
                if button.clicked() {
                    *action = Some(Action::Select(reference.into()));
                }
            });
        }
    }

    fn revision_detail(
        &mut self,
        ui: &mut Ui,
        row: &Value,
        active_warnings_val: &Value,
        action: &mut Option<Action>,
    ) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let reference = s(row, "reference");
        let path = s(row, "path");
        let media = s(row, "media");
        let probed = probe_path(path, (!media.is_empty()).then_some(media));
        let active_warnings = active_warnings_val
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();

        // Band 1: Identity + pills + verified sha256 + right-aligned Open exact file ↗
        let sha_full = row["sha256"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        ui.horizontal(|ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                link(ui, "Open exact file ↗", Some(reference), action);
                if row["record_verified"] == true
                    && print_preview::is_html(path, media)
                    && ui
                        .add_enabled(
                            row["bytes_verified"] == true,
                            egui::Button::new("Print preview").small(),
                        )
                        .on_disabled_hover_text("The retained contents are unavailable.")
                        .clicked()
                {
                    *action = Some(Action::Print {
                        reference: reference.into(),
                        path: path.into(),
                    });
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        ui.label(
                            design::semibold(
                                format!("Revision {}", revision(reference)),
                                17.5_f32,
                            )
                            .color(p.text),
                        );
                        design::pill_tag(ui, probed.tag, probed.color, true, false);
                        if row["pegboard"].is_object() {
                            status_pill(ui, "Pegboard", TEAL, p.canvas, dark);
                        }
                        if !active_warnings.is_empty() {
                            status_pill(
                                ui,
                                &format!("Warnings ({})", active_warnings.len()),
                                theme::CORAL,
                                p.canvas,
                                dark,
                            );
                        }
                        if row["current"] == true {
                            status_pill(ui, "Current", theme::GREEN, p.canvas, dark);
                        }
                        if reference == self.file_history.opened {
                            status_pill(ui, "Opened", TEAL, p.canvas, dark);
                        }
                        if row["retired"] == true {
                            status_pill(ui, "Retired", p.muted, p.canvas, dark);
                        }
                        if let Some(bytes) = row["bytes"].as_u64() {
                            ui.label(
                                RichText::new(size(bytes))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(counted(bytes, "byte", "bytes"));
                        }
                        if let Some(sha) = sha_full {
                            let short_sha: String = sha.chars().take(8).collect();
                            let sha_btn = egui::Button::new(
                                RichText::new(format!("✓ sha256:{short_sha}…"))
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.ink(theme::GREEN)),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .frame(false);
                            if ui
                                .add(sha_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Verified SHA-256 (click to copy)\n{sha}\nRef: {reference}"
                                ))
                                .clicked()
                            {
                                ui.ctx().copy_text(sha.to_owned());
                            }
                        } else {
                            ui.label(
                                RichText::new("! unverified")
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.ink(p.amber)),
                            );
                        }
                        if !reference.is_empty() {
                            ui.label(
                                RichText::new("·")
                                    .size(11.0_f32)
                                    .color(p.muted_subtle()),
                            );
                            let short_ref = compact_asset_ref(reference);
                            let ref_btn = egui::Button::new(
                                RichText::new(short_ref.into_owned())
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .frame(false);
                            if ui
                                .add(ref_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Exact retained file reference (click to copy)\n{reference}"
                                ))
                                .clicked()
                            {
                                ui.ctx().copy_text(reference.to_owned());
                            }
                        }
                    });
                });
            });
        });
        if let Some(row_path) = row["path"].as_str() {
            if row_path != self.file_history.opened_path {
                ui.add(
                    egui::Label::new(
                        RichText::new(row_path)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            }
        }
        if row["record_verified"] != true {
            ui.label(
                RichText::new("The retained version record could not be verified.")
                    .size(12.0_f32)
                    .color(p.ink(theme::ACCENT)),
            );
        }
        if !active_warnings.is_empty() {
            ui.add_space(5.0_f32);
            let wash = p.wash(theme::CORAL);
            let ink = p.ink_on(theme::CORAL, wash);
            egui::Frame::new()
                .fill(wash)
                .stroke(Stroke::new(1.0_f32, p.border_for(theme::CORAL)))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        design::pill_tag(
                            ui,
                            &format!("Enduring Active Warnings ({})", active_warnings.len()),
                            theme::CORAL,
                            false,
                            true,
                        );
                        ui.label(
                            RichText::new("Persists across all revisions until resolved")
                                .size(11.5_f32)
                                .color(ink),
                        );
                    });
                    for w in active_warnings {
                        let w_ref = s(w, "reference");
                        let w_author = s(w, "author");
                        let w_asset = s(w, "asset");
                        let w_text = s(w, "text");
                        ui.add_space(3.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::semibold(self.label(w_author), 12.0_f32).color(ink),
                            );
                            if !w_asset.is_empty() {
                                ui.label(
                                    RichText::new(format!("on {w_asset}"))
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.muted),
                                );
                            }
                            if !w_ref.is_empty() {
                                link(ui, "Inspect warning ↗", Some(w_ref), action);
                            }
                        });
                        if !w_text.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(w_text)
                                        .size(theme::SMALL_TEXT)
                                        .color(p.text),
                                )
                                .wrap(),
                            );
                        }
                    }
                });
        }
        if let Some(peg) = row["pegboard"].as_object() {
            ui.add_space(5.0_f32);
            let wash = p.wash(TEAL);
            let ink = p.ink_on(TEAL, wash);
            egui::Frame::new()
                .fill(wash)
                .stroke(Stroke::new(0.9_f32, p.border_for(TEAL)))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        design::pill_tag(ui, "Community Pegboard", TEAL, false, true);
                        if let Some(ancestor) = peg
                            .get("adapted_from")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            link(
                                ui,
                                &format!("Adapted from {ancestor}"),
                                Some(ancestor),
                                action,
                            );
                        }
                    });
                    let join_list = |key: &str| -> Option<String> {
                        let vals: Vec<&str> = peg
                            .get(key)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .collect();
                        (!vals.is_empty()).then(|| vals.join(", "))
                    };
                    if let Some(purpose) = peg
                        .get("purpose")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        ui.add_space(2.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Purpose: {purpose}"))
                                    .size(theme::SMALL_TEXT)
                                    .color(ink),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(deps) = join_list("dependencies") {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Dependencies: {deps}"))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(limits) = join_list("failure_limits") {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Failure limits: {limits}"))
                                    .size(11.5_f32)
                                    .color(p.ink(p.amber)),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(tests) = join_list("test_evidence") {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Test evidence: {tests}"))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(cues) = join_list("cues") {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Cues: {cues}"))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                });
        }
        ui.add_space(3.0_f32);

        // Band 2: Author + full-width Activity (truncate, zero char cut) + inline [Decision] [Receipt] [Deliveries (N)]
        let editor = &row["editor"];
        let origin = &row["content_origin"];
        let same_source = editor.is_object() && editor == origin;
        let editor_who = editor["person"].as_str();
        let origin_who = origin["person"].as_str();
        let delivery_count = self
            .stage
            .model
            .deliveries
            .iter()
            .filter(|d| d.artifacts.iter().any(|a| a.reference == reference))
            .count();
        let deliv_open_id = ui.make_persistent_id(("file-history-deliveries-open", reference));
        let mut deliv_open = ui.data_mut(|d| d.get_temp::<bool>(deliv_open_id).unwrap_or(false));

        ui.horizontal(|ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                let deliv_lbl = format!("Deliveries ({delivery_count})");
                if toolbar_chip_btn(ui, &deliv_lbl, deliv_open, p, dark)
                    .on_hover_text("Show deliveries referencing this exact file revision")
                    .clicked()
                {
                    deliv_open = !deliv_open;
                    ui.data_mut(|d| d.insert_temp(deliv_open_id, deliv_open));
                }
                if let Some(exact) = editor["receipt"].as_str() {
                    evidence_link(
                        toolbar_chip_btn(ui, "Receipt", false, p, dark),
                        exact,
                        action,
                    );
                }
                if let Some(exact) = editor["decision"].as_str() {
                    evidence_link(
                        toolbar_chip_btn(ui, "Decision", false, p, dark),
                        exact,
                        action,
                    );
                }

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    if let Some(who) = editor_who {
                        let edit = if same_source && s(editor, "tool") == "asset.save" {
                            "Saved"
                        } else {
                            verb(s(editor, "tool"))
                        };
                        let is_persona = self.is_persona(who);
                        if is_persona {
                            let (sig_rect, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(16.0_f32),
                                egui::Sense::hover(),
                            );
                            self.paint_persona_sigil(ui, sig_rect, who, editor["work"].as_str());
                        }
                        let who_col = if is_persona {
                            p.ink_on(self.color(who), p.canvas)
                        } else {
                            p.text
                        };
                        ui.label(design::semibold(self.label(who), 12.0_f32).color(who_col))
                            .on_hover_text(who);
                        ui.label(RichText::new("·").size(11.5_f32).color(p.muted_subtle()));
                        ui.label(RichText::new(edit).size(11.5_f32).color(p.muted));
                    } else if origin_who.is_none() {
                        ui.label(
                            RichText::new("Editor & origin unverified")
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                    } else {
                        ui.label(
                            RichText::new("Editor unverified")
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                    }
                    if let Some(work) = editor["work"].as_str() {
                        let name = self.work_name(work);
                        ui.label(RichText::new("·").size(11.5_f32).color(p.muted_subtle()));
                        ui.label(RichText::new("Activity").size(11.5_f32).color(p.muted));
                        let link_col = p.ink(p.accent);
                        let work_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&name).size(12.0_f32).color(link_col),
                                )
                                .truncate()
                                .selectable(false)
                                .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("{name}\n{work}"));
                        if work_resp.hovered() {
                            let r = work_resp.rect;
                            ui.painter().line_segment(
                                [
                                    egui::pos2(r.left(), r.bottom() - 1.0_f32),
                                    egui::pos2(r.right(), r.bottom() - 1.0_f32),
                                ],
                                Stroke::new(1.0_f32, link_col),
                            );
                        }
                        if work_resp.clicked() {
                            *action = Some(Action::Open(Target::Activity(work.into())));
                        }
                    }
                });
            });
        });

        if same_source {
            if matches!(s(origin, "tool"), "asset.register" | "asset.import") {
                ui.label(
                    RichText::new("Original content author unrecorded")
                        .size(11.0_f32)
                        .color(p.muted),
                );
            }
        } else if let Some(who) = origin_who {
            let role = match s(origin, "tool") {
                "asset.save" => "Content authored by",
                "asset.register" => "Content registered by",
                "asset.import" => "Content imported by",
                _ => "Content supplied by",
            };
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                if self.is_persona(who) {
                    let (sig_rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(15.0_f32), egui::Sense::hover());
                    self.paint_persona_sigil(ui, sig_rect, who, origin["work"].as_str());
                }
                ui.label(
                    RichText::new(format!("{role} {}", self.label(who)))
                        .size(11.5_f32)
                        .color(p.muted),
                )
                .on_hover_text(who);
                if let Some(source) = origin["reference"].as_str().filter(|r| *r != reference) {
                    link(
                        ui,
                        &format!("Source rev {}", revision(source)),
                        Some(source),
                        action,
                    );
                }
            });
            if origin["decision"] != editor["decision"] || origin["receipt"] != editor["receipt"] {
                self.file_evidence(ui, origin, "Content", action);
            }
        } else if editor_who.is_some() {
            ui.label(
                RichText::new("Content origin unverified")
                    .size(11.0_f32)
                    .color(p.muted),
            );
        }

        let capture = &origin["command_capture"];
        if let Some(capture_path) = capture["path"].as_str() {
            egui::CollapsingHeader::new("Matching command capture")
                .id_salt(("file-capture", reference))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(capture_path).wrap().selectable(true));
                    ui.small(if capture["seen_in"] == origin["decision"] {
                        "The registering decision received this command’s file index."
                    } else {
                        "The preceding decision received this file index. The registration used the retained bytes."
                    });
                    ui.weak("A capture is not proof that the program created the file or that the persona read its contents.");
                    ui.horizontal_wrapped(|ui| {
                        link(
                            ui,
                            "Command receipt",
                            capture["command_receipt"].as_str(),
                            action,
                        );
                        link(
                            ui,
                            "Receiving decision",
                            capture["seen_in"].as_str(),
                            action,
                        );
                    });
                });
        }
        if deliv_open {
            ui.add_space(3.0_f32);
            self.file_deliveries(ui, reference, action);
        }

        ui.add_space(4.0_f32);
        design::divider_h(ui);
        ui.add_space(4.0_f32);

        // Band 3: [Changes | Inline preview] + inline comparison summary (no redundant summary box)
        let previous = row["previous"].as_str();
        let changes_tab_label = if previous.is_some() {
            "Changes"
        } else {
            "Summary"
        };
        let active_comparison: Option<Arc<compare::Comparison>> = previous.and_then(|prev_ref| {
            if self.file_history.comparison.matches(prev_ref, reference) {
                self.file_history
                    .comparison
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .cloned()
            } else {
                None
            }
        });
        let changed_meta = if previous.is_some() {
            fields(row)
        } else {
            Vec::new()
        };
        let mut tab_changed = false;
        let row3_w = ui.available_width().max(1.0_f32);
        let row3_inline = row3_w >= 460.0_f32;
        ui.allocate_ui_with_layout(
            egui::vec2(row3_w, DIFF_TOOLBAR_ROW_H),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_height(DIFF_TOOLBAR_ROW_H);
                ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 0.0_f32);
                ui.spacing_mut().interact_size.y = DIFF_TOOLBAR_H;
                tab_changed = toolbar_segmented_pair(
                    ui,
                    ("file-history-detail-tab", reference),
                    &mut self.file_history.detail_tab,
                    (DetailTab::Changes, changes_tab_label),
                    (DetailTab::Preview, "Inline preview"),
                    p,
                    dark,
                );
                if row3_inline
                    && self.file_history.detail_tab == DetailTab::Changes
                    && previous.is_some()
                {
                    paint_row3_summary_and_meta(
                        ui,
                        active_comparison.as_deref(),
                        &changed_meta,
                        p,
                        action,
                    );
                }
            },
        );
        if !row3_inline
            && self.file_history.detail_tab == DetailTab::Changes
            && previous.is_some()
            && (active_comparison.is_some() || !changed_meta.is_empty())
        {
            ui.add_space(3.0_f32);
            ui.allocate_ui_with_layout(
                egui::vec2(row3_w, 22.0_f32),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_height(22.0_f32);
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 0.0_f32);
                    paint_row3_summary_and_meta(
                        ui,
                        active_comparison.as_deref(),
                        &changed_meta,
                        p,
                        action,
                    );
                },
            );
        }
        if tab_changed {
            self.file_history.tab_user_chosen = true;
            if self.file_history.detail_tab == DetailTab::Preview {
                self.file_history.sync_inline_preview(ui.ctx(), &self.root);
            }
        }
        ui.add_space(5.0_f32);

        let self_scrolling_diff = self.file_history.comparison.result.as_ref().is_some_and(|r| {
            matches!(r, Ok(c) if matches!(c.content, compare::Content::Lines { .. }))
        });
        match self.file_history.detail_tab {
            DetailTab::Changes if self_scrolling_diff => {
                self.revision_changes_section(ui, row, reference, previous, action);
            }
            DetailTab::Changes => {
                egui::ScrollArea::vertical()
                    .id_salt(("file-history-changes-scroll", reference))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.revision_changes_section(ui, row, reference, previous, action);
                    });
            }
            DetailTab::Preview => {
                self.revision_preview_section(ui, reference, previous, action);
            }
        }
    }

    fn revision_changes_section(
        &mut self,
        ui: &mut Ui,
        row: &Value,
        reference: &str,
        previous: Option<&str>,
        action: &mut Option<Action>,
    ) {
        let p = theme::palette(ui);
        if let Some(previous) = previous {
            let pair_matches = self.file_history.comparison.matches(previous, reference);
            let comp_result = self.file_history.comparison.result.clone();
            if !pair_matches || comp_result.is_none() {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Reading both revisions…",
                    "Comparing exact retained bytes and computing line alignment.",
                    |_| {},
                );
            } else if let Some(result) = comp_result {
                match result {
                    Ok(comparison) => {
                        if let compare::Content::KicadDiff { text_diff, .. } = &comparison.content {
                            if let Some(compare::Content::Lines { rows, .. }) =
                                (**text_diff).as_ref()
                            {
                                let key_matches =
                                    self.file_history.diff_view.as_ref().is_some_and(|(a, b, _)| {
                                        *a == comparison.before.reference
                                            && *b == comparison.after.reference
                                    });
                                if !key_matches {
                                    let diff = DiffView::from_aligned_lines(
                                        comparison.after.path.clone(),
                                        rows.iter().map(|l| (l.old, l.new, l.text.clone(), l.gap)),
                                    )
                                    .with_toolbar(false)
                                    .with_single_file_header(false)
                                    // Content::Lines compares complete files within INLINE_BYTES
                                    // (1 MiB), never a 16 MiB byte-prefix truncated diff.
                                    .with_truncated(false)
                                    .with_id_salt(format!(
                                        "file-history-diff-{}-{}",
                                        comparison.before.reference, comparison.after.reference
                                    ));
                                    self.file_history.diff_view = Some((
                                        comparison.before.reference.clone(),
                                        comparison.after.reference.clone(),
                                        DiffPanelState::new(diff),
                                    ));
                                }
                            }
                        }
                        let allow_shortcuts = self.file_history_allows_shortcuts(ui.ctx());
                        let diff_view = self
                            .file_history
                            .diff_view
                            .as_mut()
                            .filter(|(a, b, _)| {
                                *a == comparison.before.reference
                                    && *b == comparison.after.reference
                            })
                            .map(|(_, _, state)| state);
                        show_comparison(ui, &comparison, diff_view, allow_shortcuts, action);
                    }
                    Err(reason) => {
                        design::state_card(
                            ui,
                            design::StateKind::Error,
                            "Comparison unavailable",
                            &reason,
                            |ui| {
                                if ui
                                    .small_button("Retry comparison")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    *action = Some(Action::RetryComparison);
                                }
                                link(ui, "Open previous file", Some(previous), action);
                                link(ui, "Open selected file", Some(reference), action);
                            },
                        );
                    }
                }
            }
        } else if row["changes"]["content"] == "created" {
            let detail = row["bytes"]
                .as_u64()
                .map(|b| format!("{} ({})", size(b), counted(b, "byte", "bytes")))
                .unwrap_or_else(|| "Initial retained revision.".to_owned());
            design::state_card(
                ui,
                design::StateKind::Empty,
                "First retained revision",
                &detail,
                |ui| {
                    if theme::tinted_btn(
                        ui,
                        &format!("Preview revision {}", revision(reference)),
                        TEAL,
                    )
                    .clicked()
                    {
                        *action = Some(Action::Preview(PreviewSide::Selected));
                    }
                },
            );
        } else {
            ui.label(
                RichText::new("No verified adjacent revision is available for comparison.")
                    .size(12.5_f32)
                    .color(p.muted),
            );
        }
    }

    fn revision_preview_section(
        &mut self,
        ui: &mut Ui,
        reference: &str,
        previous: Option<&str>,
        action: &mut Option<Action>,
    ) {
        if let Some(prev) = previous {
            let sel_label = format!("Revision {} (selected)", revision(reference));
            let prev_label = format!("Revision {} (previous)", revision(prev));
            let changed = design::segmented_tabs(
                ui,
                ("file-history-preview-side", reference),
                &mut self.file_history.preview_side,
                &[
                    (PreviewSide::Selected, sel_label.as_str(), None),
                    (PreviewSide::Previous, prev_label.as_str(), None),
                ],
                None,
            );
            if changed {
                self.file_history.sync_inline_preview(ui.ctx(), &self.root);
            }
            ui.add_space(6.0_f32);
        }

        let target_ref = match (self.file_history.preview_side, previous) {
            (PreviewSide::Previous, Some(prev)) => prev,
            _ => reference,
        };
        let loading = self.file_history.preview.pending.is_some()
            || self.file_history.preview.target_ref != target_ref;
        if loading {
            design::state_card(
                ui,
                design::StateKind::Loading,
                &format!("Loading revision {}…", revision(target_ref)),
                "Probing format and preparing rendered preview.",
                |_| {},
            );
            return;
        }
        if let Some(reason) = self.file_history.preview.error.clone() {
            design::state_card(
                ui,
                design::StateKind::Error,
                "Inline preview unavailable",
                &reason,
                |ui| {
                    if ui
                        .small_button("Retry preview")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        *action = Some(Action::RetryPreview);
                    }
                    link(ui, "Open in full viewer", Some(target_ref), action);
                },
            );
            return;
        }

        let preview_h = ui.available_height().max(240.0_f32);
        let avail_w = ui.available_width().max(200.0_f32);
        let shell_actions = ui
            .allocate_ui_with_layout(
                egui::vec2(avail_w, preview_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_size(egui::vec2(avail_w, preview_h));
                    ui.set_max_height(preview_h);
                    self.file_history.preview_shell.ui(ui)
                },
            )
            .inner;
        if self.file_history_allows_shortcuts(ui.ctx())
            && !self.file_history.preview_shell.find_open
            && self
                .file_history
                .preview_shell
                .outcome
                .as_ref()
                .is_some_and(|o| o.view.capabilities().searchable)
            && ui
                .ctx()
                .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            self.file_history.preview_shell.open_find();
            ui.ctx().request_repaint();
        }
        let mut switch_renderer: Option<String> = None;
        for act in shell_actions {
            match act {
                ShellAction::CopyText(text) => {
                    ui.ctx().copy_text(text);
                }
                ShellAction::SwitchRenderer(id) => {
                    switch_renderer = Some(id);
                }
                _ => {}
            }
        }
        if let Some(renderer_id) = switch_renderer {
            self.file_history
                .switch_inline_preview_renderer(ui.ctx(), &self.root, renderer_id);
        }
    }

    fn file_history_allows_shortcuts(&self, ctx: &egui::Context) -> bool {
        let operator_desk_open = ctx.memory(|m| {
            let desk_layer =
                egui::LayerId::new(egui::Order::Foreground, egui::Id::new("operator-desk"));
            m.areas().visible_layer_ids().contains(&desk_layer)
        });
        !egui::Popup::is_any_open(ctx)
            && !self.workspace_find.open
            && !self.stage.palette.open
            && self.dialog.is_none()
            && !self.command_bench.open
            && self.print_preview.is_none()
            && self.export_dialog.is_none()
            && self.intake.is_none()
            && self.finding_notice.is_none()
            && self.role_receipts.is_none()
            && self.rejection.is_none()
            && !self.requested_activities.is_open()
            && !operator_desk_open
            && ctx.memory(|m| m.top_modal_layer().is_none())
    }

    fn file_evidence(&self, ui: &mut Ui, source: &Value, label: &str, action: &mut Option<Action>) {
        if !source.is_object() {
            return;
        }
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0_f32;
            if let Some(work) = source["work"].as_str() {
                let name = self.work_name(work);
                ui.label(RichText::new("Activity").size(11.5_f32).color(p.muted));
                let link_col = p.ink(p.accent);
                let resp = ui
                    .add(
                        egui::Label::new(RichText::new(&name).size(11.5_f32).color(link_col))
                            .truncate()
                            .selectable(false)
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("{name}\n{work}"));
                if resp.clicked() {
                    *action = Some(Action::Open(Target::Activity(work.into())));
                }
            }
            for (field, name) in [("decision", "decision"), ("receipt", "receipt")] {
                if let Some(exact) = source[field].as_str() {
                    evidence_link(
                        toolbar_chip_btn(ui, &format!("{label} {name}"), false, p, dark),
                        exact,
                        action,
                    );
                }
            }
        });
    }
}

const DIFF_TOOLBAR_ROW_H: f32 = 28.0_f32;
const DIFF_TOOLBAR_H: f32 = 26.0_f32;

fn toolbar_chip_btn(
    ui: &mut Ui,
    label: &str,
    active: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let fill = if active {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        p.field
    };
    let stroke = if active {
        p.border
            .lerp_to_gamma(p.accent, if dark { 0.45_f32 } else { 0.35_f32 })
    } else {
        p.border
    };
    let ink = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.muted
    };
    ui.add(
        egui::Button::new(if active {
            design::semibold(label, 11.0_f32).color(ink)
        } else {
            design::medium(label, 11.0_f32).color(ink)
        })
        .fill(fill)
        .stroke(Stroke::new(0.85_f32, stroke))
        .corner_radius(5.0_f32)
        .min_size(egui::vec2(0.0_f32, 22.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn toolbar_stat_pill(ui: &mut Ui, text: &str, tint: Color32, p: theme::Palette, dark: bool) {
    let bg = p
        .panel
        .lerp_to_gamma(tint, if dark { 0.20_f32 } else { 0.14_f32 });
    let border = if dark {
        p.border.lerp_to_gamma(tint, 0.42_f32)
    } else {
        p.border_for(tint)
    };
    let ink = p.ink_on(tint, bg);
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::monospace(11.5_f32), ink);
    let w = (galley.size().x + 16.0_f32).max(32.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, DIFF_TOOLBAR_H), egui::Sense::hover());
    ui.painter().rect(
        rect,
        5.0_f32,
        bg,
        Stroke::new(0.85_f32, border),
        egui::StrokeKind::Inside,
    );
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    ui.painter().galley(pos, galley, ink);
}

fn toolbar_segmented_pair<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    value: &mut T,
    first: (T, &str),
    second: (T, &str),
    p: theme::Palette,
    dark: bool,
) -> bool {
    let mut changed = false;
    let items = [first, second];
    let font_active = FontId::new(11.5_f32, theme::font_semibold());
    let font_idle = FontId::new(11.5_f32, theme::font_medium());
    let mut seg_widths = [0.0_f32; 2];
    for (i, (val, label)) in items.iter().enumerate() {
        let font = if *val == *value {
            font_active.clone()
        } else {
            font_idle.clone()
        };
        let g = ui
            .painter()
            .layout_no_wrap((*label).to_owned(), font, p.text);
        seg_widths[i] = (g.size().x + 20.0_f32).max(52.0_f32);
    }
    let pad = 2.0_f32;
    let total_w = seg_widths[0] + seg_widths[1] + pad * 2.0_f32;
    let (outer_rect, _) =
        ui.allocate_exact_size(egui::vec2(total_w, DIFF_TOOLBAR_H), egui::Sense::hover());
    ui.painter().rect(
        outer_rect,
        5.0_f32,
        p.field,
        Stroke::new(0.85_f32, p.border),
        egui::StrokeKind::Inside,
    );
    let mut x = outer_rect.left() + pad;
    let base_id = ui.make_persistent_id(id);
    for (i, (val, label)) in items.iter().enumerate() {
        let w = seg_widths[i];
        let seg_rect = egui::Rect::from_min_size(
            egui::pos2(x, outer_rect.top() + pad),
            egui::vec2(w, (DIFF_TOOLBAR_H - pad * 2.0_f32).max(16.0_f32)),
        );
        x += w;
        let active = *val == *value;
        let resp = ui
            .interact(seg_rect, base_id.with(i), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if active {
            let fill = p
                .panel
                .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 });
            let stroke = p
                .border
                .lerp_to_gamma(p.accent, if dark { 0.45_f32 } else { 0.35_f32 });
            ui.painter().rect(
                seg_rect,
                3.5_f32,
                fill,
                Stroke::new(0.75_f32, stroke),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(seg_rect, 3.5_f32, p.panel.gamma_multiply(0.55_f32));
        }
        let ink = if active {
            p.ink_on(p.accent, p.panel)
        } else if resp.hovered() {
            p.text
        } else {
            p.muted
        };
        let galley = ui.painter().layout_no_wrap(
            (*label).to_owned(),
            if active {
                font_active.clone()
            } else {
                font_idle.clone()
            },
            ink,
        );
        let pos = egui::pos2(
            seg_rect.center().x - galley.size().x * 0.5_f32,
            seg_rect.center().y - galley.size().y * 0.5_f32,
        );
        ui.painter().galley(pos, galley, ink);
        if resp.clicked() && !active {
            *value = *val;
            changed = true;
        }
    }
    changed
}

fn toolbar_action_btn(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    tint_override: Option<Color32>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let fill = if selected {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        p.field
    };
    let stroke = if selected {
        p.border
            .lerp_to_gamma(p.accent, if dark { 0.48_f32 } else { 0.36_f32 })
    } else {
        p.border
    };
    let ink = tint_override.unwrap_or_else(|| {
        if selected {
            p.ink_on(p.accent, fill)
        } else {
            p.text
        }
    });
    let font = if selected || tint_override.is_some() {
        FontId::new(11.5_f32, theme::font_semibold())
    } else {
        FontId::new(11.5_f32, theme::font_medium())
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
    let w = (galley.size().x + 20.0_f32).max(40.0_f32);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, DIFF_TOOLBAR_H), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let eff_fill = if resp.hovered() && !selected {
        p.panel
    } else {
        fill
    };
    let eff_stroke = if resp.hovered() {
        p.border_for(p.accent)
    } else {
        stroke
    };
    ui.painter().rect(
        rect,
        5.0_f32,
        eff_fill,
        Stroke::new(0.85_f32, eff_stroke),
        egui::StrokeKind::Inside,
    );
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    ui.painter().galley(pos, galley, ink);
    resp
}

fn toolbar_icon_btn(ui: &mut Ui, glyph: &str, p: theme::Palette) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(DIFF_TOOLBAR_H, DIFF_TOOLBAR_H), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    ui.painter().rect(
        rect,
        5.0_f32,
        if resp.hovered() { p.panel } else { p.field },
        Stroke::new(
            0.85_f32,
            if resp.hovered() {
                p.border_for(p.accent)
            } else {
                p.border
            },
        ),
        egui::StrokeKind::Inside,
    );
    let ink = if resp.hovered() { p.text } else { p.muted };
    let galley = ui.painter().layout_no_wrap(
        glyph.to_owned(),
        FontId::new(10.5_f32, theme::font_medium()),
        ink,
    );
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    ui.painter().galley(pos, galley, ink);
    resp
}

fn paint_row3_summary_and_meta(
    ui: &mut Ui,
    comparison: Option<&compare::Comparison>,
    changed_meta: &[String],
    p: theme::Palette,
    action: &mut Option<Action>,
) {
    if let Some(comp) = comparison {
        paint_inline_comparison_summary(ui, comp, p, action);
    }
    if !changed_meta.is_empty() {
        let prev_spacing = ui.spacing().item_spacing.x;
        let meta_text = format!("Meta: {}", changed_meta.join(", "));
        if comparison.is_some() {
            ui.add_space(2.0_f32);
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            ui.label(RichText::new("·").size(11.0_f32).color(p.muted_subtle()));
        }
        ui.add(
            egui::Label::new(RichText::new(&meta_text).size(11.0_f32).color(p.muted))
                .truncate()
                .selectable(false),
        )
        .on_hover_text(meta_text);
        ui.spacing_mut().item_spacing.x = prev_spacing;
    }
}

fn paint_inline_comparison_summary(
    ui: &mut Ui,
    comparison: &compare::Comparison,
    p: theme::Palette,
    action: &mut Option<Action>,
) {
    let previous = &comparison.before;
    let current = &comparison.after;
    let prev_probed = probe_path(&previous.path, None);
    let curr_probed = probe_path(&current.path, None);
    let delta = i128::from(current.bytes) - i128::from(previous.bytes);
    let (delta_str, delta_col) = if delta > 0 {
        (format!("+{}", size(delta as u64)), p.ink(theme::GREEN))
    } else if delta < 0 {
        (
            format!("−{}", size(delta.unsigned_abs() as u64)),
            p.ink(theme::CORAL),
        )
    } else {
        ("±0 B".to_owned(), p.muted)
    };
    let prev_spacing = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = 4.0_f32;
    if prev_probed.tag != curr_probed.tag {
        design::pill_tag(ui, prev_probed.tag, prev_probed.color, true, false);
        ui.label(RichText::new("→").size(11.0_f32).color(p.muted));
        design::pill_tag(ui, curr_probed.tag, curr_probed.color, true, false);
    }
    evidence_link(
        ui.link(RichText::new(format!("Rev {}", revision(&previous.reference))).size(12.0_f32)),
        &previous.reference,
        action,
    );
    ui.label(
        RichText::new(format!("({})", size(previous.bytes)))
            .monospace()
            .size(11.0_f32)
            .color(p.muted),
    )
    .on_hover_text(counted(previous.bytes, "byte", "bytes"));
    ui.label(RichText::new("→").size(11.5_f32).color(p.muted));
    evidence_link(
        ui.link(RichText::new(format!("Rev {}", revision(&current.reference))).size(12.0_f32)),
        &current.reference,
        action,
    );
    ui.label(
        RichText::new(format!("({},", size(current.bytes)))
            .monospace()
            .size(11.0_f32)
            .color(p.muted),
    )
    .on_hover_text(counted(current.bytes, "byte", "bytes"));
    ui.label(
        RichText::new(format!("{delta_str})"))
            .monospace()
            .size(11.0_f32)
            .color(delta_col),
    );
    if previous.format != current.format {
        ui.label(
            RichText::new(format!("· {} → {}", previous.format, current.format))
                .size(11.0_f32)
                .color(p.muted),
        );
    }
    ui.spacing_mut().item_spacing.x = prev_spacing;
}

fn paint_diff_bottom_fade(ui: &Ui, vp: egui::Rect, bg: Color32) {
    if !vp.is_finite() || !vp.is_positive() || vp.height() < 28.0_f32 || vp.width() <= 24.0_f32 {
        return;
    }
    let fade_h = 24.0_f32.min(vp.height() * 0.25_f32);
    if !fade_h.is_finite() || fade_h <= 1.0_f32 {
        return;
    }
    let fade_rect = egui::Rect::from_min_max(
        egui::pos2(vp.left() + 2.0_f32, vp.bottom() - fade_h),
        egui::pos2(vp.right() - 2.0_f32, vp.bottom()),
    );
    if !fade_rect.is_finite() || !fade_rect.is_positive() {
        return;
    }
    let clip = ui.clip_rect().intersect(vp);
    if !clip.is_finite() || !clip.is_positive() {
        return;
    }
    let stops: [(f32, u8); 5] = [
        (0.0_f32, 0),
        (0.42_f32, 76),
        (0.72_f32, 198),
        (0.84_f32, 255),
        (1.0_f32, 255),
    ];
    let mut mesh = egui::Mesh::default();
    for (t, alpha) in stops {
        let y = egui::lerp(fade_rect.top()..=fade_rect.bottom(), t);
        let c = Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), alpha);
        mesh.colored_vertex(egui::pos2(fade_rect.left(), y), c);
        mesh.colored_vertex(egui::pos2(fade_rect.right(), y), c);
    }
    for i in 0..4u32 {
        let base = i * 2;
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base + 1, base + 3, base + 2);
    }
    ui.painter()
        .with_clip_rect(clip)
        .add(egui::Shape::mesh(mesh));
}

fn fields(row: &Value) -> Vec<String> {
    row["changes"]["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| {
            !matches!(
                *k,
                "blob"
                    | "previous_revision"
                    | "last_content_author"
                    | "content_authority"
                    | "origin_decision"
                    | "origin_operation"
                    | "organized_in_work"
                    | "organized_by"
                    | "owner"
            )
        })
        .map(|k| k.replace('_', " "))
        .collect()
}

fn build_unified_patch(before_path: &str, after_path: &str, rows: &[compare::Line]) -> String {
    use std::fmt::Write as _;
    let mut out = format!("--- a/{before_path}\n+++ b/{after_path}\n");
    let mut hunk: Vec<&compare::Line> = Vec::new();
    let flush = |out: &mut String, hunk: &mut Vec<&compare::Line>| {
        if hunk.is_empty() {
            return;
        }
        let old_start = hunk.iter().find_map(|l| l.old).unwrap_or(0);
        let new_start = hunk.iter().find_map(|l| l.new).unwrap_or(0);
        let old_count = hunk.iter().filter(|l| l.old.is_some()).count();
        let new_count = hunk.iter().filter(|l| l.new.is_some()).count();
        let _ = writeln!(out, "@@ -{old_start},{old_count} +{new_start},{new_count} @@");
        for l in hunk.drain(..) {
            let prefix = match (l.old, l.new) {
                (None, Some(_)) => '+',
                (Some(_), None) => '-',
                _ => ' ',
            };
            out.push(prefix);
            out.push_str(&l.text);
            out.push('\n');
        }
    };
    for line in rows {
        if line.gap && !hunk.is_empty() {
            flush(&mut out, &mut hunk);
        }
        hunk.push(line);
    }
    flush(&mut out, &mut hunk);
    out
}

fn show_comparison(
    ui: &mut Ui,
    comparison: &compare::Comparison,
    diff_view: Option<&mut DiffPanelState>,
    allow_shortcuts: bool,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    let previous = &comparison.before;
    let current = &comparison.after;

    if previous.path != current.path {
        ui.label(
            RichText::new(format!("Path: {} → {}", previous.path, current.path))
                .monospace()
                .size(11.0_f32)
                .color(p.muted),
        );
        ui.add_space(4.0_f32);
    }

    show_comparison_content(
        ui,
        previous,
        current,
        &comparison.content,
        diff_view,
        allow_shortcuts,
        action,
    );
}

fn show_comparison_content(
    ui: &mut Ui,
    previous: &compare::File,
    current: &compare::File,
    content: &compare::Content,
    mut diff_view: Option<&mut DiffPanelState>,
    allow_shortcuts: bool,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);

    match content {
        compare::Content::Identical => {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "File bytes are identical",
                "Only metadata or path organization changed between these revisions.",
                |_| {},
            );
        }
        compare::Content::Summary(reason) => {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "Inline line diff unavailable",
                reason,
                |ui| {
                    if theme::tinted_btn(
                        ui,
                        &format!("Preview revision {}", revision(&current.reference)),
                        TEAL,
                    )
                    .clicked()
                    {
                        *action = Some(Action::Preview(PreviewSide::Selected));
                    }
                    if ui
                        .button(format!("Preview revision {}", revision(&previous.reference)))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        *action = Some(Action::Preview(PreviewSide::Previous));
                    }
                },
            );
        }
        compare::Content::Region {
            before,
            after,
            before_count,
            after_count,
        } => {
            ui.label(
                RichText::new(
                    "The differing region is too large to align inline. These excerpts start after the common prefix.",
                )
                .size(12.5_f32)
                .color(p.muted),
            );
            ui.add_space(4.0_f32);
            let max_line = before
                .iter()
                .chain(after.iter())
                .flat_map(|l| [l.old, l.new])
                .flatten()
                .max()
                .unwrap_or(1);
            let num_width = max_line.to_string().len().max(2);
            for (file, lines, n, is_after) in [
                (previous, before, before_count, false),
                (current, after, after_count, true),
            ] {
                ui.label(
                    RichText::new(format!(
                        "Revision {} · first {} of {} lines in the region",
                        revision(&file.reference),
                        lines.len(),
                        n
                    ))
                    .monospace()
                    .size(11.5_f32)
                    .color(p.muted),
                );
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(0.85_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(0, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                        for line in lines {
                            region_source_line(ui, line, num_width, is_after);
                        }
                    });
                ui.add_space(6.0_f32);
            }
        }
        compare::Content::Lines {
            rows,
            added,
            removed,
            shortened,
        } => {
            let dark = ui.visuals().dark_mode;
            let row4_w = ui.available_width().max(1.0_f32);
            let has_query = diff_view
                .as_deref()
                .is_some_and(|panel| !panel.query.is_empty());
            let single_row = row4_w >= if has_query { 680.0_f32 } else { 580.0_f32 };
            let render_left_controls = |ui: &mut Ui, panel: Option<&mut DiffPanelState>| {
                toolbar_stat_pill(
                    ui,
                    &format!("+{}", number(*added as u64)),
                    theme::GREEN,
                    p,
                    dark,
                );
                toolbar_stat_pill(
                    ui,
                    &format!("−{}", number(*removed as u64)),
                    theme::CORAL,
                    p,
                    dark,
                );
                if let Some(panel) = panel {
                    let mut compact = panel.view.is_compact();
                    if toolbar_segmented_pair(
                        ui,
                        (
                            "file-history-diff-density",
                            &previous.reference,
                            &current.reference,
                        ),
                        &mut compact,
                        (false, "Full"),
                        (true, "Compact"),
                        p,
                        dark,
                    ) {
                        panel.view.set_compact(compact);
                    }
                    let split_on = panel.view.is_split();
                    if toolbar_action_btn(ui, "Split", split_on, None, p, dark)
                        .on_hover_text(
                            "Toggle side-by-side split view (combines with Full or Compact)",
                        )
                        .clicked()
                    {
                        panel.view.set_split(!split_on);
                    }
                    let wrap_on = panel.view.wrap();
                    if toolbar_action_btn(ui, "Wrap", wrap_on, None, p, dark)
                        .on_hover_text("Toggle soft line wrapping")
                        .clicked()
                    {
                        panel.view.toggle_wrap();
                    }
                }
            };
            let render_right_controls = |ui: &mut Ui, panel: Option<&mut DiffPanelState>| {
                if let Some(panel) = panel {
                    let find_id = ui.make_persistent_id((
                        "file-history-diff-find",
                        &previous.reference,
                        &current.reference,
                    ));
                    if allow_shortcuts
                        && ui
                            .ctx()
                            .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
                    {
                        ui.memory_mut(|m| m.request_focus(find_id));
                    }
                    let find_resp = ui.add(
                        egui::TextEdit::singleline(&mut panel.query)
                            .id(find_id)
                            .hint_text("Find in diff…")
                            .font(FontId::proportional(11.5_f32))
                            .margin(egui::Margin::symmetric(8, 4))
                            .vertical_align(egui::Align::Center)
                            .min_size(egui::vec2(132.0_f32, DIFF_TOOLBAR_H))
                            .desired_width(132.0_f32),
                    );
                    if allow_shortcuts
                        && (find_resp.lost_focus()
                            || (!panel.query.is_empty()
                                && (find_resp.has_focus()
                                    || !ui.ctx().wants_keyboard_input())))
                        && ui
                            .ctx()
                            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                    {
                        if !panel.query.is_empty() {
                            panel.query.clear();
                            panel.view.set_query(String::new());
                        }
                        ui.ctx().request_repaint();
                    }
                    if find_resp.changed() {
                        panel.view.set_query(panel.query.clone());
                    }
                    if find_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if ui.input(|i| i.modifiers.shift) {
                            panel.view.prev_match();
                        } else {
                            panel.view.next_match();
                        }
                        find_resp.request_focus();
                    }
                    if !panel.query.is_empty() {
                        if toolbar_icon_btn(ui, "▲", p)
                            .on_hover_text("Previous match (Shift+Enter)")
                            .clicked()
                        {
                            panel.view.prev_match();
                        }
                        if toolbar_icon_btn(ui, "▼", p)
                            .on_hover_text("Next match (Enter)")
                            .clicked()
                        {
                            panel.view.next_match();
                        }
                        if toolbar_icon_btn(ui, "×", p)
                            .on_hover_text("Clear search")
                            .clicked()
                        {
                            panel.query.clear();
                            panel.view.set_query(String::new());
                        }
                    }
                    let now = ui.input(|i| i.time);
                    let copied = now < panel.copied_until;
                    if copied {
                        ui.ctx().request_repaint_after(Duration::from_millis(250));
                    }
                    let copy_lbl = if copied { "✓ Copied" } else { "Copy patch" };
                    let copy_tint = copied.then(|| p.ink(theme::GREEN));
                    if toolbar_action_btn(ui, copy_lbl, copied, copy_tint, p, dark)
                        .on_hover_text("Copy complete unified diff patch")
                        .clicked()
                    {
                        let patch = build_unified_patch(&previous.path, &current.path, rows);
                        ui.ctx().copy_text(patch);
                        panel.copied_until = now + 1.5_f64;
                        ui.ctx().request_repaint();
                    }
                }
            };
            if single_row {
                ui.allocate_ui_with_layout(
                    egui::vec2(row4_w, DIFF_TOOLBAR_ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_height(DIFF_TOOLBAR_ROW_H);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 0.0_f32);
                        ui.spacing_mut().interact_size.y = DIFF_TOOLBAR_H;
                        render_left_controls(ui, diff_view.as_deref_mut());
                        render_right_controls(ui, diff_view.as_deref_mut());
                    },
                );
            } else {
                ui.allocate_ui_with_layout(
                    egui::vec2(row4_w, DIFF_TOOLBAR_ROW_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_height(DIFF_TOOLBAR_ROW_H);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 0.0_f32);
                        ui.spacing_mut().interact_size.y = DIFF_TOOLBAR_H;
                        render_left_controls(ui, diff_view.as_deref_mut());
                    },
                );
                if diff_view.is_some() {
                    ui.add_space(4.0_f32);
                    ui.allocate_ui_with_layout(
                        egui::vec2(row4_w, DIFF_TOOLBAR_ROW_H),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_height(DIFF_TOOLBAR_ROW_H);
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 0.0_f32);
                            ui.spacing_mut().interact_size.y = DIFF_TOOLBAR_H;
                            render_right_controls(ui, diff_view.as_deref_mut());
                        },
                    );
                }
            }
            ui.add_space(5.0_f32);
            if *shortened {
                ui.label(
                    RichText::new(
                        "Long lines are shortened here. Switch to Inline preview or open either revision to inspect complete lines.",
                    )
                    .size(11.5_f32)
                    .color(p.muted),
                );
                ui.add_space(4.0_f32);
            }
            if let Some(panel) = diff_view {
                let diff_h = ui.available_height().max(220.0_f32);
                let avail_w = ui.available_width().max(200.0_f32);
                let diff_resp = ui.allocate_ui_with_layout(
                    egui::vec2(avail_w, diff_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.visuals_mut().clip_rect_margin = 0.0_f32;
                        ui.set_min_size(egui::vec2(avail_w, diff_h));
                        ui.set_max_height(diff_h);
                        panel.view.ui(ui);
                    },
                );
                let vp = diff_resp.response.rect.shrink(2.0_f32);
                let row_h = (ui
                    .text_style_height(&egui::TextStyle::Monospace)
                    .max(17.0_f32)
                    + 4.0_f32)
                    .round();
                let hunk_headers = 1usize.saturating_add(rows.iter().filter(|l| l.gap).count());
                let est_rows = if panel.view.is_split() {
                    rows.len().div_ceil(2).saturating_add(hunk_headers)
                } else {
                    rows.len().saturating_add(hunk_headers)
                };
                if (est_rows as f32) * row_h > vp.height() + 2.0_f32 {
                    paint_diff_bottom_fade(ui, vp, p.canvas);
                }
            }
        }
        compare::Content::ImageDiff {
            before_bytes,
            after_bytes,
            is_svg,
        } => {
            show_image_diff_comparison(
                ui,
                previous,
                current,
                before_bytes.as_ref(),
                after_bytes,
                *is_svg,
                action,
            );
        }
        compare::Content::KicadDiff { diff, text_diff } => {
            let lru_id = kicad_ui_state_lru_id();
            let mut kicad_ui_state = ui
                .data_mut(|d| {
                    d.get_temp_mut_or_default::<PairStateLru<KicadComparisonUiState>>(lru_id)
                        .get(&previous.reference, &current.reference)
                })
                .unwrap_or_default();
            let has_line_diff = text_diff.is_some();
            if !has_line_diff {
                kicad_ui_state.show_kicad_line_diff = false;
            }

            let chips = diff.summary_chips();
            let summary = diff.summary_line();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                if has_line_diff {
                    design::segmented_tabs(
                        ui,
                        (
                            "file-history-kicad-mode",
                            &previous.reference,
                            &current.reference,
                        ),
                        &mut kicad_ui_state.show_kicad_line_diff,
                        &[(false, "Visual Diff", None), (true, "Line Diff", None)],
                        Some(TEAL),
                    );
                }
                for (chip_text, chip_color) in &chips {
                    design::pill_tag(ui, chip_text, *chip_color, true, false);
                }
                ui.label(RichText::new(summary).size(12.0_f32).color(p.muted));
            });
            ui.add_space(6.0_f32);

            if kicad_ui_state.show_kicad_line_diff {
                if let Some(inner_content) = (**text_diff).as_ref() {
                    show_comparison_content(
                        ui,
                        previous,
                        current,
                        inner_content,
                        diff_view,
                        allow_shortcuts,
                        action,
                    );
                }
            } else {
                let viewport_h = ui.ctx().content_rect().height();
                let avail_h = ui
                    .available_height()
                    .max(viewport_h * 0.48_f32)
                    .clamp(280.0_f32, 560.0_f32);
                paint_kicad_diff_interactive(
                    ui,
                    diff,
                    &mut kicad_ui_state.kicad_diff_state,
                    avail_h,
                );
            }

            ui.data_mut(|d| {
                d.get_temp_mut_or_default::<PairStateLru<KicadComparisonUiState>>(lru_id)
                    .insert(&previous.reference, &current.reference, kicad_ui_state);
            });
        }
    }
}

fn region_source_line(ui: &mut Ui, line: &compare::Line, num_width: usize, is_after: bool) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let tone = if is_after { theme::GREEN } else { theme::CORAL };
    let row_bg = p
        .field
        .lerp_to_gamma(tone, if dark { 0.12_f32 } else { 0.10_f32 });
    let gutter_ink = p.ink_on(tone, row_bg);
    let text_ink = p.ink_on(p.text, row_bg);
    let mark = if is_after { "+" } else { "−" };
    let num = line
        .old
        .or(line.new)
        .map(|n| n.to_string())
        .unwrap_or_default();
    let gutter = format!(" {:>width$} {mark} ", num, width = num_width);

    egui::Frame::new()
        .fill(row_bg)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(
                    RichText::new(gutter)
                        .monospace()
                        .size(12.0_f32)
                        .color(gutter_ink),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&line.text)
                            .monospace()
                            .size(13.0_f32)
                            .color(text_ink),
                    )
                    .wrap()
                    .selectable(true),
                );
            });
        });
}

fn decode_image_for_diff(
    bytes: &[u8],
    path: &str,
    is_svg: bool,
) -> Result<(egui::ColorImage, u32, u32), String> {
    if is_svg {
        let (preview, tree) = ai_personas::vector_preview::render_with_tree(bytes, 2.0_f32, None)?;
        let pixmap = preview.pixels;
        let pw = pixmap.width().max(1);
        let ph = pixmap.height().max(1);
        let color_image = egui::ColorImage::from_rgba_premultiplied(
            [pw as usize, ph as usize],
            pixmap.data(),
        );
        let logical = tree.size();
        let lw = logical.width().round().max(1.0_f32) as u32;
        let lh = logical.height().round().max(1.0_f32) as u32;
        return Ok((color_image, lw, lh));
    }

    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let make_reader = || -> image::ImageReader<std::io::Cursor<&[u8]>> {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .unwrap_or_else(|_| image::ImageReader::new(std::io::Cursor::new(bytes)));
        if reader.format().is_none() {
            if let Some(fmt) = image::ImageFormat::from_extension(ext) {
                reader.set_format(fmt);
            }
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        reader
    };

    let decoded = make_reader()
        .decode()
        .map_err(|e| format!("Could not decode image: {e}"))?;
    let orig_w = decoded.width().max(1);
    let orig_h = decoded.height().max(1);
    let rgba = if orig_w.max(orig_h) > 1600 {
        decoded
            .resize(1600, 1600, image::imageops::FilterType::Triangle)
            .into_rgba8()
    } else {
        decoded.into_rgba8()
    };
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    );
    Ok((color_image, orig_w, orig_h))
}

fn build_pixel_diff_image(
    before: &egui::ColorImage,
    after: &egui::ColorImage,
) -> (egui::ColorImage, PixelDiffMetrics) {
    let bw = before.size[0];
    let bh = before.size[1];
    let aw = after.size[0];
    let ah = after.size[1];
    let w = bw.max(aw).max(1);
    let h = bh.max(ah).max(1);
    let overlap_w = bw.min(aw);
    let overlap_h = bh.min(ah);
    let resized = bw != aw || bh != ah;
    let mut pixels = Vec::with_capacity(w * h);
    let mut changed_overlap = 0u64;

    for y in 0..h {
        for x in 0..w {
            let in_before = x < bw && y < bh;
            let in_after = x < aw && y < ah;
            if in_before && in_after {
                let p0 = before.pixels[y * bw + x];
                let p1 = after.pixels[y * aw + x];
                let dr = p0.r().abs_diff(p1.r());
                let dg = p0.g().abs_diff(p1.g());
                let db = p0.b().abs_diff(p1.b());
                let da = p0.a().abs_diff(p1.a());
                let max_d = dr.max(dg).max(db).max(da);
                if max_d > 6 {
                    changed_overlap += 1;
                    let intensity = 0.55_f32 + 0.45_f32 * (f32::from(max_d) / 255.0_f32);
                    let out_r =
                        (232.0_f32 * intensity + f32::from(p1.r()) * 0.15_f32).min(255.0_f32) as u8;
                    let out_g = (72.0_f32 * (1.0_f32 - intensity * 0.4_f32)
                        + f32::from(p1.g()) * 0.15_f32)
                        .min(255.0_f32) as u8;
                    let out_b =
                        (96.0_f32 * intensity + f32::from(p1.b()) * 0.15_f32).min(255.0_f32) as u8;
                    let out_a = p0.a().max(p1.a()).max(210);
                    pixels.push(Color32::from_rgba_unmultiplied(out_r, out_g, out_b, out_a));
                } else {
                    let lum = ((u16::from(p1.r()) * 30
                        + u16::from(p1.g()) * 59
                        + u16::from(p1.b()) * 11)
                        / 100) as u8;
                    let dim_a = (u16::from(p1.a()) * 35 / 100) as u8;
                    pixels.push(Color32::from_rgba_unmultiplied(lum, lum, lum, dim_a));
                }
            } else if in_after {
                // Newly added canvas area outside prior bounds (distinct cool teal tint).
                let p1 = after.pixels[y * aw + x];
                let out_r = ((u16::from(p1.r()) * 35 + 82 * 65) / 100) as u8;
                let out_g = ((u16::from(p1.g()) * 35 + 190 * 65) / 100) as u8;
                let out_b = ((u16::from(p1.b()) * 35 + 178 * 65) / 100) as u8;
                pixels.push(Color32::from_rgba_unmultiplied(
                    out_r,
                    out_g,
                    out_b,
                    p1.a().max(150),
                ));
            } else if in_before {
                // Cropped/removed canvas area outside new bounds (distinct warm amber tint).
                let p0 = before.pixels[y * bw + x];
                let out_r = ((u16::from(p0.r()) * 35 + 224 * 65) / 100) as u8;
                let out_g = ((u16::from(p0.g()) * 35 + 158 * 65) / 100) as u8;
                let out_b = ((u16::from(p0.b()) * 35 + 88 * 65) / 100) as u8;
                pixels.push(Color32::from_rgba_unmultiplied(
                    out_r,
                    out_g,
                    out_b,
                    p0.a().max(150),
                ));
            } else {
                pixels.push(Color32::TRANSPARENT);
            }
        }
    }

    let overlap_total = (overlap_w as u64).saturating_mul(overlap_h as u64).max(1);
    let overlap_changed_pct = (changed_overlap as f32 / overlap_total as f32) * 100.0_f32;
    (
        egui::ColorImage {
            size: [w, h],
            source_size: egui::vec2(w as f32, h as f32),
            pixels,
        },
        PixelDiffMetrics {
            resized,
            overlap_changed_pct,
        },
    )
}

fn checkerboard_texture(ctx: &egui::Context, dark: bool) -> egui::TextureHandle {
    let id = egui::Id::new(("file-history-checkerboard-gpu-2x2-v1", dark));
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return tex;
    }
    let (c0, c1) = if dark {
        (Color32::from_rgb(30, 32, 37), Color32::from_rgb(39, 42, 49))
    } else {
        (
            Color32::from_rgb(241, 239, 234),
            Color32::from_rgb(228, 225, 218),
        )
    };
    let img = egui::ColorImage {
        size: [2, 2],
        source_size: egui::vec2(2.0_f32, 2.0_f32),
        pixels: vec![c0, c1, c1, c0],
    };
    let name = if dark {
        "file-history-checkerboard-dark"
    } else {
        "file-history-checkerboard-light"
    };
    let tex = ctx.load_texture(name, img, egui::TextureOptions::NEAREST_REPEAT);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    tex
}

fn paint_checkerboard(painter: &egui::Painter, rect: egui::Rect, dark: bool) {
    if !(rect.width() > 0.0_f32
        && rect.height() > 0.0_f32
        && rect.width().is_finite()
        && rect.height().is_finite())
    {
        return;
    }
    let tex = checkerboard_texture(painter.ctx(), dark);
    const CELL: f32 = 10.0_f32;
    let period = CELL * 2.0_f32;
    let uv = egui::Rect::from_min_max(
        egui::pos2(0.0_f32, 0.0_f32),
        egui::pos2(rect.width() / period, rect.height() / period),
    );
    painter.image(tex.id(), rect, uv, Color32::WHITE);
}

#[allow(clippy::too_many_arguments)]
fn paint_image_diff_plate(
    ui: &mut Ui,
    caption: &str,
    dims_label: &str,
    accent: Color32,
    texture: &egui::TextureHandle,
    plate_w: f32,
    plate_h: f32,
    side_by_side: bool,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    // Reserve 12px right scrollbar gutter so right-aligned % changed / dims never clip under the vertical scrollbar.
    let width_inset = if side_by_side { 18.0_f32 } else { 26.0_f32 };
    let frame_resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(0.9_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width((plate_w - width_inset).max(120.0_f32));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.label(design::semibold(caption, 11.5_f32).color(p.ink(accent)));
                    if !dims_label.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(dims_label)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                            );
                        });
                    }
                });
                ui.add_space(4.0_f32);
                let canvas_w = ui.available_width().max(110.0_f32);
                let canvas_h = (plate_h - 32.0_f32).max(140.0_f32);
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(canvas_w, canvas_h), egui::Sense::hover());
                paint_checkerboard(ui.painter(), rect, dark);
                let tex_sz = texture.size_vec2();
                if tex_sz.x > 0.0_f32 && tex_sz.y > 0.0_f32 {
                    let inner = rect.shrink(6.0_f32);
                    let scale = (inner.width() / tex_sz.x)
                        .min(inner.height() / tex_sz.y)
                        .min(2.0_f32);
                    let draw_sz = tex_sz * scale.max(0.01_f32);
                    let draw_rect = egui::Rect::from_center_size(inner.center(), draw_sz);
                    ui.painter().image(
                        texture.id(),
                        draw_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
                ui.painter().rect_stroke(
                    rect,
                    4.0_f32,
                    Stroke::new(0.75_f32, p.hairline),
                    egui::StrokeKind::Inside,
                );
            });
        })
        .response;
    design::specimen_card_chrome(ui.painter(), frame_resp.rect, 6.0_f32, Some(accent), p, dark);
}

#[allow(clippy::too_many_arguments)]
fn show_image_diff_comparison(
    ui: &mut Ui,
    previous: &compare::File,
    current: &compare::File,
    before_bytes: Option<&Arc<[u8]>>,
    after_bytes: &Arc<[u8]>,
    is_svg: bool,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    let cache_id = image_diff_lru_cache_id();
    let mode_lru_id = image_diff_mode_lru_id();
    let job_key = ImageDiffJobKey {
        previous_ref: previous.reference.clone(),
        current_ref: current.reference.clone(),
        is_svg,
    };

    let mut cached: CachedImageDiff = if let Some(existing) = ui.data_mut(|d| {
        d.get_temp_mut_or_default::<ImageDiffLruCache>(cache_id)
            .get(&previous.reference, &current.reference, is_svg)
    }) {
        existing
    } else {
        let async_handle = ui.data_mut(|d| {
            d.get_temp_mut_or_default::<ImageDiffAsyncHandle>(image_diff_async_state_id())
                .clone()
        });

        let mut should_spawn = false;
        let ready_payload: Option<DecodedImageDiffPayload> = {
            let mut inner = async_handle
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.desired = Some(job_key.clone());

            let ready_matches = inner
                .ready
                .as_ref()
                .is_some_and(|(ready_key, _)| *ready_key == job_key);
            if ready_matches {
                inner.ready.take().map(|(_, payload)| payload)
            } else {
                inner.ready = None;
                if !inner.in_flight.contains(&job_key)
                    && inner.in_flight.len() < MAX_CONCURRENT_IMAGE_DIFF_DECODES
                {
                    inner.in_flight.insert(job_key.clone());
                    should_spawn = true;
                }
                None
            }
        };

        if should_spawn {
            let worker_state = Arc::clone(&async_handle.0);
            let worker_key = job_key.clone();
            let before_arc = before_bytes.map(Arc::clone);
            let after_arc = Arc::clone(after_bytes);
            let prev_path = previous.path.clone();
            let curr_path = current.path.clone();
            let ctx_clone = ui.ctx().clone();

            let spawn_res = std::thread::Builder::new()
                .name("fh-image-diff".to_owned())
                .spawn(move || {
                    let computed = catch_unwind(AssertUnwindSafe(|| {
                        let decoded_before = before_arc
                            .as_deref()
                            .map(|b| decode_image_for_diff(b, &prev_path, is_svg));
                        let decoded_after = decode_image_for_diff(&after_arc, &curr_path, is_svg);
                        DecodedImageDiffPayload {
                            before: decoded_before,
                            after: decoded_after,
                        }
                    }));
                    let payload = computed.unwrap_or_else(|_| DecodedImageDiffPayload {
                        before: None,
                        after: Err(
                            "Image diff worker recovered from an unexpected decode error."
                                .to_owned(),
                        ),
                    });
                    {
                        let mut guard = worker_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.in_flight.remove(&worker_key);
                        if guard.desired.as_ref() == Some(&worker_key) {
                            guard.ready = Some((worker_key, payload));
                        }
                    }
                    ctx_clone.request_repaint();
                });

            if let Err(err) = spawn_res {
                let mut guard = async_handle
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.in_flight.remove(&job_key);
                if guard.desired.as_ref() == Some(&job_key) {
                    guard.ready = Some((
                        job_key.clone(),
                        DecodedImageDiffPayload {
                            before: None,
                            after: Err(format!("Could not start image diff worker: {err}")),
                        },
                    ));
                }
                ui.ctx().request_repaint();
            }
        }

        let Some(payload) = ready_payload else {
            design::state_card(
                ui,
                design::StateKind::Loading,
                if is_svg {
                    "Rendering SVG diff…"
                } else {
                    "Decoding image diff…"
                },
                "Decoding revisions in the background.",
                |_| {},
            );
            return;
        };

        let ctx = ui.ctx();
        let before = payload.before.map(|res| {
            res.map(|(img, orig_w, orig_h)| DecodedImageSide {
                texture: ctx.load_texture(
                    format!("fh-imgdiff-before-{}", previous.reference),
                    img,
                    egui::TextureOptions::LINEAR,
                ),
                orig_w,
                orig_h,
            })
        });
        let after = payload.after.map(|(img, orig_w, orig_h)| DecodedImageSide {
            texture: ctx.load_texture(
                format!("fh-imgdiff-after-{}", current.reference),
                img,
                egui::TextureOptions::LINEAR,
            ),
            orig_w,
            orig_h,
        });
        let built = CachedImageDiff {
            before,
            after,
            pixel_diff: None,
        };
        ui.data_mut(|d| {
            d.get_temp_mut_or_default::<ImageDiffLruCache>(cache_id)
                .insert(
                    job_key.previous_ref.clone(),
                    job_key.current_ref.clone(),
                    job_key.is_svg,
                    built.clone(),
                );
        });
        built
    };

    let mut mode = ui
        .data_mut(|d| {
            d.get_temp_mut_or_default::<PairStateLru<ImageDiffMode>>(mode_lru_id)
                .get(&previous.reference, &current.reference)
        })
        .unwrap_or(ImageDiffMode::SideBySide);
    let has_before = cached.before.as_ref().is_some_and(Result::is_ok);
    if !has_before && matches!(mode, ImageDiffMode::BeforeOnly | ImageDiffMode::PixelDiff) {
        mode = ImageDiffMode::AfterOnly;
    }

    // Lazily compute pixel diff on a background thread ONLY when PixelDiff mode is selected.
    if mode == ImageDiffMode::PixelDiff && has_before && cached.pixel_diff.is_none() {
        let px_handle = ui.data_mut(|d| {
            d.get_temp_mut_or_default::<PixelDiffAsyncHandle>(pixel_diff_async_state_id())
                .clone()
        });
        let mut spawn_px = false;
        let ready_px = {
            let mut inner = px_handle
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.desired = Some(job_key.clone());
            if inner
                .ready
                .as_ref()
                .is_some_and(|(ready_key, _)| *ready_key == job_key)
            {
                inner.ready.take().map(|(_, res)| res)
            } else {
                inner.ready = None;
                if !inner.in_flight.contains(&job_key)
                    && inner.in_flight.len() < MAX_CONCURRENT_IMAGE_DIFF_DECODES
                {
                    inner.in_flight.insert(job_key.clone());
                    spawn_px = true;
                }
                None
            }
        };
        if spawn_px {
            if let Some(before_arc) = before_bytes.map(Arc::clone) {
                let after_arc = Arc::clone(after_bytes);
                let worker_state = Arc::clone(&px_handle.0);
                let worker_key = job_key.clone();
                let prev_path = previous.path.clone();
                let curr_path = current.path.clone();
                let ctx_clone = ui.ctx().clone();
                let spawn_res = std::thread::Builder::new()
                    .name("fh-pixel-diff".to_owned())
                    .spawn(move || {
                        let computed = catch_unwind(AssertUnwindSafe(|| {
                            let (b_img, _, _) =
                                decode_image_for_diff(&before_arc, &prev_path, is_svg)?;
                            let (a_img, _, _) =
                                decode_image_for_diff(&after_arc, &curr_path, is_svg)?;
                            Ok(build_pixel_diff_image(&b_img, &a_img))
                        }));
                        let res = computed.unwrap_or_else(|_| {
                            Err("Pixel diff worker recovered from an unexpected error.".to_owned())
                        });
                        {
                            let mut guard = worker_state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.in_flight.remove(&worker_key);
                            if guard.desired.as_ref() == Some(&worker_key) {
                                guard.ready = Some((worker_key, res));
                            }
                        }
                        ctx_clone.request_repaint();
                    });
                if let Err(err) = spawn_res {
                    let mut guard = px_handle
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.in_flight.remove(&job_key);
                    if guard.desired.as_ref() == Some(&job_key) {
                        guard.ready = Some((
                            job_key.clone(),
                            Err(format!("Could not start pixel diff worker: {err}")),
                        ));
                    }
                    ui.ctx().request_repaint();
                }
            }
        }
        if let Some(res) = ready_px {
            let ctx = ui.ctx();
            let uploaded = res.map(|(diff_img, metrics)| {
                let tex = ctx.load_texture(
                    format!(
                        "fh-imgdiff-delta-{}-{}",
                        previous.reference, current.reference
                    ),
                    diff_img,
                    egui::TextureOptions::LINEAR,
                );
                (tex, metrics)
            });
            cached.pixel_diff = Some(uploaded);
            ui.data_mut(|d| {
                d.get_temp_mut_or_default::<ImageDiffLruCache>(cache_id)
                    .insert(
                        job_key.previous_ref.clone(),
                        job_key.current_ref.clone(),
                        job_key.is_svg,
                        cached.clone(),
                    );
            });
        }
    }

    let Ok(after_side) = &cached.after else {
        let err = cached
            .after
            .as_ref()
            .err()
            .map(String::as_str)
            .unwrap_or("Unable to decode image");
        design::state_card(
            ui,
            design::StateKind::Error,
            "Visual image diff unavailable",
            err,
            |ui| {
                if theme::tinted_btn(
                    ui,
                    &format!("Preview revision {}", revision(&current.reference)),
                    TEAL,
                )
                .clicked()
                {
                    *action = Some(Action::Preview(PreviewSide::Selected));
                }
            },
        );
        return;
    };

    let dims_differ = cached.before.as_ref().is_some_and(|res| {
        res.as_ref().is_ok_and(|before_side| {
            (before_side.orig_w, before_side.orig_h) != (after_side.orig_w, after_side.orig_h)
        })
    });

    // Single compact visual diff header bar: format tag, dimensions, pixel delta %, mode tabs.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
        design::pill_tag(
            ui,
            if is_svg { "SVG DIFF" } else { "IMAGE DIFF" },
            if is_svg { theme::GREEN } else { theme::BLUE },
            true,
            false,
        );
        if let Some(Ok(before_side)) = &cached.before {
            if dims_differ {
                design::pill_tag(
                    ui,
                    &format!(
                        "Canvas resized · {}×{} → {}×{}",
                        before_side.orig_w,
                        before_side.orig_h,
                        after_side.orig_w,
                        after_side.orig_h
                    ),
                    theme::ACCENT,
                    true,
                    false,
                );
            } else {
                ui.label(
                    RichText::new(format!("{}×{} px", after_side.orig_w, after_side.orig_h))
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                );
            }
        } else {
            ui.label(
                RichText::new(format!("{}×{} px", after_side.orig_w, after_side.orig_h))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted),
            );
        }
        if let Some(Ok((_, metrics))) = &cached.pixel_diff {
            let pct_label = if dims_differ || metrics.resized {
                format!("{:.1}% overlap pixels changed", metrics.overlap_changed_pct)
            } else {
                format!("{:.1}% pixels changed", metrics.overlap_changed_pct)
            };
            design::pill_tag(
                ui,
                &pct_label,
                if metrics.overlap_changed_pct > 0.0_f32 {
                    theme::CORAL
                } else {
                    theme::GREEN
                },
                true,
                false,
            );
        }
        if has_before {
            let tabs: [(ImageDiffMode, &str, Option<usize>); 4] = [
                (ImageDiffMode::SideBySide, "Side by side", None),
                (ImageDiffMode::PixelDiff, "Pixel diff", None),
                (ImageDiffMode::AfterOnly, "After", None),
                (ImageDiffMode::BeforeOnly, "Before", None),
            ];
            design::segmented_tabs(
                ui,
                (
                    "file-history-imgdiff-tabs",
                    &previous.reference,
                    &current.reference,
                ),
                &mut mode,
                &tabs,
                Some(TEAL),
            );
        }
    });
    ui.data_mut(|d| {
        d.get_temp_mut_or_default::<PairStateLru<ImageDiffMode>>(mode_lru_id)
            .insert(&previous.reference, &current.reference, mode);
    });
    ui.add_space(6.0_f32);

    let viewport_h = ui.ctx().content_rect().height();
    let plate_h = (viewport_h * 0.44_f32).clamp(240.0_f32, 480.0_f32);
    let avail_w = ui.available_width().max(220.0_f32);

    match mode {
        ImageDiffMode::SideBySide => {
            if let Some(Ok(before_side)) = &cached.before {
                let before_cap = format!("Before · Rev {}", revision(&previous.reference));
                let after_cap = format!("After · Rev {}", revision(&current.reference));
                let before_dims = format!(
                    "{}×{} · {}",
                    before_side.orig_w,
                    before_side.orig_h,
                    size(previous.bytes)
                );
                let after_dims = format!(
                    "{}×{} · {}",
                    after_side.orig_w,
                    after_side.orig_h,
                    size(current.bytes)
                );
                if avail_w >= 460.0_f32 {
                    let gap = 8.0_f32;
                    let half_w = ((avail_w - 4.0_f32 - gap) * 0.5_f32).max(160.0_f32);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        paint_image_diff_plate(
                            ui,
                            &before_cap,
                            &before_dims,
                            theme::CORAL,
                            &before_side.texture,
                            half_w,
                            plate_h,
                            true,
                        );
                        paint_image_diff_plate(
                            ui,
                            &after_cap,
                            &after_dims,
                            theme::GREEN,
                            &after_side.texture,
                            half_w,
                            plate_h,
                            true,
                        );
                    });
                } else {
                    let stacked_h = (plate_h * 0.65_f32).clamp(180.0_f32, 320.0_f32);
                    paint_image_diff_plate(
                        ui,
                        &before_cap,
                        &before_dims,
                        theme::CORAL,
                        &before_side.texture,
                        avail_w,
                        stacked_h,
                        false,
                    );
                    ui.add_space(6.0_f32);
                    paint_image_diff_plate(
                        ui,
                        &after_cap,
                        &after_dims,
                        theme::GREEN,
                        &after_side.texture,
                        avail_w,
                        stacked_h,
                        false,
                    );
                }
            } else {
                let after_cap = format!("After · Rev {}", revision(&current.reference));
                let after_dims = format!(
                    "{}×{} · {}",
                    after_side.orig_w,
                    after_side.orig_h,
                    size(current.bytes)
                );
                paint_image_diff_plate(
                    ui,
                    &after_cap,
                    &after_dims,
                    theme::GREEN,
                    &after_side.texture,
                    avail_w,
                    plate_h,
                    false,
                );
            }
        }
        ImageDiffMode::PixelDiff => match &cached.pixel_diff {
            Some(Ok((diff_tex, metrics))) => {
                let dims_lbl = if dims_differ || metrics.resized {
                    format!(
                        "Canvas resized · {:.2}% overlap changed",
                        metrics.overlap_changed_pct
                    )
                } else {
                    format!("{:.2}% changed", metrics.overlap_changed_pct)
                };
                paint_image_diff_plate(
                    ui,
                    &format!(
                        "Changed pixels · Rev {} → Rev {}",
                        revision(&previous.reference),
                        revision(&current.reference)
                    ),
                    &dims_lbl,
                    theme::CORAL,
                    diff_tex,
                    avail_w,
                    plate_h,
                    false,
                );
            }
            Some(Err(err)) => {
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Pixel diff unavailable",
                    err,
                    |_| {},
                );
            }
            None => {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Computing pixel diff…",
                    "Comparing overlapping pixels in the background.",
                    |_| {},
                );
            }
        },
        ImageDiffMode::AfterOnly => {
            paint_image_diff_plate(
                ui,
                &format!("After · Rev {}", revision(&current.reference)),
                &format!(
                    "{}×{} · {}",
                    after_side.orig_w,
                    after_side.orig_h,
                    size(current.bytes)
                ),
                theme::GREEN,
                &after_side.texture,
                avail_w,
                plate_h,
                false,
            );
        }
        ImageDiffMode::BeforeOnly => {
            if let Some(Ok(before_side)) = &cached.before {
                paint_image_diff_plate(
                    ui,
                    &format!("Before · Rev {}", revision(&previous.reference)),
                    &format!(
                        "{}×{} · {}",
                        before_side.orig_w,
                        before_side.orig_h,
                        size(previous.bytes)
                    ),
                    theme::CORAL,
                    &before_side.texture,
                    avail_w,
                    plate_h,
                    false,
                );
            }
        }
    }
}
