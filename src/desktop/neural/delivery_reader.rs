//! Spacious 1-Click inline Delivery Reader backed by a persistent off-thread
//! worker (`worker.rs`) and a bounded UI-thread LRU cache.
//!
//! Opens immediately on the report-first primary artifact
//! (`primary_report_artifact_index`), keeps zero SQLite I/O or document parsing
//! on the UI thread, prefetches visible/sibling attachments in the background,
//! and renders a full-height reading viewport with sticky Accept / Return
//! controls.

mod worker;

use super::{
    stage::model::{primary_report_artifact_index, DeliveryArtifact, DeliveryNode},
    widgets::{dual_border, dual_wash},
};
use crate::desktop::{
    design, document,
    fmt::format_bytes,
    renderers::{chrome_kit, ShellAction, ViewCommand},
    theme,
};
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Margin, RichText, Stroke, Ui};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};
use worker::{
    DeliveryReaderWorker, LoadPriority, LoadRequest, PreparedAttachment, MAX_ATTACHMENT_BYTES,
};

const LRU_CACHE_CAP: usize = 16;
const LRU_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const SIBLING_PREFETCH_COUNT: usize = 2;
const PREFETCH_IN_FLIGHT_TTL: Duration = Duration::from_secs(12);
const COPY_FEEDBACK_SECS: f64 = 1.8;
const TOAST_FEEDBACK_SECS: f64 = 2.4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::desktop::neural) enum DeliveryReaderAction {
    None,
    Close,
    StepDelivery(String),
    OpenDeliveryDesk(String, Option<String>),
    OpenArtifactFull(String, String),
    AcceptDelivery(String),
    ReturnDelivery { reference: String, note: String },
}

pub(in crate::desktop::neural) struct DeliveryReader {
    open: bool,
    opened_frame: u64,
    delivery_ref: Option<String>,
    selected_artifact_idx: usize,
    active_artifact_ref: Option<String>,
    scroll_selected_tab_into_view: bool,
    raw_mode: bool,
    return_note_open: bool,
    return_just_opened: bool,
    return_note: String,
    summary_expanded: bool,
    cache: VecDeque<(String, PreparedAttachment)>,
    cache_bytes: usize,
    in_flight_interactive: Option<String>,
    in_flight_prefetch: HashMap<String, Instant>,
    worker: DeliveryReaderWorker,
    copied_until: Option<f64>,
    toast: Option<(String, f64)>,
}

impl Default for DeliveryReader {
    fn default() -> Self {
        Self::new(PathBuf::new())
    }
}

impl DeliveryReader {
    pub fn new(root: PathBuf) -> Self {
        Self {
            open: false,
            opened_frame: 0,
            delivery_ref: None,
            selected_artifact_idx: 0,
            active_artifact_ref: None,
            scroll_selected_tab_into_view: false,
            raw_mode: false,
            return_note_open: false,
            return_just_opened: false,
            return_note: String::new(),
            summary_expanded: false,
            cache: VecDeque::with_capacity(LRU_CACHE_CAP),
            cache_bytes: 0,
            in_flight_interactive: None,
            in_flight_prefetch: HashMap::new(),
            worker: DeliveryReaderWorker::new(root),
            copied_until: None,
            toast: None,
        }
    }

    #[allow(dead_code)]
    pub fn set_root(&mut self, root: PathBuf) {
        if self.worker.root() != root.as_path() {
            self.worker.shutdown();
            self.worker.set_root(root);
            self.cache.clear();
            self.cache_bytes = 0;
            self.active_artifact_ref = None;
            self.in_flight_interactive = None;
            self.in_flight_prefetch.clear();
        }
    }

    pub fn shutdown(&mut self) {
        self.worker.shutdown();
        self.in_flight_interactive = None;
        self.in_flight_prefetch.clear();
    }

    pub fn open(
        &mut self,
        delivery: &DeliveryNode,
        artifact_ref: Option<&str>,
        ctx: &egui::Context,
    ) {
        self.drain();
        self.open = true;
        self.opened_frame = ctx.cumulative_frame_nr();
        self.sync_to_delivery(delivery, artifact_ref, ctx);
    }

    pub fn opened_this_frame(&self, ctx: &egui::Context) -> bool {
        self.open && self.opened_frame == ctx.cumulative_frame_nr()
    }

    pub fn prefetch(&mut self, delivery: &DeliveryNode, ctx: &egui::Context) {
        self.drain();
        if delivery.artifacts.is_empty() {
            return;
        }
        let primary_idx = primary_report_artifact_index(&delivery.artifacts);
        let Some(art) = delivery.artifacts.get(primary_idx) else {
            return;
        };
        self.enqueue_prefetch(&delivery.reference, art, ctx);
    }

    pub fn drain(&mut self) {
        let mut arrived: Vec<PreparedAttachment> = Vec::new();
        let disconnected = self.worker.drain_into(|item| arrived.push(item));
        for prepared in arrived {
            if self
                .in_flight_interactive
                .as_deref()
                .is_some_and(|r| r == prepared.artifact_ref)
            {
                self.in_flight_interactive = None;
            }
            self.in_flight_prefetch.remove(&prepared.artifact_ref);
            self.insert_lru(prepared.artifact_ref.clone(), prepared);
        }
        if disconnected || (self.in_flight_interactive.is_some() && !self.worker.has_receiver()) {
            self.in_flight_prefetch.clear();
            if let Some(pending_ref) = self.in_flight_interactive.take() {
                let delivery_ref = self.delivery_ref.clone().unwrap_or_default();
                self.insert_lru(
                    pending_ref.clone(),
                    PreparedAttachment::worker_error(
                        &delivery_ref,
                        &pending_ref,
                        &pending_ref,
                        "",
                        "",
                        0,
                        "Background attachment loader disconnected unexpectedly. Click Retry to reload.",
                    ),
                );
            }
        }
    }

    pub fn close(&mut self) {
        self.worker.cancel_pending();
        self.open = false;
        self.delivery_ref = None;
        self.active_artifact_ref = None;
        self.in_flight_interactive = None;
        self.in_flight_prefetch.clear();
        self.scroll_selected_tab_into_view = false;
        self.return_note_open = false;
        self.return_just_opened = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn active_delivery_ref(&self) -> Option<&str> {
        self.open
            .then_some(self.delivery_ref.as_deref())
            .flatten()
    }

    fn active_artifact_ref(&self) -> Option<&str> {
        self.open
            .then_some(self.active_artifact_ref.as_deref())
            .flatten()
    }

    fn sync_to_delivery(
        &mut self,
        delivery: &DeliveryNode,
        artifact_ref: Option<&str>,
        ctx: &egui::Context,
    ) {
        let switching_delivery =
            self.delivery_ref.as_deref() != Some(delivery.reference.as_str());
        if switching_delivery {
            self.delivery_ref = Some(delivery.reference.clone());
            self.return_note_open = false;
            self.return_note.clear();
            self.summary_expanded = false;
        }

        let target_idx = artifact_ref
            .and_then(|aref| {
                delivery
                    .artifacts
                    .iter()
                    .position(|a| a.reference == aref)
            })
            .unwrap_or_else(|| primary_report_artifact_index(&delivery.artifacts));

        self.selected_artifact_idx = target_idx;
        self.scroll_selected_tab_into_view = true;
        self.raw_mode = false;
        self.activate_selected_artifact(delivery, ctx);
    }

    fn activate_selected_artifact(&mut self, delivery: &DeliveryNode, ctx: &egui::Context) {
        let Some(primary) = delivery.artifacts.get(self.selected_artifact_idx) else {
            self.active_artifact_ref = None;
            return;
        };
        self.active_artifact_ref = Some(primary.reference.clone());
        if self.touch_lru(&primary.reference) {
            self.in_flight_interactive = None;
        } else {
            self.enqueue_interactive(&delivery.reference, primary, ctx);
        }

        // Prefetch up to 2 next sibling artifacts for 0ms tab switches.
        let total = delivery.artifacts.len();
        if total > 1 {
            let mut scheduled = 0usize;
            for offset in 1..total {
                if scheduled >= SIBLING_PREFETCH_COUNT {
                    break;
                }
                let sib_idx = (self.selected_artifact_idx + offset) % total;
                if sib_idx == self.selected_artifact_idx {
                    continue;
                }
                let sib = &delivery.artifacts[sib_idx];
                if self.has_cached(&sib.reference) {
                    continue;
                }
                if self.enqueue_prefetch(&delivery.reference, sib, ctx) {
                    scheduled += 1;
                }
            }
        }
    }

    fn has_cached(&self, artifact_ref: &str) -> bool {
        self.cache.iter().any(|(k, _)| k == artifact_ref)
    }

    fn touch_lru(&mut self, artifact_ref: &str) -> bool {
        let Some(pos) = self.cache.iter().position(|(k, _)| k == artifact_ref) else {
            return false;
        };
        if pos + 1 < self.cache.len() {
            if let Some(entry) = self.cache.remove(pos) {
                self.cache.push_back(entry);
            }
        }
        true
    }

    fn insert_lru(&mut self, key: String, val: PreparedAttachment) {
        let entry_bytes = estimate_prepared_bytes(&val);
        let active_ref = self.active_artifact_ref().map(str::to_owned);
        let is_active_key = active_ref.as_deref() == Some(key.as_str());
        let protect_active_and_budget = !is_active_key
            && (val.priority == LoadPriority::Prefetch || active_ref.is_some());

        if protect_active_and_budget {
            let protected_bytes = active_ref
                .as_deref()
                .and_then(|aref| self.cache.iter().find(|(k, _)| k == aref))
                .map_or(0, |(_, v)| estimate_prepared_bytes(v));
            if protected_bytes.saturating_add(entry_bytes) > LRU_CACHE_MAX_BYTES {
                return;
            }
            if let Some(pos) = self.cache.iter().position(|(k, _)| k == &key) {
                if let Some((_, old)) = self.cache.remove(pos) {
                    self.cache_bytes = self
                        .cache_bytes
                        .saturating_sub(estimate_prepared_bytes(&old));
                }
            }
            while !self.cache.is_empty()
                && (self.cache.len() >= LRU_CACHE_CAP
                    || self.cache_bytes.saturating_add(entry_bytes) > LRU_CACHE_MAX_BYTES)
            {
                let Some(evict_pos) = self
                    .cache
                    .iter()
                    .position(|(k, _)| active_ref.as_deref() != Some(k.as_str()))
                else {
                    break;
                };
                if let Some((_, evicted)) = self.cache.remove(evict_pos) {
                    self.cache_bytes = self
                        .cache_bytes
                        .saturating_sub(estimate_prepared_bytes(&evicted));
                }
            }
            if self.cache.len() >= LRU_CACHE_CAP
                || self.cache_bytes.saturating_add(entry_bytes) > LRU_CACHE_MAX_BYTES
            {
                return;
            }
            self.cache_bytes = self.cache_bytes.saturating_add(entry_bytes);
            self.cache.push_back((key, val));
            return;
        }

        if let Some(pos) = self.cache.iter().position(|(k, _)| k == &key) {
            if let Some((_, old)) = self.cache.remove(pos) {
                self.cache_bytes = self
                    .cache_bytes
                    .saturating_sub(estimate_prepared_bytes(&old));
            }
        }
        while !self.cache.is_empty()
            && (self.cache.len() >= LRU_CACHE_CAP
                || self.cache_bytes.saturating_add(entry_bytes) > LRU_CACHE_MAX_BYTES)
        {
            if let Some((_, evicted)) = self.cache.pop_front() {
                self.cache_bytes = self
                    .cache_bytes
                    .saturating_sub(estimate_prepared_bytes(&evicted));
            }
        }
        self.cache_bytes = self.cache_bytes.saturating_add(entry_bytes);
        self.cache.push_back((key, val));
    }

    fn evict_lru(&mut self, artifact_ref: &str) {
        if let Some(pos) = self.cache.iter().position(|(k, _)| k == artifact_ref) {
            if let Some((_, removed)) = self.cache.remove(pos) {
                self.cache_bytes = self
                    .cache_bytes
                    .saturating_sub(estimate_prepared_bytes(&removed));
            }
        }
    }

    fn build_request(
        &self,
        delivery_ref: &str,
        art: &DeliveryArtifact,
        priority: LoadPriority,
        ctx: &egui::Context,
    ) -> LoadRequest {
        LoadRequest {
            root: self.worker.root().to_path_buf(),
            delivery_ref: delivery_ref.to_owned(),
            artifact_ref: art.reference.clone(),
            name: art.name.clone(),
            path: art.path.clone(),
            media: art.media.clone(),
            blob: art.blob.clone(),
            known_size: art.size,
            priority,
            generation: 0,
            ctx: ctx.clone(),
        }
    }

    fn enqueue_interactive(
        &mut self,
        delivery_ref: &str,
        art: &DeliveryArtifact,
        ctx: &egui::Context,
    ) {
        let req = self.build_request(delivery_ref, art, LoadPriority::Interactive, ctx);
        if self.worker.request_interactive(req) {
            self.in_flight_interactive = Some(art.reference.clone());
            self.in_flight_prefetch.remove(&art.reference);
        } else {
            self.in_flight_interactive = None;
            self.in_flight_prefetch.remove(&art.reference);
            self.insert_lru(
                art.reference.clone(),
                PreparedAttachment::worker_error(
                    delivery_ref,
                    &art.reference,
                    &art.name,
                    &art.path,
                    &art.media,
                    art.size.unwrap_or(0),
                    "Background attachment loader is unavailable. Click Retry to reload.",
                ),
            );
        }
    }

    fn enqueue_prefetch(
        &mut self,
        delivery_ref: &str,
        art: &DeliveryArtifact,
        ctx: &egui::Context,
    ) -> bool {
        if self.has_cached(&art.reference) {
            return false;
        }
        if self
            .in_flight_interactive
            .as_deref()
            .is_some_and(|r| r == art.reference)
        {
            return false;
        }
        let now = Instant::now();
        self.in_flight_prefetch
            .retain(|_, ts| now.saturating_duration_since(*ts) < PREFETCH_IN_FLIGHT_TTL);
        if self.in_flight_prefetch.contains_key(&art.reference) {
            return false;
        }
        let req = self.build_request(delivery_ref, art, LoadPriority::Prefetch, ctx);
        if self.worker.request_prefetch(req) {
            self.in_flight_prefetch.insert(art.reference.clone(), now);
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        ui: &mut Ui,
        delivery: &DeliveryNode,
        deliveries_list: &[&DeliveryNode],
        owner_name: &str,
        owner_color: Color32,
        dark: bool,
    ) -> DeliveryReaderAction {
        self.drain();

        if self.delivery_ref.as_deref() != Some(delivery.reference.as_str()) {
            self.sync_to_delivery(delivery, None, ctx);
        }
        if !delivery.artifacts.is_empty() && self.selected_artifact_idx >= delivery.artifacts.len() {
            self.selected_artifact_idx = primary_report_artifact_index(&delivery.artifacts);
            self.scroll_selected_tab_into_view = true;
            self.raw_mode = false;
            self.activate_selected_artifact(delivery, ctx);
        }
        self.active_artifact_ref = delivery
            .artifacts
            .get(self.selected_artifact_idx)
            .map(|a| a.reference.clone());

        let p = theme::Palette::new(dark);
        let now = ctx.input(|i| i.time);
        let is_copied = match self.copied_until {
            Some(until) if now < until => true,
            Some(_) => {
                self.copied_until = None;
                false
            }
            None => false,
        };
        let active_toast = match self.toast.as_ref() {
            Some((msg, until)) if now < *until => Some(msg.clone()),
            Some(_) => {
                self.toast = None;
                None
            }
            None => None,
        };
        if is_copied || active_toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let mut action = DeliveryReaderAction::None;

        let (list_pos, prev_ref, next_ref) =
            neighbor_delivery_refs(deliveries_list, &delivery.reference);
        let selected_artifact = delivery.artifacts.get(self.selected_artifact_idx);
        let selected_artifact_ref = selected_artifact.map(|a| a.reference.clone());

        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::ZERO)
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                let saved_spacing = ui.spacing().item_spacing;
                ui.spacing_mut().item_spacing.y = 0.0_f32;

                // 1. Header bar
                let header_resp = egui::Frame::new()
                    .fill(p.header)
                    .corner_radius(CornerRadius {
                        nw: 8,
                        ne: 8,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().interact_size.y = 24.0_f32;
                        ui.spacing_mut().item_spacing.x = 6.0_f32;

                        let mut close_left = false;
                        let mut right_action = DeliveryReaderAction::None;

                        egui::Sides::new()
                            .height(26.0_f32)
                            .shrink_left()
                            .spacing(8.0_f32)
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    if header_pill_btn(ui, &p, "← Back", "Return to Stage (Esc)")
                                        .clicked()
                                    {
                                        close_left = true;
                                    }

                                    // Delivery title (bounded so badges stay visible; hover shows full title)
                                    let short_title =
                                        crate::desktop::fmt::truncate_chars_cow(&delivery.title, 52);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(short_title.as_ref(), 13.5_f32)
                                                .color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&delivery.title);

                                    // Owner pill
                                    if !owner_name.is_empty() {
                                        let wash = dual_wash(p, dark, owner_color);
                                        let border = dual_border(p, dark, owner_color);
                                        let ink = p.ink_on(owner_color, wash);
                                        paint_badge_pill(
                                            ui,
                                            owner_name,
                                            wash,
                                            border,
                                            ink,
                                            Some(owner_color),
                                            None,
                                            false,
                                        );
                                    }

                                    // Verdict badge
                                    let (verdict_lbl, verdict_tone) = delivery_verdict(delivery, p);
                                    let v_wash = dual_wash(p, dark, verdict_tone);
                                    paint_badge_pill(
                                        ui,
                                        verdict_lbl,
                                        v_wash,
                                        dual_border(p, dark, verdict_tone),
                                        p.ink_on(verdict_tone, v_wash),
                                        None,
                                        None,
                                        false,
                                    );

                                    // Scope badge
                                    let scope_lbl = humanize_scope(&delivery.scope);
                                    if !scope_lbl.is_empty() {
                                        paint_badge_pill(
                                            ui,
                                            &scope_lbl,
                                            p.plinth,
                                            p.border,
                                            p.ink_on(p.muted, p.plinth),
                                            None,
                                            None,
                                            false,
                                        );
                                    }

                                    // Verification checks badge
                                    if delivery.checks > 0 {
                                        let (chk_lbl, chk_tone) = if delivery.checks_failed > 0 {
                                            (
                                                format!(
                                                    "! {}/{} checks",
                                                    delivery.checks_passed, delivery.checks
                                                ),
                                                p.coral,
                                            )
                                        } else {
                                            (
                                                format!(
                                                    "✓ {}/{} checks",
                                                    delivery.checks_passed, delivery.checks
                                                ),
                                                p.teal,
                                            )
                                        };
                                        let c_wash = dual_wash(p, dark, chk_tone);
                                        let tip = format_checks_tooltip(delivery);
                                        paint_badge_pill(
                                            ui,
                                            &chk_lbl,
                                            c_wash,
                                            dual_border(p, dark, chk_tone),
                                            p.ink_on(chk_tone, c_wash),
                                            None,
                                            Some(tip.as_str()),
                                            false,
                                        );
                                    }
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    // Added right-to-left -> visual left-to-right:
                                    // [‹ Prev] [1/N] [Next ›] · [Delivery desk ↗] · [Esc ×]

                                    if header_pill_btn(ui, &p, "Esc ×", "Close reader (Esc)")
                                        .clicked()
                                    {
                                        right_action = DeliveryReaderAction::Close;
                                    }

                                    let desk_wash = dual_wash(p, dark, p.accent);
                                    let desk_ink = p.ink_on(p.accent, desk_wash);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::semibold("Delivery desk ↗", 11.5_f32)
                                                    .color(desk_ink),
                                            )
                                            .small()
                                            .fill(desk_wash)
                                            .stroke(Stroke::new(
                                                0.85_f32,
                                                dual_border(p, dark, p.accent),
                                            ))
                                            .corner_radius(CornerRadius::same(5))
                                            .min_size(egui::vec2(0.0_f32, 24.0_f32)),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(
                                            "Open full Delivery desk for verification history, archives, and export",
                                        )
                                        .clicked()
                                    {
                                        right_action = DeliveryReaderAction::OpenDeliveryDesk(
                                            delivery.reference.clone(),
                                            selected_artifact_ref.clone(),
                                        );
                                    }

                                    if deliveries_list.len() > 1 {
                                        let next_resp = ui
                                            .add_enabled(
                                                next_ref.is_some(),
                                                egui::Button::new(
                                                    design::medium("Next ›", 11.5_f32)
                                                        .color(p.ink_on(p.text, p.panel)),
                                                )
                                                .small()
                                                .fill(p.panel)
                                                .stroke(Stroke::new(0.85_f32, p.border))
                                                .corner_radius(CornerRadius::same(5))
                                                .min_size(egui::vec2(0.0_f32, 24.0_f32)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("Next delivery");
                                        if next_resp.clicked() {
                                            if let Some(ref next) = next_ref {
                                                right_action = DeliveryReaderAction::StepDelivery(
                                                    next.clone(),
                                                );
                                            }
                                        }

                                        if let Some(pos) = list_pos {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}/{}",
                                                    pos + 1,
                                                    deliveries_list.len()
                                                ))
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(p.muted),
                                            );
                                        }

                                        let prev_resp = ui
                                            .add_enabled(
                                                prev_ref.is_some(),
                                                egui::Button::new(
                                                    design::medium("‹ Prev", 11.5_f32)
                                                        .color(p.ink_on(p.text, p.panel)),
                                                )
                                                .small()
                                                .fill(p.panel)
                                                .stroke(Stroke::new(0.85_f32, p.border))
                                                .corner_radius(CornerRadius::same(5))
                                                .min_size(egui::vec2(0.0_f32, 24.0_f32)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("Previous delivery");
                                        if prev_resp.clicked() {
                                            if let Some(ref prev) = prev_ref {
                                                right_action = DeliveryReaderAction::StepDelivery(
                                                    prev.clone(),
                                                );
                                            }
                                        }
                                    }
                                },
                            );

                        if close_left {
                            self.close();
                            action = DeliveryReaderAction::Close;
                        } else if !matches!(right_action, DeliveryReaderAction::None) {
                            if matches!(right_action, DeliveryReaderAction::Close) {
                                self.close();
                            }
                            action = right_action;
                        }
                    })
                    .response;
                paint_bottom_hairline(ui, header_resp.rect, p.hairline);

                // 2. Sticky Action Footer (reserved before the middle reading area)
                egui::TopBottomPanel::bottom(egui::Id::new((
                    "delivery-reader-footer",
                    &delivery.reference,
                )))
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(p.header)
                        .corner_radius(CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: 8,
                            se: 8,
                        })
                        .inner_margin(Margin::symmetric(12, 7)),
                )
                .show_inside(ui, |ui| {
                    let top_rect = ui.max_rect();
                    ui.painter().line_segment(
                        [
                            egui::pos2(top_rect.left() - 12.0_f32, top_rect.top() - 6.5_f32),
                            egui::pos2(top_rect.right() + 12.0_f32, top_rect.top() - 6.5_f32),
                        ],
                        Stroke::new(1.0_f32, p.hairline),
                    );
                    ui.spacing_mut().item_spacing = saved_spacing;

                    let return_note_open = self.return_note_open;
                    let mut accept_clicked = false;
                    let mut toggle_return_clicked = false;
                    let mut open_full_clicked = false;

                    egui::Sides::new()
                        .height(28.0_f32)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0_f32;
                                let already_accepted = delivery.accepted == Some(true);
                                let accept_lbl = if already_accepted {
                                    "✓ Accepted"
                                } else {
                                    "✓ Accept"
                                };
                                let accept_resp = ui
                                    .add_enabled_ui(!already_accepted, |ui| {
                                        theme::primary_btn(ui, accept_lbl)
                                    })
                                    .inner;
                                if accept_resp.clicked() {
                                    accept_clicked = true;
                                }

                                let return_lbl = if return_note_open {
                                    "↩ Return ▾"
                                } else {
                                    "↩ Return…"
                                };
                                if theme::tinted_btn(ui, return_lbl, theme::CORAL).clicked() {
                                    toggle_return_clicked = true;
                                }

                                if let Some(ref msg) = active_toast {
                                    ui.label(
                                        RichText::new(msg)
                                            .size(11.5_f32)
                                            .color(p.ink_on(p.teal, p.header)),
                                    );
                                } else if is_copied {
                                    ui.label(
                                        RichText::new("Copied ✓")
                                            .size(11.5_f32)
                                            .color(p.ink_on(theme::GREEN, p.header)),
                                    );
                                }
                            },
                            |ui| {
                                if selected_artifact_ref.is_some()
                                    && header_pill_btn(
                                        ui,
                                        &p,
                                        "Open in Files ↗",
                                        "Inspect full immutable file in Files viewer",
                                    )
                                    .clicked()
                                {
                                    open_full_clicked = true;
                                }
                            },
                        );

                    if accept_clicked {
                        self.return_note_open = false;
                        self.return_note.clear();
                        action = DeliveryReaderAction::AcceptDelivery(delivery.reference.clone());
                    }
                    if toggle_return_clicked {
                        self.return_note_open = !self.return_note_open;
                        self.return_just_opened = self.return_note_open;
                    }
                    if open_full_clicked {
                        if let Some(ref aref) = selected_artifact_ref {
                            action = DeliveryReaderAction::OpenArtifactFull(
                                delivery.reference.clone(),
                                aref.clone(),
                            );
                        }
                    }

                    if self.return_note_open {
                        ui.add_space(7.0_f32);
                        let edit_id =
                            ui.make_persistent_id(("delivery-reader-return-note", &delivery.reference));
                        let has_focus = ui.memory(|m| m.has_focus(edit_id));
                        let shortcut = egui::KeyboardShortcut::new(
                            egui::Modifiers::COMMAND,
                            egui::Key::Enter,
                        );
                        let shortcut_send =
                            has_focus && ui.input_mut(|i| i.consume_shortcut(&shortcut));
                        let edit_resp = ui.add(
                            egui::TextEdit::multiline(&mut self.return_note)
                                .id(edit_id)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .margin(Margin::symmetric(8, 6))
                                .hint_text("Describe what should change before accepting…"),
                        );
                        if self.return_just_opened {
                            self.return_just_opened = false;
                            edit_resp.request_focus();
                        }
                        ui.add_space(6.0_f32);
                        let can_send = !self.return_note.trim().is_empty();
                        let mut do_send = shortcut_send && can_send;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            if ui
                                .add_enabled_ui(can_send, |ui| {
                                    theme::tinted_btn(ui, "Send return", theme::CORAL)
                                })
                                .inner
                                .clicked()
                            {
                                do_send = true;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Cancel").size(12.0_f32).color(p.muted),
                                    )
                                    .frame(false),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.return_note_open = false;
                            }
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} to send",
                                        ctx.format_shortcut(&shortcut)
                                    ))
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                                );
                            });
                        });
                        if do_send {
                            let note = self.return_note.trim().to_owned();
                            self.return_note.clear();
                            self.return_note_open = false;
                            action = DeliveryReaderAction::ReturnDelivery {
                                reference: delivery.reference.clone(),
                                note,
                            };
                        }
                    }
                });

                // 3. Body: 0-attachment deliveries show `supported_use` full-height;
                //    deliveries with attachments show Collapsible Summary + 1-Click Tab Bar + Full-Height Viewport.
                if delivery.artifacts.is_empty() {
                    self.show_text_only_body(ui, delivery, &p, dark, saved_spacing);
                } else {
                    self.show_attachment_body(
                        ctx,
                        ui,
                        delivery,
                        &p,
                        dark,
                        now,
                        is_copied,
                        saved_spacing,
                        &mut action,
                    );
                }

                ui.spacing_mut().item_spacing = saved_spacing;
            });

        action
    }

    fn show_text_only_body(
        &self,
        ui: &mut Ui,
        delivery: &DeliveryNode,
        p: &theme::Palette,
        dark: bool,
        saved_spacing: egui::Vec2,
    ) {
        if !delivery.remaining.is_empty() {
            let caveats_resp = egui::Frame::new()
                .fill(p.plinth)
                .inner_margin(Margin::symmetric(14, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::semibold("Caveats", 11.5_f32)
                                .color(p.ink_on(p.amber, p.plinth)),
                        );
                        for item in &delivery.remaining {
                            paint_caveat_chip(ui, p, dark, item);
                        }
                    });
                })
                .response;
            paint_bottom_hairline(ui, caveats_resp.rect, p.hairline);
        }

        let avail = ui.available_size();
        let body_h = avail.y.max(160.0_f32);
        egui::Frame::new()
            .fill(p.field)
            .inner_margin(Margin::ZERO)
            .show(ui, |ui| {
                ui.set_min_size(egui::vec2(avail.x.max(160.0_f32), body_h));
                egui::ScrollArea::vertical()
                    .id_salt(("delivery-reader-supported-use-full", &delivery.reference))
                    .auto_shrink([false, false])
                    .max_height(body_h)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = saved_spacing;
                        egui::Frame::NONE
                            .inner_margin(Margin::symmetric(20, 16))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if delivery.supported_use.trim().is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "No written summary or file attachments recorded on this delivery.",
                                        )
                                        .size(theme::BODY_TEXT)
                                        .color(p.muted),
                                    );
                                } else {
                                    document::message_markdown(ui, &delivery.supported_use);
                                }
                            });
                    });
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn show_attachment_body(
        &mut self,
        ctx: &egui::Context,
        ui: &mut Ui,
        delivery: &DeliveryNode,
        p: &theme::Palette,
        dark: bool,
        now: f64,
        is_copied: bool,
        saved_spacing: egui::Vec2,
        action: &mut DeliveryReaderAction,
    ) {
        // 3a. Collapsible Summary & Caveats Banner (compact by default so viewport gets 75%+ height)
        let has_summary = !delivery.supported_use.trim().is_empty();
        let has_caveats = !delivery.remaining.is_empty();
        if has_summary || has_caveats {
            let summary_resp = egui::Frame::new()
                .fill(p.plinth)
                .inner_margin(Margin::symmetric(12, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);

                    let expanded = self.summary_expanded;
                    let mut toggle_left = false;
                    let mut expand_right = false;

                    egui::Sides::new()
                        .height(22.0_f32)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                let chevron = if expanded { "▾" } else { "▸" };
                                let toggle_lbl = if has_summary {
                                    format!("{chevron} Summary")
                                } else {
                                    format!("{chevron} Caveats")
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            design::semibold(toggle_lbl, 11.5_f32)
                                                .color(p.ink_on(p.text, p.plinth)),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Expand or collapse delivery summary and caveats")
                                    .clicked()
                                {
                                    toggle_left = true;
                                }

                                if !expanded && has_summary {
                                    let one_line = first_line_excerpt(&delivery.supported_use, 140);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(one_line).size(11.5_f32).color(p.muted),
                                        )
                                        .truncate(),
                                    );
                                }
                            },
                            |ui| {
                                if has_caveats && !expanded {
                                    let count_lbl = if delivery.remaining.len() == 1 {
                                        "1 caveat".to_owned()
                                    } else {
                                        format!("{} caveats", delivery.remaining.len())
                                    };
                                    let w = dual_wash(*p, dark, p.amber);
                                    let resp = paint_badge_pill(
                                        ui,
                                        &count_lbl,
                                        w,
                                        dual_border(*p, dark, p.amber),
                                        p.ink_on(p.amber, w),
                                        None,
                                        Some("Click to inspect remaining caveats"),
                                        true,
                                    );
                                    if resp.clicked() {
                                        expand_right = true;
                                    }
                                }
                            },
                        );

                    if toggle_left {
                        self.summary_expanded = !self.summary_expanded;
                    } else if expand_right {
                        self.summary_expanded = true;
                    }

                    if self.summary_expanded {
                        ui.add_space(4.0_f32);
                        if has_summary {
                            egui::ScrollArea::vertical()
                                .id_salt(("delivery-reader-summary-md", &delivery.reference))
                                .max_height(160.0_f32)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing = saved_spacing;
                                    document::message_markdown(ui, &delivery.supported_use);
                                });
                        }
                        if has_caveats {
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                for item in &delivery.remaining {
                                    paint_caveat_chip(ui, p, dark, item);
                                }
                            });
                        }
                    }
                })
                .response;
            paint_bottom_hairline(ui, summary_resp.rect, p.hairline);
        }

        // Snapshot active attachment metadata before tab bar so we avoid borrow conflicts.
        let primary_idx = primary_report_artifact_index(&delivery.artifacts);
        let active_art = &delivery.artifacts[self.selected_artifact_idx];
        let active_ref = active_art.reference.clone();
        let active_path = active_art.path.clone();
        let active_known_size = active_art.size;

        let cached_meta = self.cache.iter().find(|(k, _)| k == &active_ref).map(|(_, prep)| {
            let probe_summary = prep.probe.as_ref().map(|pr| {
                format!("{} · {}", pr.presentation.display_name, pr.encoding)
            });
            (
                prep.raw_text.is_some(),
                prep.verified,
                prep.sha256.clone(),
                prep.byte_len,
                prep.outcome
                    .as_ref()
                    .is_some_and(|o| o.view.capabilities().copyable),
                probe_summary,
            )
        });
        let has_raw_text = cached_meta.as_ref().is_some_and(|m| m.0);
        let is_verified = cached_meta.as_ref().is_some_and(|m| m.1);
        let verified_sha = cached_meta.as_ref().and_then(|m| m.2.clone());
        let display_bytes = cached_meta
            .as_ref()
            .and_then(|m| (m.1 || m.3 > 0).then_some(m.3))
            .or(active_known_size);
        let view_copyable = cached_meta.as_ref().is_some_and(|m| m.4);
        let probe_summary = cached_meta.as_ref().and_then(|m| m.5.clone());

        // 3b. 1-Click Attachment Tab Bar
        let selected_idx = self.selected_artifact_idx;
        let should_scroll_selected_tab = self.scroll_selected_tab_into_view;
        let raw_active = self.raw_mode;
        let mut clicked_tab: Option<usize> = None;
        let mut clicked_copy = false;
        let mut copied_sha: Option<String> = None;
        let mut set_raw_mode: Option<bool> = None;

        let tab_bar_resp = egui::Frame::new()
            .fill(if dark { p.plinth } else { p.header })
            .inner_margin(Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().item_spacing.x = 5.0_f32;

                egui::Sides::new()
                    .height(32.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            egui::ScrollArea::horizontal()
                                .id_salt(("delivery-reader-tabs", &delivery.reference))
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        for (idx, art) in delivery.artifacts.iter().enumerate() {
                                            let selected = idx == selected_idx;
                                            let is_primary = idx == primary_idx;
                                            if paint_attachment_tab(
                                                ui,
                                                p,
                                                dark,
                                                art,
                                                selected,
                                                is_primary,
                                                selected && should_scroll_selected_tab,
                                            ) {
                                                clicked_tab = Some(idx);
                                            }
                                        }
                                    });
                                });
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            // Right-to-left: [Rendered | Raw] · [Copy] · [✓ Size]

                            // Byte-integrity & size chip
                            if let Some(sz) = display_bytes {
                                let size_str = format_bytes(sz);
                                if is_verified {
                                    let wash = dual_wash(*p, dark, p.teal);
                                    let ink = p.ink_on(p.teal, wash);
                                    let mut tip = match verified_sha.as_deref() {
                                        Some(sha) => format!(
                                            "SHA-256 verified against retained workspace object\n{sha}\nClick to copy SHA-256"
                                        ),
                                        None => {
                                            "SHA-256 verified against retained workspace object"
                                                .to_owned()
                                        }
                                    };
                                    if let Some(ref summary) = probe_summary {
                                        tip = format!("{summary}\n{tip}");
                                    }
                                    let resp = ui
                                        .add(
                                            egui::Button::new(
                                                design::mono_bold(
                                                    format!("✓ {size_str}"),
                                                    10.5_f32,
                                                )
                                                .color(ink),
                                            )
                                            .small()
                                            .fill(wash)
                                            .stroke(Stroke::new(
                                                0.85_f32,
                                                dual_border(*p, dark, p.teal),
                                            ))
                                            .corner_radius(CornerRadius::same(10))
                                            .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(tip);
                                    if resp.clicked() {
                                        copied_sha = verified_sha.clone();
                                    }
                                } else {
                                    paint_badge_pill(
                                        ui,
                                        &size_str,
                                        p.panel,
                                        p.border,
                                        p.ink_on(p.muted, p.panel),
                                        None,
                                        None,
                                        false,
                                    );
                                }
                            }

                            // Copy button
                            let copy_lbl = if is_copied { "Copied ✓" } else { "Copy" };
                            let copy_fill = if is_copied {
                                dual_wash(*p, dark, theme::GREEN)
                            } else {
                                p.panel
                            };
                            let copy_ink = if is_copied {
                                p.ink_on(theme::GREEN, copy_fill)
                            } else {
                                p.ink_on(p.text, p.panel)
                            };
                            let copy_stroke = if is_copied {
                                Stroke::new(0.85_f32, dual_border(*p, dark, theme::GREEN))
                            } else {
                                Stroke::new(0.85_f32, p.border)
                            };
                            let copy_hover = if has_raw_text || view_copyable {
                                "Copy attachment contents to clipboard"
                            } else {
                                "Copy attachment path to clipboard"
                            };
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::medium(copy_lbl, 11.0_f32).color(copy_ink),
                                    )
                                    .small()
                                    .fill(copy_fill)
                                    .stroke(copy_stroke)
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(copy_hover)
                                .clicked()
                            {
                                clicked_copy = true;
                            }

                            // [Rendered | Raw] toggle for text/markdown files
                            if has_raw_text {
                                if paint_segment_pill(ui, p, dark, "Raw", raw_active) {
                                    set_raw_mode = Some(true);
                                }
                                if paint_segment_pill(ui, p, dark, "Rendered", !raw_active) {
                                    set_raw_mode = Some(false);
                                }
                            }

                            // Compact muted attachment counter pill for multi-attachment packages (> 4)
                            if delivery.artifacts.len() > 4 {
                                let active_1based = selected_idx.saturating_add(1);
                                let total = delivery.artifacts.len();
                                let counter_lbl = format!("{active_1based}/{total}");
                                let counter_tip = format!("Attachment {active_1based} of {total}");
                                let font = FontId::monospace(theme::CAPTION_TEXT);
                                let ink = p.ink_on(p.muted, p.panel);
                                let galley = ui.painter().layout_no_wrap(counter_lbl, font, ink);
                                let pad_x = 7.0_f32;
                                let size = egui::vec2(
                                    galley.size().x + pad_x * 2.0_f32,
                                    (galley.size().y + 5.0_f32).max(20.0_f32),
                                );
                                let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
                                ui.painter().rect(
                                    rect,
                                    CornerRadius::same(10),
                                    p.panel,
                                    Stroke::new(0.8_f32, p.hairline),
                                    egui::StrokeKind::Inside,
                                );
                                ui.painter().galley(
                                    egui::pos2(
                                        rect.left() + pad_x,
                                        rect.center().y - galley.size().y * 0.5_f32,
                                    ),
                                    galley,
                                    ink,
                                );
                                resp.on_hover_text(counter_tip);
                            }
                        },
                    );
            })
            .response;
        paint_bottom_hairline(ui, tab_bar_resp.rect, p.hairline);

        if should_scroll_selected_tab && selected_idx < delivery.artifacts.len() {
            self.scroll_selected_tab_into_view = false;
        }

        if let Some(raw) = set_raw_mode {
            self.raw_mode = raw;
        }

        if let Some(sha) = copied_sha {
            ctx.copy_text(sha);
            self.toast = Some(("SHA-256 copied ✓".to_owned(), now + TOAST_FEEDBACK_SECS));
        }

        if let Some(new_idx) = clicked_tab {
            if new_idx != self.selected_artifact_idx && new_idx < delivery.artifacts.len() {
                self.selected_artifact_idx = new_idx;
                self.scroll_selected_tab_into_view = true;
                self.raw_mode = false;
                self.activate_selected_artifact(delivery, ctx);
            }
        }

        let current_art = &delivery.artifacts[self.selected_artifact_idx];
        let current_ref = current_art.reference.clone();
        let current_name = current_art.name.clone();
        let current_size = current_art.size;

        if clicked_copy {
            let mut copied = false;
            if let Some((_, prep)) = self.cache.iter_mut().find(|(k, _)| k == &active_ref) {
                if let Some(raw) = &prep.raw_text {
                    ctx.copy_text(raw.as_ref().to_owned());
                    copied = true;
                } else if let Some(outcome) = prep.outcome.as_mut() {
                    if outcome.view.capabilities().copyable {
                        outcome.view.on_command(ViewCommand::Copy, ctx);
                        copied = true;
                    }
                }
            }
            if !copied {
                ctx.copy_text(if active_path.is_empty() {
                    active_ref.clone()
                } else {
                    active_path
                });
            }
            self.copied_until = Some(now + COPY_FEEDBACK_SECS);
        }

        // 3c. Full-Height Reading Viewport (zero UI-thread DB I/O!)
        if !self.has_cached(&current_ref)
            && self.in_flight_interactive.as_deref() != Some(current_ref.as_str())
        {
            self.enqueue_interactive(&delivery.reference, current_art, ctx);
        }
        let Some(pos) = self.cache.iter().position(|(k, _)| k == &current_ref) else {
            paint_loading_viewport(ui, p, &current_name, current_size);
            return;
        };

        let raw_mode = self.raw_mode;
        let mut retry_requested = false;
        let mut open_full_requested = false;
        let mut open_desk_requested = false;
        let mut collected_actions: Vec<ShellAction> = Vec::new();

        {
            let (_, prepared) = &mut self.cache[pos];
            if prepared.oversize {
                let avail = ui.available_size();
                let body_h = avail.y.max(180.0_f32);
                egui::Frame::new()
                    .fill(p.field)
                    .inner_margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(
                            (avail.x - 48.0_f32).max(160.0_f32),
                            (body_h - 48.0_f32).max(120.0_f32),
                        ));
                        ui.spacing_mut().item_spacing = saved_spacing;
                        ui.vertical_centered(|ui| {
                            ui.add_space(((body_h - 140.0_f32) * 0.35_f32).max(16.0_f32));
                            ui.label(
                                design::semibold(&prepared.name, 14.5_f32).color(p.text),
                            );
                            ui.add_space(4.0_f32);
                            ui.label(
                                RichText::new(format!(
                                    "{} exceeds the {} inline reader limit.",
                                    format_bytes(prepared.byte_len),
                                    format_bytes(MAX_ATTACHMENT_BYTES)
                                ))
                                .size(theme::BODY_TEXT)
                                .color(p.muted),
                            );
                            ui.add_space(12.0_f32);
                            ui.horizontal(|ui| {
                                if theme::primary_btn(ui, "Open in Files ↗").clicked() {
                                    open_full_requested = true;
                                }
                                if header_pill_btn(
                                    ui,
                                    p,
                                    "Delivery desk ↗",
                                    "Open in Delivery desk",
                                )
                                .clicked()
                                {
                                    open_desk_requested = true;
                                }
                            });
                        });
                    });
            } else if prepared.outcome.is_none() && prepared.raw_text.is_none() {
                let err_msg = prepared
                    .error
                    .as_deref()
                    .unwrap_or("Unable to prepare attachment preview.");
                let avail = ui.available_size();
                let body_h = avail.y.max(180.0_f32);
                egui::Frame::new()
                    .fill(p.field)
                    .inner_margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(
                            (avail.x - 48.0_f32).max(160.0_f32),
                            (body_h - 48.0_f32).max(120.0_f32),
                        ));
                        ui.spacing_mut().item_spacing = saved_spacing;
                        ui.label(
                            design::semibold("Could not display attachment", 14.0_f32)
                                .color(p.ink_on(p.amber, p.field)),
                        );
                        ui.add_space(6.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(err_msg)
                                    .size(theme::BODY_TEXT)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                        ui.add_space(12.0_f32);
                        ui.horizontal(|ui| {
                            if header_pill_btn(ui, p, "Retry", "Retry loading attachment").clicked()
                            {
                                retry_requested = true;
                            }
                            if header_pill_btn(
                                ui,
                                p,
                                "Open in Files ↗",
                                "Open file in full Files viewer",
                            )
                            .clicked()
                            {
                                open_full_requested = true;
                            }
                        });
                    });
            } else if raw_mode && prepared.raw_text.is_some() {
                if let Some(raw) = prepared.raw_text.as_deref() {
                    paint_raw_text_viewport(
                        ui,
                        p,
                        &prepared.artifact_ref,
                        raw,
                        &prepared.raw_text_lines,
                        saved_spacing,
                    );
                }
            } else if let Some(outcome) = prepared.outcome.as_mut() {
                if let Some(notice) = outcome.view.truncation_notice() {
                    chrome_kit::amber_notice_banner(ui, &notice);
                } else if let Some(note) = outcome.fallback_note.as_deref() {
                    chrome_kit::amber_notice_banner(ui, &format!("Fallback view: {note}"));
                }

                let avail_w = ui.available_width().max(160.0_f32);
                let body_h = ui.available_height().max(180.0_f32);
                let salt = (
                    "delivery-reader-view",
                    &prepared.artifact_ref,
                    &outcome.active_id,
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(avail_w, body_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing = saved_spacing;
                        ui.set_min_size(egui::vec2(avail_w, body_h));
                        ui.set_max_height(body_h);
                        let clip = egui::Rect::from_min_size(
                            ui.cursor().min,
                            egui::vec2(avail_w, body_h),
                        );
                        ui.set_clip_rect(clip.intersect(ui.clip_rect()));
                        ui.push_id(salt, |ui| {
                            outcome.view.ui(ui, &mut collected_actions);
                        });
                    },
                );
            } else if let Some(raw) = prepared.raw_text.as_deref() {
                paint_raw_text_viewport(
                    ui,
                    p,
                    &prepared.artifact_ref,
                    raw,
                    &prepared.raw_text_lines,
                    saved_spacing,
                );
            }
        }

        for shell_act in collected_actions {
            match shell_act {
                ShellAction::CopyText(text) => {
                    ctx.copy_text(text);
                    self.copied_until = Some(now + COPY_FEEDBACK_SECS);
                }
                ShellAction::Toast(msg) => {
                    self.toast = Some((msg, now + TOAST_FEEDBACK_SECS));
                }
                ShellAction::OpenMember { .. } => {
                    *action = DeliveryReaderAction::OpenDeliveryDesk(
                        delivery.reference.clone(),
                        Some(current_ref.clone()),
                    );
                }
                ShellAction::SwitchRenderer(_) => {}
            }
        }

        if retry_requested {
            self.evict_lru(&current_ref);
            self.enqueue_interactive(&delivery.reference, current_art, ctx);
        }
        if open_full_requested {
            *action = DeliveryReaderAction::OpenArtifactFull(
                delivery.reference.clone(),
                current_ref.clone(),
            );
        }
        if open_desk_requested {
            *action = DeliveryReaderAction::OpenDeliveryDesk(
                delivery.reference.clone(),
                Some(current_ref),
            );
        }
    }
}

fn estimate_prepared_bytes(prep: &PreparedAttachment) -> usize {
    let meta_bytes = prep.delivery_ref.len()
        + prep.artifact_ref.len()
        + prep.name.len()
        + prep.path.len()
        + prep.media.len()
        + prep.sha256.as_ref().map_or(0, String::len)
        + prep.error.as_ref().map_or(0, String::len)
        + 256;
    let raw_bytes = prep.raw_text.as_ref().map_or(0, |s| s.len());
    let line_index_bytes = prep
        .raw_text_lines
        .len()
        .saturating_mul(std::mem::size_of::<(usize, usize)>());
    let rendered_bytes = if prep.outcome.is_some()
        || (!prep.oversize && prep.error.is_none() && raw_bytes == 0)
    {
        usize::try_from(prep.byte_len).unwrap_or(usize::MAX)
    } else {
        0
    };
    meta_bytes
        .saturating_add(raw_bytes)
        .saturating_add(line_index_bytes)
        .saturating_add(rendered_bytes)
}

fn delivery_verdict(d: &DeliveryNode, p: theme::Palette) -> (&'static str, Color32) {
    if d.accepted == Some(true) {
        ("Accepted ✓", theme::GREEN)
    } else if d.accepted == Some(false) {
        ("Returned", p.coral)
    } else if d.checks_failed > 0 {
        ("Checks failed", p.coral)
    } else if d.checks > 0 {
        ("Verified", p.teal)
    } else {
        ("Awaiting review", p.amber)
    }
}

fn humanize_scope(scope: &str) -> String {
    let trimmed = scope.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced = trimmed.replace('_', " ");
    let mut chars = replaced.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
    }
}

fn format_checks_tooltip(d: &DeliveryNode) -> String {
    if d.checks_list.is_empty() {
        return format!("{}/{} verification checks passed", d.checks_passed, d.checks);
    }
    let mut out = String::new();
    for (idx, chk) in d.checks_list.iter().take(6).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mark = if chk.passed { "✓" } else { "×" };
        let desc = if !chk.purpose.trim().is_empty() {
            chk.purpose.trim()
        } else if !chk.program.trim().is_empty() {
            chk.program.trim()
        } else {
            "Verification check"
        };
        out.push_str(&format!("{mark} {desc}"));
    }
    if d.checks_list.len() > 6 {
        out.push_str(&format!("\n… +{} more", d.checks_list.len() - 6));
    }
    out
}

fn first_line_excerpt(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in text.trim().chars() {
        let ch = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if prev_ws {
                continue;
            }
            prev_ws = true;
        } else {
            prev_ws = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn paint_bottom_hairline(ui: &Ui, rect: egui::Rect, color: Color32) {
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.bottom() - 0.5_f32),
            egui::pos2(rect.right(), rect.bottom() - 0.5_f32),
        ],
        Stroke::new(1.0_f32, color),
    );
}

fn header_pill_btn(ui: &mut Ui, p: &theme::Palette, label: &str, hover: &str) -> egui::Response {
    ui.add(
        egui::Button::new(design::medium(label, 11.5_f32).color(p.ink_on(p.text, p.panel)))
            .small()
            .fill(p.panel)
            .stroke(Stroke::new(0.85_f32, p.border))
            .corner_radius(CornerRadius::same(5))
            .min_size(egui::vec2(0.0_f32, 24.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(hover)
}

#[allow(clippy::too_many_arguments)]
fn paint_badge_pill(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    border: Color32,
    ink: Color32,
    dot: Option<Color32>,
    hover: Option<&str>,
    clickable: bool,
) -> egui::Response {
    let font = FontId::new(10.5_f32, theme::font_semibold());
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
    let dot_w = if dot.is_some() { 10.0_f32 } else { 0.0_f32 };
    let pad_x = 7.0_f32;
    let size = egui::vec2(
        galley.size().x + pad_x * 2.0_f32 + dot_w,
        (galley.size().y + 5.0_f32).max(20.0_f32),
    );
    let sense = if clickable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(size, sense);
    ui.painter().rect(
        rect,
        CornerRadius::same(10),
        fill,
        Stroke::new(0.8_f32, border),
        egui::StrokeKind::Inside,
    );
    let mut x = rect.left() + pad_x;
    if let Some(dot_col) = dot {
        ui.painter()
            .circle_filled(egui::pos2(x + 3.0_f32, rect.center().y), 3.0_f32, dot_col);
        x += dot_w;
    }
    ui.painter().galley(
        egui::pos2(x, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );
    if clickable {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    if let Some(tip) = hover {
        resp = resp.on_hover_text(tip);
    }
    resp
}

fn paint_caveat_chip(ui: &mut Ui, p: &theme::Palette, dark: bool, text: &str) {
    let wash = dual_wash(*p, dark, p.amber);
    let border = dual_border(*p, dark, p.amber);
    let ink = p.ink_on(p.amber, wash);
    let short = crate::desktop::fmt::truncate_chars_cow(text.trim(), 96);
    egui::Frame::new()
        .fill(wash)
        .stroke(Stroke::new(0.8_f32, border))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(format!("! {short}")).size(11.0_f32).color(ink))
                .on_hover_text(text);
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_attachment_tab(
    ui: &mut Ui,
    p: &theme::Palette,
    dark: bool,
    art: &DeliveryArtifact,
    selected: bool,
    is_primary: bool,
    scroll_into_view: bool,
) -> bool {
    let badge_col = Color32::from_rgb(art.color[0], art.color[1], art.color[2]);
    let display = if is_primary {
        format!("★ {}", crate::desktop::fmt::truncate_chars_cow(&art.name, 34))
    } else {
        crate::desktop::fmt::truncate_chars_cow(&art.name, 34).into_owned()
    };
    let font = if selected {
        FontId::new(11.5_f32, theme::font_semibold())
    } else {
        FontId::new(11.5_f32, theme::font_medium())
    };
    let galley = ui
        .painter()
        .layout_no_wrap(display, font, Color32::PLACEHOLDER);
    let pad_x = 8.0_f32;
    let dot_w = 9.0_f32;
    let size = egui::vec2(
        galley.size().x + pad_x * 2.0_f32 + dot_w,
        (galley.size().y + 6.0_f32).max(22.0_f32),
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if selected && scroll_into_view {
        resp.scroll_to_me(Some(Align::Center));
    }
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, stroke, ink) = if selected {
        let w = dual_wash(*p, dark, p.accent);
        (
            w,
            Stroke::new(0.95_f32, dual_border(*p, dark, p.accent)),
            p.ink_on(p.accent, w),
        )
    } else if hovered {
        (
            p.hover,
            Stroke::new(0.75_f32, p.border),
            p.ink_on(p.text, p.hover),
        )
    } else {
        (p.panel, Stroke::new(0.75_f32, p.hairline), p.muted)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(11),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    ui.painter().circle_filled(
        egui::pos2(rect.left() + pad_x + 2.5_f32, rect.center().y),
        2.7_f32,
        badge_col,
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + pad_x + dot_w,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    let mut tip = if art.path.is_empty() {
        art.name.clone()
    } else {
        art.path.clone()
    };
    if let Some(sz) = art.size {
        tip.push_str(&format!(" · {}", format_bytes(sz)));
    }
    if !art.badge.is_empty() {
        tip.push_str(&format!(" · {}", art.badge));
    }
    if is_primary {
        tip.push_str("\nPrimary report artifact");
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

fn paint_segment_pill(
    ui: &mut Ui,
    p: &theme::Palette,
    dark: bool,
    label: &str,
    active: bool,
) -> bool {
    let (fill, stroke, ink) = if active {
        let w = dual_wash(*p, dark, p.accent);
        (
            w,
            Stroke::new(0.9_f32, dual_border(*p, dark, p.accent)),
            p.ink_on(p.accent, w),
        )
    } else {
        (p.panel, Stroke::new(0.8_f32, p.border), p.muted)
    };
    let rt = if active {
        design::semibold(label, 11.0_f32).color(ink)
    } else {
        design::medium(label, 11.0_f32).color(ink)
    };
    ui.add(
        egui::Button::new(rt)
            .small()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(5))
            .min_size(egui::vec2(0.0_f32, 22.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

fn paint_loading_viewport(ui: &mut Ui, p: &theme::Palette, name: &str, size: Option<u64>) {
    let avail = ui.available_size();
    let body_h = avail.y.max(180.0_f32);
    let body_w = avail.x.max(160.0_f32);
    egui::Frame::new()
        .fill(p.field)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_size(egui::vec2(
                (body_w - 32.0_f32).max(120.0_f32),
                (body_h - 32.0_f32).max(120.0_f32),
            ));
            ui.vertical_centered(|ui| {
                ui.add_space(((body_h - 110.0_f32) * 0.4_f32).max(16.0_f32));
                design::inline_calm_spinner(ui, 18.0_f32, p.accent);
                ui.add_space(8.0_f32);
                ui.label(
                    design::semibold(format!("Loading {name}…"), theme::BODY_TEXT).color(p.text),
                );
                if let Some(sz) = size {
                    ui.add_space(3.0_f32);
                    ui.label(
                        RichText::new(format!(
                            "{} · verifying SHA-256 & rendering off-thread",
                            format_bytes(sz)
                        ))
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                    );
                }
            });
        });
}

fn paint_raw_text_viewport(
    ui: &mut Ui,
    p: &theme::Palette,
    artifact_ref: &str,
    raw: &str,
    line_ranges: &[(usize, usize)],
    saved_spacing: egui::Vec2,
) {
    let avail = ui.available_size();
    let body_h = avail.y.max(180.0_f32);
    let pad = Margin::symmetric(14, 10);
    let inner_w = (avail.x - f32::from(pad.left + pad.right)).max(160.0_f32);
    let inner_h = (body_h - f32::from(pad.top + pad.bottom)).max(120.0_f32);
    let font = FontId::monospace(12.2_f32);
    let row_h = ui.ctx().fonts_mut(|f| f.row_height(&font)).max(15.0_f32);

    egui::Frame::new()
        .fill(p.field)
        .inner_margin(pad)
        .show(ui, |ui| {
            ui.set_min_size(egui::vec2(inner_w, inner_h));
            if raw.is_empty() {
                ui.spacing_mut().item_spacing = saved_spacing;
                ui.label(RichText::new("Empty file").color(p.muted));
                return;
            }
            let fallback_range = [(0usize, raw.len())];
            let ranges = if line_ranges.is_empty() {
                &fallback_range[..]
            } else {
                line_ranges
            };
            // Zero vertical spacing so `ScrollArea::show_rows` pitch matches `row_h` exactly.
            ui.spacing_mut().item_spacing.y = 0.0_f32;
            egui::ScrollArea::both()
                .id_salt(("delivery-reader-raw", artifact_ref))
                .auto_shrink([false, false])
                .min_scrolled_height(inner_h)
                .max_height(inner_h)
                .show_rows(ui, row_h, ranges.len(), |ui, row_range| {
                    for idx in row_range {
                        let (start, end) = ranges.get(idx).copied().unwrap_or((0, 0));
                        let line = raw.get(start..end).unwrap_or("");
                        if line.is_empty() {
                            ui.allocate_exact_size(
                                egui::vec2(1.0_f32, row_h),
                                egui::Sense::hover(),
                            );
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(line).font(font.clone()).color(p.text),
                                )
                                .extend()
                                .selectable(true),
                            );
                        }
                    }
                });
        });
}

fn neighbor_delivery_refs(
    deliveries_list: &[&DeliveryNode],
    current_ref: &str,
) -> (Option<usize>, Option<String>, Option<String>) {
    let list_pos = deliveries_list
        .iter()
        .position(|d| d.reference == current_ref);
    let prev_ref = list_pos
        .and_then(|idx| idx.checked_sub(1))
        .and_then(|idx| deliveries_list.get(idx))
        .map(|d| d.reference.clone());
    let next_ref = list_pos
        .and_then(|idx| deliveries_list.get(idx + 1))
        .map(|d| d.reference.clone());
    (list_pos, prev_ref, next_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    fn sample_artifact(reference: &str, name: &str, media: &str, size: u64) -> DeliveryArtifact {
        DeliveryArtifact {
            reference: reference.to_owned(),
            name: name.to_owned(),
            path: format!("reports/{name}"),
            badge: "MD",
            color: [90, 140, 220],
            size: Some(size),
            media: media.to_owned(),
            revision: Some(1),
            blob: Some(format!("blob-{reference}")),
        }
    }

    fn sample_delivery(reference: &str, artifacts: Vec<DeliveryArtifact>) -> DeliveryNode {
        DeliveryNode {
            reference: reference.to_owned(),
            work: "work:1".to_owned(),
            owner: "ada".to_owned(),
            title: format!("Delivery {reference}"),
            scope: "complete".to_owned(),
            supported_use: String::new(),
            mandate: String::new(),
            artifacts,
            remaining: Vec::new(),
            accepted: None,
            reviewed: false,
            checks: 0,
            checks_passed: 0,
            checks_failed: 0,
            checks_list: Vec::new(),
            peer_supported: 0,
            peer_concern: 0,
            peer_inconclusive: 0,
            peer_review_items: Vec::new(),
            issued_seq: Some(1),
            issued_created: Some(1_700_000_000),
        }
    }

    fn sample_prepared(artifact_ref: &str) -> PreparedAttachment {
        let raw = "cached report";
        PreparedAttachment {
            delivery_ref: "delivery:d1@1".to_owned(),
            artifact_ref: artifact_ref.to_owned(),
            name: format!("{artifact_ref}.md"),
            path: format!("reports/{artifact_ref}.md"),
            media: "text/markdown".to_owned(),
            priority: LoadPriority::Interactive,
            byte_len: 42,
            sha256: Some("deadbeef".to_owned()),
            verified: true,
            probe: None,
            raw_text: Some(Arc::<str>::from(raw)),
            raw_text_lines: worker::index_raw_text_lines(raw),
            outcome: None,
            error: None,
            oversize: false,
        }
    }

    #[test]
    fn lru_cache_eviction_bounds_and_hit_lookup() {
        assert_eq!(LRU_CACHE_CAP, 16);
        let mut reader = DeliveryReader::new(PathBuf::new());

        for i in 0..LRU_CACHE_CAP {
            let key = format!("asset:a{i}");
            reader.insert_lru(key.clone(), sample_prepared(&key));
            assert!(reader.cache.len() <= LRU_CACHE_CAP);
        }
        assert_eq!(reader.cache.len(), LRU_CACHE_CAP);
        assert!(reader.has_cached("asset:a0"));
        assert!(!reader.has_cached("asset:missing"));

        // Touch the oldest entry (`a0`) so it moves to MRU and survives subsequent evictions.
        assert!(reader.touch_lru("asset:a0"));
        assert!(!reader.touch_lru("asset:missing"));
        assert_eq!(
            reader.cache.back().map(|(k, _)| k.as_str()),
            Some("asset:a0")
        );

        // Insert past `LRU_CACHE_CAP` (covering `LRU_CACHE_CAP + 1` eviction boundary and beyond).
        for i in LRU_CACHE_CAP..(LRU_CACHE_CAP + 3) {
            let key = format!("asset:a{i}");
            reader.insert_lru(key.clone(), sample_prepared(&key));
            assert_eq!(reader.cache.len(), LRU_CACHE_CAP);
        }

        // `a0` was touched so `a1`, `a2`, `a3` were evicted first while `a0` and `a{cap}..=a{cap+2}` remain.
        assert!(reader.has_cached("asset:a0"));
        assert!(!reader.has_cached("asset:a1"));
        assert!(!reader.has_cached("asset:a2"));
        assert!(!reader.has_cached("asset:a3"));
        for i in LRU_CACHE_CAP..(LRU_CACHE_CAP + 3) {
            let key = format!("asset:a{i}");
            assert!(reader.has_cached(&key), "expected {key} to remain cached");
        }

        // Re-inserting an existing key updates in place without growing beyond `LRU_CACHE_CAP`.
        let update_key = format!("asset:a{LRU_CACHE_CAP}");
        reader.insert_lru(update_key.clone(), sample_prepared(&update_key));
        assert_eq!(reader.cache.len(), LRU_CACHE_CAP);
        assert_eq!(
            reader.cache.back().map(|(k, _)| k.as_str()),
            Some(update_key.as_str())
        );

        reader.evict_lru(&update_key);
        assert!(!reader.has_cached(&update_key));
        assert_eq!(reader.cache.len(), LRU_CACHE_CAP - 1);
    }

    #[test]
    fn lru_cache_enforces_eight_mib_byte_budget() {
        let mut reader = DeliveryReader::new(PathBuf::new());

        let make_sized = |artifact_ref: &str, raw_bytes: usize, byte_len: u64| PreparedAttachment {
            delivery_ref: "delivery:d1@1".to_owned(),
            artifact_ref: artifact_ref.to_owned(),
            name: format!("{artifact_ref}.txt"),
            path: format!("reports/{artifact_ref}.txt"),
            media: if raw_bytes > 0 {
                "text/plain".to_owned()
            } else {
                "application/octet-stream".to_owned()
            },
            priority: LoadPriority::Interactive,
            byte_len,
            sha256: Some("deadbeef".to_owned()),
            verified: true,
            probe: None,
            raw_text: (raw_bytes > 0).then(|| Arc::<str>::from("x".repeat(raw_bytes))),
            raw_text_lines: if raw_bytes > 0 {
                vec![(0, raw_bytes)]
            } else {
                Vec::new()
            },
            outcome: None,
            error: None,
            oversize: false,
        };

        let three_mib = 3 * 1024 * 1024;
        let four_mib = 4 * 1024 * 1024;

        // Two 3 MiB entries fit inside the 8 MiB budget and 16-entry cap.
        reader.insert_lru(
            "asset:b1".to_owned(),
            make_sized("asset:b1", three_mib, three_mib as u64),
        );
        reader.insert_lru(
            "asset:b2".to_owned(),
            make_sized("asset:b2", three_mib, three_mib as u64),
        );
        assert_eq!(reader.cache.len(), 2);
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        // Touch `b1` so `b2` becomes LRU; inserting a third 3 MiB entry evicts `b2` to stay <= 8 MiB.
        assert!(reader.touch_lru("asset:b1"));
        reader.insert_lru(
            "asset:b3".to_owned(),
            make_sized("asset:b3", three_mib, three_mib as u64),
        );
        assert_eq!(reader.cache.len(), 2);
        assert!(reader.has_cached("asset:b1"));
        assert!(!reader.has_cached("asset:b2"));
        assert!(reader.has_cached("asset:b3"));
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        // Inserting a 4 MiB binary entry evicts LRU (`b1`), keeping `b3` (3 MiB) + `bin1` (4 MiB) <= 8 MiB.
        reader.insert_lru(
            "asset:bin1".to_owned(),
            make_sized("asset:bin1", 0, four_mib as u64),
        );
        assert_eq!(reader.cache.len(), 2);
        assert!(!reader.has_cached("asset:b1"));
        assert!(reader.has_cached("asset:b3"));
        assert!(reader.has_cached("asset:bin1"));
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        // A single active entry larger than 8 MiB evicts prior entries but stays cached so viewing works.
        let ten_mib = 10 * 1024 * 1024;
        reader.insert_lru(
            "asset:huge".to_owned(),
            make_sized("asset:huge", 0, ten_mib as u64),
        );
        assert_eq!(reader.cache.len(), 1);
        assert!(reader.has_cached("asset:huge"));

        // Inserting a normal entry next evicts the > 8 MiB entry and restores compliance with the budget.
        reader.insert_lru("asset:small".to_owned(), make_sized("asset:small", 1024, 1024));
        assert_eq!(reader.cache.len(), 1);
        assert!(!reader.has_cached("asset:huge"));
        assert!(reader.has_cached("asset:small"));
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        reader.evict_lru("asset:small");
        assert!(reader.cache.is_empty());
        assert_eq!(reader.cache_bytes, 0);
    }

    #[test]
    fn prefetch_deduplicates_cached_and_in_flight_blobs() {
        let ctx = egui::Context::default();
        let mut reader =
            DeliveryReader::new(PathBuf::from("/nonexistent/delivery-reader-prefetch-test"));

        let cached_art = sample_artifact("asset:report-cached", "report.md", "text/markdown", 128);
        let log_art = sample_artifact("asset:run-log", "run.log", "text/plain", 64);
        let interactive_art =
            sample_artifact("asset:interactive", "analysis.md", "text/markdown", 256);
        let fresh_art = sample_artifact("asset:fresh", "summary.md", "text/markdown", 512);

        // Already-cached blobs must never be re-enqueued for prefetch.
        reader.insert_lru(
            cached_art.reference.clone(),
            sample_prepared(&cached_art.reference),
        );
        assert!(!reader.enqueue_prefetch("delivery:d1@1", &cached_art, &ctx));
        assert!(reader.in_flight_prefetch.is_empty());

        // `prefetch(&delivery)` resolves the report-first primary artifact (`report.md`)
        // and skips enqueueing when that primary blob is already cached.
        let cached_delivery =
            sample_delivery("delivery:d1@1", vec![log_art, cached_art.clone()]);
        reader.prefetch(&cached_delivery, &ctx);
        assert!(reader.in_flight_prefetch.is_empty());

        // 0-attachment deliveries are a clean no-op.
        let empty_delivery = sample_delivery("delivery:empty@1", Vec::new());
        reader.prefetch(&empty_delivery, &ctx);
        assert!(reader.in_flight_prefetch.is_empty());

        // Blobs currently loading interactively must not spawn redundant prefetches.
        reader.in_flight_interactive = Some(interactive_art.reference.clone());
        assert!(!reader.enqueue_prefetch("delivery:d2@1", &interactive_art, &ctx));
        assert!(!reader
            .in_flight_prefetch
            .contains_key(&interactive_art.reference));

        // First prefetch for an uncached, non-in-flight blob succeeds and records it in-flight;
        // an immediate duplicate prefetch for the same blob is deduplicated.
        assert!(reader.enqueue_prefetch("delivery:d3@1", &fresh_art, &ctx));
        assert!(reader.in_flight_prefetch.contains_key(&fresh_art.reference));
        assert!(!reader.enqueue_prefetch("delivery:d3@1", &fresh_art, &ctx));

        // Once the in-flight prefetch TTL expires, the stale marker is pruned and re-enqueueing works.
        if let Some(expired) =
            Instant::now().checked_sub(PREFETCH_IN_FLIGHT_TTL + Duration::from_secs(1))
        {
            reader
                .in_flight_prefetch
                .insert(fresh_art.reference.clone(), expired);
            assert!(reader.enqueue_prefetch("delivery:d3@1", &fresh_art, &ctx));
        }

        reader.shutdown();
        assert!(reader.in_flight_interactive.is_none());
        assert!(reader.in_flight_prefetch.is_empty());
    }

    #[test]
    fn delivery_stepping_boundaries_and_open_close_state_reset() {
        let ctx = egui::Context::default();
        let d0 = sample_delivery("delivery:d0@1", Vec::new());
        let d1 = sample_delivery(
            "delivery:d1@1",
            vec![
                sample_artifact("asset:log", "build.log", "text/plain", 512),
                sample_artifact("asset:report", "final_report.md", "text/markdown", 256),
            ],
        );
        let d2 = sample_delivery(
            "delivery:d2@1",
            vec![sample_artifact(
                "asset:summary",
                "summary.md",
                "text/markdown",
                128,
            )],
        );

        // Empty and single-delivery lists clamp both ends.
        assert_eq!(neighbor_delivery_refs(&[], "delivery:d0@1"), (None, None, None));
        assert_eq!(
            neighbor_delivery_refs(&[&d0], "delivery:d0@1"),
            (Some(0), None, None)
        );

        let list = [&d0, &d1, &d2];
        // Lower boundary clamps `prev`.
        assert_eq!(
            neighbor_delivery_refs(&list, "delivery:d0@1"),
            (Some(0), None, Some("delivery:d1@1".to_owned()))
        );
        // Middle entry exposes both `prev` and `next`.
        assert_eq!(
            neighbor_delivery_refs(&list, "delivery:d1@1"),
            (
                Some(1),
                Some("delivery:d0@1".to_owned()),
                Some("delivery:d2@1".to_owned())
            )
        );
        // Upper boundary clamps `next`.
        assert_eq!(
            neighbor_delivery_refs(&list, "delivery:d2@1"),
            (Some(2), Some("delivery:d1@1".to_owned()), None)
        );
        // Unknown reference resolves to none.
        assert_eq!(
            neighbor_delivery_refs(&list, "delivery:missing@1"),
            (None, None, None)
        );

        // Open selects the report-first primary artifact (`final_report.md` at index 1).
        let mut reader = DeliveryReader::new(PathBuf::new());
        assert!(!reader.is_open());
        assert_eq!(reader.active_delivery_ref(), None);

        reader.open(&d1, None, &ctx);
        assert!(reader.is_open());
        assert_eq!(reader.active_delivery_ref(), Some("delivery:d1@1"));
        assert_eq!(reader.selected_artifact_idx, 1);
        assert!(!reader.raw_mode);

        // Dirty per-delivery UI state is preserved when selecting another tab on the same delivery,
        // while `raw_mode` resets to rendered mode.
        reader.raw_mode = true;
        reader.return_note_open = true;
        reader.return_just_opened = true;
        reader.return_note = "Clarify verification methodology".to_owned();
        reader.summary_expanded = true;

        reader.open(&d1, Some("asset:log"), &ctx);
        assert_eq!(reader.selected_artifact_idx, 0);
        assert!(!reader.raw_mode);
        assert!(reader.return_note_open);
        assert_eq!(reader.return_note, "Clarify verification methodology");
        assert!(reader.summary_expanded);

        // Stepping to the next delivery resets per-delivery return note & summary state.
        let (_, _, next_ref) = neighbor_delivery_refs(&list, "delivery:d1@1");
        assert_eq!(next_ref.as_deref(), Some("delivery:d2@1"));
        reader.open(&d2, None, &ctx);
        assert_eq!(reader.active_delivery_ref(), Some("delivery:d2@1"));
        assert_eq!(reader.selected_artifact_idx, 0);
        assert!(!reader.return_note_open);
        assert!(reader.return_note.is_empty());
        assert!(!reader.summary_expanded);
        assert!(!reader.raw_mode);

        // Closing resets open flag, active ref, and return-note modal toggles.
        reader.return_note_open = true;
        reader.return_just_opened = true;
        reader.close();
        assert!(!reader.is_open());
        assert_eq!(reader.active_delivery_ref(), None);
        assert!(!reader.return_note_open);
        assert!(!reader.return_just_opened);

        // Switching workspace root clears cached entries and in-flight tracking.
        reader.insert_lru("asset:summary".to_owned(), sample_prepared("asset:summary"));
        reader.in_flight_interactive = Some("asset:summary".to_owned());
        reader
            .in_flight_prefetch
            .insert("asset:other".to_owned(), Instant::now());
        reader.set_root(PathBuf::from("/tmp/delivery-reader-other-root"));
        assert_eq!(
            reader.worker.root(),
            Path::new("/tmp/delivery-reader-other-root")
        );
        assert!(reader.cache.is_empty());
        assert!(reader.in_flight_interactive.is_none());
        assert!(reader.in_flight_prefetch.is_empty());
    }

    #[test]
    fn show_does_not_steal_escape_from_stage_shell() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);

        let d0 = sample_delivery("delivery:d0@1", Vec::new());
        let mut reader = DeliveryReader::new(PathBuf::new());
        reader.open(&d0, None, &ctx);

        let base_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            time: Some(1.0),
            predicted_dt: 0.0,
            ..Default::default()
        };

        // Warm-up pass to settle layout.
        let _ = ctx.run(base_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = reader.show(
                    ctx,
                    ui,
                    &d0,
                    &[&d0],
                    "Ada",
                    Color32::from_rgb(80, 140, 220),
                    true,
                );
            });
        });

        // Single pass with Escape pressed: `DeliveryReader::show` must leave Escape unconsumed
        // for `stage_shell`'s unified modal/blur ladder.
        let mut esc_input = base_input();
        esc_input.time = Some(1.5);
        esc_input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });

        let mut action = DeliveryReaderAction::None;
        let mut escape_preserved = false;
        ctx.begin_pass(esc_input);
        egui::CentralPanel::default().show(&ctx, |ui| {
            action = reader.show(
                &ctx,
                ui,
                &d0,
                &[&d0],
                "Ada",
                Color32::from_rgb(80, 140, 220),
                true,
            );
            escape_preserved = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        });
        let _ = ctx.end_pass();

        assert_eq!(action, DeliveryReaderAction::None);
        assert!(reader.is_open());
        assert!(escape_preserved);
    }

    #[test]
    fn worker_disconnect_and_send_failure_exit_loading_into_recoverable_error() {
        let ctx = egui::Context::default();
        let art = sample_artifact("asset:report", "report.md", "text/markdown", 256);
        let delivery = sample_delivery("delivery:d1@1", vec![art.clone()]);

        // 1. Disconnected receiver during `drain()` clears in-flight state and caches an error card
        //    so the viewport exits the loading spinner instead of spinning forever.
        let mut reader =
            DeliveryReader::new(PathBuf::from("/nonexistent/delivery-reader-disconnect-test"));
        reader.delivery_ref = Some(delivery.reference.clone());
        reader.in_flight_interactive = Some(art.reference.clone());
        reader
            .in_flight_prefetch
            .insert("asset:sibling".to_owned(), Instant::now());
        reader.worker.inject_disconnected_for_test();

        reader.drain();
        assert!(reader.in_flight_interactive.is_none());
        assert!(reader.in_flight_prefetch.is_empty());
        let cached = reader
            .cache
            .iter()
            .find(|(k, _)| k == &art.reference)
            .map(|(_, v)| v)
            .expect("disconnect should record recoverable error entry");
        assert!(cached.outcome.is_none());
        assert!(cached.raw_text.is_none());
        assert!(cached.error.is_some());

        // 2. Failed send during `enqueue_interactive()` immediately transitions into an error card
        //    without leaving `in_flight_interactive` stuck or re-triggering an infinite spinner.
        reader.evict_lru(&art.reference);
        reader.worker.inject_disconnected_for_test();
        reader.enqueue_interactive(&delivery.reference, &art, &ctx);
        assert!(reader.in_flight_interactive.is_none());
        let send_err = reader
            .cache
            .iter()
            .find(|(k, _)| k == &art.reference)
            .map(|(_, v)| v)
            .expect("send failure should record recoverable error entry");
        assert!(send_err.outcome.is_none());
        assert!(send_err.raw_text.is_none());
        assert!(send_err.error.is_some());
    }

    #[test]
    fn multi_attachment_package_primary_tab_scrolls_once_and_fits_lru() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);

        let mut artifacts: Vec<DeliveryArtifact> = (0..8)
            .map(|i| {
                sample_artifact(
                    &format!("asset:data_{i}"),
                    &format!("dataset_{i}.csv"),
                    "text/csv",
                    1024,
                )
            })
            .collect();
        artifacts.push(sample_artifact(
            "asset:shortlist",
            "unpublished_accomplishments_shortlist.md",
            "text/markdown",
            4096,
        ));
        artifacts.push(sample_artifact(
            "asset:appendix",
            "appendix_notes.txt",
            "text/plain",
            512,
        ));
        assert_eq!(artifacts.len(), 10);

        let delivery = sample_delivery("delivery:d10@1", artifacts.clone());
        let mut reader = DeliveryReader::new(PathBuf::new());

        // All 10 small attachments fit comfortably inside the 16-slot LRU cache without eviction.
        for art in &artifacts {
            reader.insert_lru(art.reference.clone(), sample_prepared(&art.reference));
        }
        assert_eq!(reader.cache.len(), 10);
        for art in &artifacts {
            assert!(reader.has_cached(&art.reference));
        }

        // Opening selects the primary markdown report at index 8 and arms one-shot auto-scroll.
        reader.open(&delivery, None, &ctx);
        assert_eq!(reader.selected_artifact_idx, 8);
        assert!(reader.scroll_selected_tab_into_view);

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 720.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = reader.show(
                    ctx,
                    ui,
                    &delivery,
                    &[&delivery],
                    "Ada",
                    Color32::from_rgb(80, 140, 220),
                    true,
                );
            });
        });

        // One-shot scroll clears itself after the selected tab is painted (strict 0.0 Hz idle).
        assert!(!reader.scroll_selected_tab_into_view);
    }

    #[test]
    fn prefetch_arrival_never_evicts_active_attachment() {
        let ctx = egui::Context::default();
        let mut reader = DeliveryReader::new(PathBuf::new());

        let make_sized =
            |artifact_ref: &str, byte_len: u64, priority: LoadPriority| PreparedAttachment {
                delivery_ref: "delivery:d1@1".to_owned(),
                artifact_ref: artifact_ref.to_owned(),
                name: format!("{artifact_ref}.bin"),
                path: format!("reports/{artifact_ref}.bin"),
                media: "application/octet-stream".to_owned(),
                priority,
                byte_len,
                sha256: Some("deadbeef".to_owned()),
                verified: true,
                probe: None,
                raw_text: None,
                raw_text_lines: Vec::new(),
                outcome: None,
                error: None,
                oversize: false,
            };

        let five_mib = 5 * 1024 * 1024;
        let two_mib = 2 * 1024 * 1024;
        let four_mib = 4 * 1024 * 1024;
        let two_half_mib = 5 * 512 * 1024;
        let ten_mib = 10 * 1024 * 1024;

        let active_art = sample_artifact("asset:active", "report.bin", "application/octet-stream", five_mib);
        let old_sib_art = sample_artifact("asset:old_sib", "old.bin", "application/octet-stream", two_mib);
        let big_sib_art = sample_artifact("asset:big_sib", "big.bin", "application/octet-stream", four_mib);
        let fit_sib_art = sample_artifact("asset:fit_sib", "fit.bin", "application/octet-stream", two_half_mib);
        let huge_art = sample_artifact("asset:huge", "huge.bin", "application/octet-stream", ten_mib);
        let delivery = sample_delivery(
            "delivery:d1@1",
            vec![
                active_art.clone(),
                old_sib_art.clone(),
                big_sib_art,
                fit_sib_art,
                huge_art,
            ],
        );

        // Cache active (5 MiB) first, open on it, then insert a non-active sibling (2 MiB) so
        // `asset:active` sits at the front (oldest LRU slot) of the queue.
        reader.insert_lru(
            active_art.reference.clone(),
            make_sized(&active_art.reference, five_mib, LoadPriority::Interactive),
        );
        reader.open(&delivery, Some(&active_art.reference), &ctx);
        assert_eq!(reader.active_artifact_ref(), Some("asset:active"));
        reader.insert_lru(
            old_sib_art.reference.clone(),
            make_sized(&old_sib_art.reference, two_mib, LoadPriority::Prefetch),
        );
        assert_eq!(
            reader.cache.front().map(|(k, _)| k.as_str()),
            Some("asset:active")
        );

        let tx = reader.worker.inject_channel_for_test();

        // 1. Oversized sibling prefetch (4 MiB; 5 + 4 = 9 MiB > 8 MiB) must be skipped cleanly
        //    without evicting the active attachment or needlessly trashing other cached siblings.
        tx.send(make_sized("asset:big_sib", four_mib, LoadPriority::Prefetch))
            .expect("send oversized prefetch");
        reader.drain();
        assert!(reader.has_cached("asset:active"));
        assert!(reader.has_cached("asset:old_sib"));
        assert!(!reader.has_cached("asset:big_sib"));
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        // 2. Sibling prefetch (2.5 MiB) that fits alongside active (5 + 2.5 = 7.5 MiB <= 8 MiB)
        //    must evict only the non-active entry (`asset:old_sib`) even though `asset:active`
        //    is at the oldest LRU slot.
        tx.send(make_sized("asset:fit_sib", two_half_mib, LoadPriority::Prefetch))
            .expect("send fitting prefetch");
        reader.drain();
        assert!(reader.has_cached("asset:active"));
        assert!(!reader.has_cached("asset:old_sib"));
        assert!(reader.has_cached("asset:fit_sib"));
        assert!(reader.cache_bytes <= LRU_CACHE_MAX_BYTES);

        // 3. Even when the active attachment itself exceeds 8 MiB (10 MiB), a small background
        //    prefetch arrival must skip cleanly and NEVER evict the active attachment.
        reader.open(&delivery, Some("asset:huge"), &ctx);
        assert_eq!(reader.active_artifact_ref(), Some("asset:huge"));
        tx.send(make_sized("asset:huge", ten_mib, LoadPriority::Interactive))
            .expect("send huge active");
        reader.drain();
        assert!(reader.has_cached("asset:huge"));
        assert_eq!(reader.cache.len(), 1);

        tx.send(make_sized("asset:tiny_sib", 1024, LoadPriority::Prefetch))
            .expect("send small prefetch");
        reader.drain();
        assert!(reader.has_cached("asset:huge"));
        assert!(!reader.has_cached("asset:tiny_sib"));
        assert_eq!(reader.cache.len(), 1);
    }

    #[test]
    fn close_cancels_in_flight_worker_and_virtualized_raw_viewport_renders_large_file() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);

        let mut reader = DeliveryReader::new(PathBuf::new());
        let cancel_flag = reader.worker.arm_active_cancel_for_test();
        let before_gen = reader.worker.interactive_gen_for_test();
        reader.open = true;
        reader.delivery_ref = Some("delivery:d1@1".to_owned());
        reader.in_flight_interactive = Some("asset:slow".to_owned());
        reader
            .in_flight_prefetch
            .insert("asset:sib".to_owned(), Instant::now());

        reader.close();
        assert!(!reader.is_open());
        assert!(reader.in_flight_interactive.is_none());
        assert!(reader.in_flight_prefetch.is_empty());
        assert!(cancel_flag.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            reader.worker.interactive_gen_for_test(),
            before_gen.wrapping_add(1)
        );

        // Render a 5,000-line raw text payload through the virtualized `show_rows` viewport.
        use std::fmt::Write;
        let mut big = String::with_capacity(5_000 * 34);
        for i in 0..5_000 {
            let _ = writeln!(big, "line {i:05}: deterministic payload");
        }
        let ranges = worker::index_raw_text_lines(&big);
        assert_eq!(ranges.len(), 5_000);
        let p = theme::Palette::new(true);
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                paint_raw_text_viewport(
                    ui,
                    &p,
                    "asset:big-raw",
                    &big,
                    &ranges,
                    egui::vec2(6.0, 4.0),
                );
            });
        });
    }
}
