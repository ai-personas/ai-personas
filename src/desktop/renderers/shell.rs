//! Canvas-first multi-view viewer shell widget: slim 32px single-row header bar
//! with capped 3-pill view switcher (+ overflow menu), compact amber diagnostics
//! popover, docked File Info & Provenance trigger on the right side of the chrome
//! bar (never covering bottom-right canvas content), and floating top-right Ctrl+F
//! find overlay (0px vertical reserve) so rendered content fills 100% of the canvas
//! below the header.
//!
//! Any desktop surface (Artifacts sheet, File Desk, Delivery Desk, Focus Drawer
//! quick-peek, File History) can embed `ViewerShell` directly.

use super::{
    chrome_kit, plugins, FormatPresentation, ProbeConfidence, RenderInput, RenderOutcome,
    RenderProfile, RendererOffer, RendererRegistry, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, fmt, theme};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

const COPIED_FEEDBACK_SECS: f64 = 1.8;
const FOOTER_RESERVE_PX: f32 = 0.0;
const MAX_VISIBLE_SWITCHER_PILLS: usize = 3;
const NARROW_SWITCHER_THRESHOLD_PX: f32 = 420.0;
const INFO_SUMMARY_MIN_HEADER_W: f32 = 640.0;
const FIND_OVERLAY_W: f32 = 290.0;
const FIND_OVERLAY_H: f32 = 32.0;
const INFO_PILL_H: f32 = 22.0;

/// Shared 4-zone canvas HUD safe-zone contract published by `ViewerShell` while
/// rendering its active view body so canvas-first viewers never collide with the
/// floating top-right Find overlay or the bottom-right File Info micro-pill.
#[derive(Clone, Copy, Debug, Default)]
pub struct HudSafeZones {
    /// Vertical top-right inset reserved for ViewerShell's floating Find overlay (0 when closed).
    pub top_right_inset: f32,
    /// Horizontal width reserved at bottom-right for ViewerShell's floating Info micro-pill.
    pub bottom_right_width: f32,
    /// Vertical height reserved at bottom-right for ViewerShell's floating Info micro-pill.
    pub bottom_right_height: f32,
}

const HUD_SAFE_ZONES_KEY: &str = "personas-viewer-shell-hud-safe-zones";
const SHELL_TRUNCATION_BANNER_KEY: &str = "personas-viewer-shell-truncation-banner";

pub fn hud_safe_zones(ctx: &egui::Context) -> HudSafeZones {
    ctx.data(|d| d.get_temp::<HudSafeZones>(egui::Id::new(HUD_SAFE_ZONES_KEY)))
        .unwrap_or_default()
}

pub(crate) fn set_hud_safe_zones(ctx: &egui::Context, zones: HudSafeZones) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(HUD_SAFE_ZONES_KEY), zones));
}

pub(crate) fn shell_truncation_banner_active(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::new(SHELL_TRUNCATION_BANNER_KEY)))
        .unwrap_or(false)
}

fn set_shell_truncation_banner_active(ctx: &egui::Context, active: bool) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(SHELL_TRUNCATION_BANNER_KEY), active));
}

struct PendingRenderJob {
    label: String,
    target_id: String,
    offers: Vec<RendererOffer>,
    rx: mpsc::Receiver<Result<RenderOutcome, String>>,
    cancel: Arc<AtomicBool>,
    started_at: Instant,
}

impl Drop for PendingRenderJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShellChrome {
    #[default]
    Standard,
    BodyOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvenanceBadge {
    pub sha256: String,
    pub verified: bool,
    pub label: Option<String>,
}

impl ProvenanceBadge {
    pub fn verified(sha256: impl Into<String>) -> Self {
        Self {
            sha256: sha256.into(),
            verified: true,
            label: None,
        }
    }

    pub fn short_hash(&self) -> &str {
        let end = self
            .sha256
            .char_indices()
            .nth(8)
            .map(|(idx, _)| idx)
            .unwrap_or(self.sha256.len());
        &self.sha256[..end]
    }
}

pub struct ViewerShell {
    registry: Arc<RendererRegistry>,
    pub input: Option<RenderInput>,
    pub outcome: Option<RenderOutcome>,
    pub error: Option<String>,
    pub profile: RenderProfile,
    pub find_open: bool,
    pub find_query: String,
    find_just_opened: bool,
    pending_find_sync: bool,
    pub wrap_enabled: bool,
    pub breadcrumbs: Vec<String>,
    pub copied_until: Option<f64>,
    pub provenance: Option<ProvenanceBadge>,
    chrome: ShellChrome,
    pending_markers: Vec<(usize, super::SectionMarkerTone)>,
    pending_scroll_section: Option<usize>,
    id_salt: egui::Id,
    defer_renderer_switch: bool,
    pending_render: Option<PendingRenderJob>,
    pill_summary_cache: Option<(u64, &'static str, u64, String, Arc<egui::Galley>)>,
}

impl Default for ViewerShell {
    fn default() -> Self {
        Self::with_registry(RendererRegistry::standard())
    }
}

impl ViewerShell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_registry(registry: Arc<RendererRegistry>) -> Self {
        Self {
            registry,
            input: None,
            outcome: None,
            error: None,
            profile: RenderProfile::FullDesk,
            find_open: false,
            find_query: String::new(),
            find_just_opened: false,
            pending_find_sync: false,
            wrap_enabled: false,
            breadcrumbs: Vec::new(),
            copied_until: None,
            provenance: None,
            chrome: ShellChrome::Standard,
            pending_markers: Vec::new(),
            pending_scroll_section: None,
            id_salt: egui::Id::new("viewer-shell"),
            defer_renderer_switch: false,
            pending_render: None,
            pill_summary_cache: None,
        }
    }

    pub fn with_chrome(mut self, chrome: ShellChrome) -> Self {
        self.chrome = chrome;
        self
    }

    pub fn set_section_markers(&mut self, markers: &[(usize, super::SectionMarkerTone)]) {
        self.pending_markers = markers.to_vec();
        if let Some(outcome) = self.outcome.as_mut() {
            outcome.view.set_section_markers(&self.pending_markers);
        }
    }

    pub fn scroll_to_section(&mut self, ordinal: usize) {
        if let Some(outcome) = self.outcome.as_mut() {
            outcome.view.scroll_to_section(ordinal);
            self.pending_scroll_section = None;
        } else {
            self.pending_scroll_section = Some(ordinal);
        }
    }

    pub fn with_id_salt(mut self, salt: impl std::hash::Hash) -> Self {
        self.id_salt = egui::Id::new(salt);
        self
    }

    pub fn with_deferred_switch(mut self, defer: bool) -> Self {
        self.defer_renderer_switch = defer;
        self
    }

    pub fn set_provenance(&mut self, provenance: Option<ProvenanceBadge>) {
        self.provenance = provenance;
    }

    pub(crate) fn open_find(&mut self) {
        self.find_open = true;
        self.find_just_opened = true;
    }

    pub fn clear(&mut self) {
        self.cancel_pending_render();
        self.input = None;
        self.outcome = None;
        self.error = None;
        self.find_open = false;
        self.find_query.clear();
        self.find_just_opened = false;
        self.pending_find_sync = false;
        self.wrap_enabled = false;
        self.breadcrumbs.clear();
        self.copied_until = None;
        self.provenance = None;
        self.pending_markers.clear();
        self.pending_scroll_section = None;
        self.pill_summary_cache = None;
    }

    fn cancel_pending_render(&mut self) {
        if let Some(job) = self.pending_render.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn spawn_async_render(
        &mut self,
        input: RenderInput,
        target_id: String,
        target_label: String,
        offers: Vec<RendererOffer>,
        profile: RenderProfile,
    ) {
        self.cancel_pending_render();
        let registry = Arc::clone(&self.registry);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let preferred = target_id.clone();
        let (tx, rx) = mpsc::channel();

        let _ = std::thread::Builder::new()
            .name("viewer-plugin-worker".into())
            .spawn(move || {
                let result = plugins::with_active_cancel(worker_cancel, || {
                    registry.render_with_fallback(&input, Some(&preferred), profile)
                });
                let _ = tx.send(result);
            });

        self.pending_render = Some(PendingRenderJob {
            label: target_label,
            target_id,
            offers,
            rx,
            cancel,
            started_at: Instant::now(),
        });
    }

    fn render_sync_non_external(
        &self,
        input: &RenderInput,
        preferred_id: Option<&str>,
        offers: &[RendererOffer],
        profile: RenderProfile,
    ) -> Result<RenderOutcome, String> {
        let mut order: Vec<usize> = Vec::with_capacity(offers.len());
        if let Some(pref) = preferred_id {
            if let Some(idx) = offers.iter().position(|o| o.id == pref) {
                order.push(idx);
            }
        }
        for idx in 0..offers.len() {
            if !order.contains(&idx) {
                order.push(idx);
            }
        }
        let mut errors: Vec<String> = Vec::new();
        for idx in order {
            let id = offers[idx].id.as_str();
            if self.registry.is_external_renderer(id) {
                continue;
            }
            match self
                .registry
                .render_by_id_hosted(id, input, profile.hosted_chrome())
            {
                Ok(view) => {
                    let fallback_note = if errors.is_empty() {
                        None
                    } else {
                        Some(errors.join(" · "))
                    };
                    return Ok(RenderOutcome {
                        active_id: offers[idx].id.clone(),
                        view,
                        offers: offers.to_vec(),
                        fallback_note,
                    });
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", offers[idx].label));
                }
            }
        }
        Err(if errors.is_empty() {
            format!("No built-in renderer matches `{}`.", input.probe.format_id)
        } else {
            errors.join(" · ")
        })
    }

    /// Open a new `RenderInput` and cache it so switching renderers is instantaneous.
    /// External subprocess plugins run asynchronously on a background worker thread
    /// and never block the UI thread.
    pub fn open_input(
        &mut self,
        input: RenderInput,
        preferred_id: Option<&str>,
        profile: RenderProfile,
    ) {
        self.cancel_pending_render();
        self.profile = profile;
        self.find_open = false;
        self.find_query.clear();
        self.find_just_opened = false;
        self.pending_find_sync = false;
        self.wrap_enabled = false;
        self.copied_until = None;
        self.pending_markers.clear();
        self.pending_scroll_section = None;

        let offers = self.registry.match_all(&input.probe, profile);
        let chosen = preferred_id
            .and_then(|pref| offers.iter().find(|o| o.id == pref))
            .or_else(|| offers.first())
            .cloned();

        if let Some(first) = chosen {
            if self.registry.is_external_renderer(&first.id) {
                self.outcome = None;
                self.error = None;
                let worker_input = input.clone();
                self.input = Some(input);
                self.spawn_async_render(worker_input, first.id, first.label, offers, profile);
                return;
            }
        }

        match self.render_sync_non_external(&input, preferred_id, &offers, profile) {
            Ok(outcome) => {
                self.outcome = Some(outcome);
                self.error = None;
            }
            Err(err) => {
                if let Some(ext_offer) = offers
                    .iter()
                    .find(|o| self.registry.is_external_renderer(&o.id))
                    .cloned()
                {
                    self.outcome = None;
                    self.error = None;
                    let worker_input = input.clone();
                    self.input = Some(input);
                    self.spawn_async_render(
                        worker_input,
                        ext_offer.id,
                        ext_offer.label,
                        offers,
                        profile,
                    );
                    return;
                }
                self.outcome = None;
                self.error = Some(err);
            }
        }
        self.input = Some(input);
    }

    /// Install a pre-rendered `RenderOutcome` prepared off the UI thread in O(1)
    /// without running any synchronous parser or renderer.
    pub fn open_prepared(
        &mut self,
        input: RenderInput,
        rendered: Result<RenderOutcome, String>,
        profile: RenderProfile,
    ) {
        self.cancel_pending_render();
        self.profile = profile;
        self.find_open = false;
        self.find_query.clear();
        self.find_just_opened = false;
        self.pending_find_sync = false;
        self.wrap_enabled = false;
        self.copied_until = None;
        self.pending_markers.clear();
        self.pending_scroll_section = None;

        match rendered {
            Ok(outcome) => {
                self.outcome = Some(outcome);
                self.error = None;
            }
            Err(err) => {
                self.outcome = None;
                self.error = Some(err);
            }
        }
        self.input = Some(input);
    }

    /// Extract the currently installed prepared view and provenance for LRU caching
    /// without dropping the rendered view.
    pub fn take_prepared(
        &mut self,
    ) -> Option<(RenderInput, RenderOutcome, Option<ProvenanceBadge>)> {
        self.cancel_pending_render();
        if self.input.is_none() || self.outcome.is_none() {
            return None;
        }
        let input = self.input.take()?;
        let outcome = self.outcome.take()?;
        let provenance = self.provenance.take();
        self.error = None;
        self.find_open = false;
        self.find_query.clear();
        self.find_just_opened = false;
        self.pending_find_sync = false;
        self.wrap_enabled = false;
        self.breadcrumbs.clear();
        self.copied_until = None;
        self.pending_markers.clear();
        self.pending_scroll_section = None;
        self.pill_summary_cache = None;
        Some((input, outcome, provenance))
    }

    pub fn input(&self) -> Option<&RenderInput> {
        self.input.as_ref()
    }

    /// Switch the active renderer using the cached `RenderInput`.
    /// External subprocess plugins run asynchronously on a background worker thread
    /// with cancel support and never freeze the UI thread.
    pub fn switch_renderer(&mut self, id: &str, profile: RenderProfile) {
        self.cancel_pending_render();
        self.profile = profile;
        let Some(input) = self.input.clone() else {
            return;
        };
        let offers = self.registry.match_all(&input.probe, profile);
        if self.registry.is_external_renderer(id) {
            let label = offers
                .iter()
                .find(|o| o.id == id)
                .map(|o| o.label.clone())
                .unwrap_or_else(|| id.to_owned());
            self.error = None;
            self.spawn_async_render(input, id.to_owned(), label, offers, profile);
            return;
        }
        match self.render_sync_non_external(&input, Some(id), &offers, profile) {
            Ok(mut outcome) => {
                if !self.pending_markers.is_empty() {
                    outcome.view.set_section_markers(&self.pending_markers);
                }
                if let Some(ordinal) = self.pending_scroll_section.take() {
                    outcome.view.scroll_to_section(ordinal);
                }
                self.outcome = Some(outcome);
                self.error = None;
                self.wrap_enabled = false;
                self.pending_find_sync = self.find_open && !self.find_query.is_empty();
            }
            Err(err) => {
                self.error = Some(err);
            }
        }
    }

    /// Render the canvas-first viewer shell: slim 32px header bar, 100%-height
    /// active view body, optional floating top-right Ctrl+F find overlay, and a
    /// bottom-right floating translucent info micro-pill with popover.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Vec<ShellAction> {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let mut actions: Vec<ShellAction> = Vec::new();

        // Poll any in-flight async plugin render job without blocking the UI thread.
        let poll_res = self.pending_render.as_ref().map(|job| job.rx.try_recv());
        if let Some(res) = poll_res {
            match res {
                Ok(Ok(mut outcome)) => {
                    self.pending_render = None;
                    if !self.pending_markers.is_empty() {
                        outcome.view.set_section_markers(&self.pending_markers);
                    }
                    if let Some(ordinal) = self.pending_scroll_section.take() {
                        outcome.view.scroll_to_section(ordinal);
                    }
                    self.outcome = Some(outcome);
                    self.error = None;
                    self.wrap_enabled = false;
                    self.pending_find_sync = self.find_open && !self.find_query.is_empty();
                }
                Ok(Err(err)) => {
                    self.pending_render = None;
                    self.error = Some(err);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_render = None;
                    self.error = Some("Background renderer worker exited unexpectedly.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx()
                        .request_repaint_after(design::calm_animation_interval(60));
                }
            }
        }

        let Some(input_ref) = self.input.as_ref() else {
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Select a file to inspect.")
                                .size(theme::BODY_TEXT)
                                .color(p.muted),
                        );
                    });
                });
            return actions;
        };

        // Snapshot small metadata values so we avoid borrow conflicts across closures.
        let display_name = input_ref.display_name.clone();
        let has_path = input_ref.path.is_some();
        let path_hover = input_ref
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| display_name.clone());
        let presentation: FormatPresentation = input_ref.probe.presentation;
        let probe_size = input_ref.probe.size;
        let probe_format_id = input_ref.probe.format_id.clone();
        let probe_confidence: ProbeConfidence = input_ref.probe.confidence;
        let probe_encoding = input_ref.probe.encoding;
        let probe_line_ending = input_ref.probe.line_ending;
        let probe_is_text = input_ref.probe.is_text;

        let mut caps: ViewCapabilities = self
            .outcome
            .as_ref()
            .map(|o| o.view.capabilities())
            .unwrap_or_default();
        let has_own_hud = self
            .outcome
            .as_ref()
            .is_some_and(|o| o.view.has_own_hud());

        // Sync pending find query after a renderer switch.
        if self.pending_find_sync {
            self.pending_find_sync = false;
            if self.find_open && !self.find_query.is_empty() && caps.searchable {
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome
                        .view
                        .on_command(ViewCommand::Find(self.find_query.clone()), ui.ctx());
                }
            }
        }

        // Keyboard shortcuts: Ctrl/Cmd+F to open Find, Esc to close Find when no popup is open.
        let unoccluded = ui.ctx().memory(|m| m.top_modal_layer().is_none())
            && !ui.ctx().data(|d| {
                d.get_temp::<bool>(egui::Id::new("studio_tool_sheet_occluded"))
                    .unwrap_or(false)
            });
        let allow_find_shortcut = unoccluded
            && caps.searchable
            && (matches!(self.profile, RenderProfile::FullDesk)
                || self.find_open
                || ui.ui_contains_pointer());
        if allow_find_shortcut
            && ui
                .ctx()
                .input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            self.find_open = true;
            self.find_just_opened = true;
        }
        if unoccluded
            && self.find_open
            && !egui::Popup::is_any_open(ui.ctx())
            && ui
                .ctx()
                .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.find_open = false;
            if !self.find_query.is_empty() {
                self.find_query.clear();
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome
                        .view
                        .on_command(ViewCommand::Find(String::new()), ui.ctx());
                }
            }
        }

        let now = ui.ctx().input(|i| i.time);
        let is_copied = self.copied_until.is_some_and(|until| now < until);
        if is_copied {
            ui.ctx()
                .request_repaint_after(Duration::from_millis(250));
        }

        let offers_snapshot: Vec<(String, String, String)> = if let Some(job) =
            self.pending_render.as_ref()
        {
            job.offers
                .iter()
                .map(|offer| (offer.id.clone(), offer.label.clone(), offer.description.clone()))
                .collect()
        } else {
            self.outcome
                .as_ref()
                .map(|o| {
                    o.offers
                        .iter()
                        .map(|offer| (offer.id.clone(), offer.label.clone(), offer.description.clone()))
                        .collect()
                })
                .unwrap_or_default()
        };
        let active_id = self
            .pending_render
            .as_ref()
            .map(|j| j.target_id.clone())
            .or_else(|| self.outcome.as_ref().map(|o| o.active_id.clone()))
            .unwrap_or_default();
        let fallback_note = self
            .outcome
            .as_ref()
            .and_then(|o| o.fallback_note.clone());

        // Eliminate vertical inter-widget gap between the 32px header and the full-bleed view body.
        let saved_spacing = ui.spacing().item_spacing;
        ui.spacing_mut().item_spacing.y = 0.0_f32;

        // 1. Slim 32px single-row header bar
        let mut switch_to: Option<String> = None;
        let mut clicked_crumb: Option<String> = None;
        let mut toggled_find = false;
        let mut toggled_wrap = false;
        let mut clicked_reset_zoom = false;
        let mut clicked_copy = false;
        let mut copy_diag_note: Option<String> = None;
        let mut copy_provenance_sha: Option<String> = None;

        let diag_popup_id = self.id_salt.with("diag-popover");
        let overflow_popup_id = self.id_salt.with("view-overflow-popover");
        let info_popup_id = self.id_salt.with("file-info-popover");

        let cached_pill: Option<(String, Arc<egui::Galley>)> =
            if self.chrome == ShellChrome::Standard {
                let galley_epoch = theme::galley_epoch(ui.ctx());
                let cache_hit = self.pill_summary_cache.as_ref().is_some_and(
                    |(sz, enc, ep, _, _)| {
                        *sz == probe_size && *enc == probe_encoding && *ep == galley_epoch
                    },
                );
                if !cache_hit {
                    let summary = format!("{} · {}", format_byte_size(probe_size), probe_encoding);
                    let galley = ui.painter().layout_no_wrap(
                        summary.clone(),
                        egui::FontId::monospace(10.5_f32),
                        Color32::PLACEHOLDER,
                    );
                    self.pill_summary_cache =
                        Some((probe_size, probe_encoding, galley_epoch, summary, galley));
                }
                self.pill_summary_cache
                    .as_ref()
                    .map(|(_, _, _, s, g)| (s.clone(), Arc::clone(g)))
            } else {
                None
            };

        if self.chrome == ShellChrome::Standard {
            let header_avail_w = ui.available_width();
            let narrow_switcher = header_avail_w < NARROW_SWITCHER_THRESHOLD_PX;
            let show_info_summary = header_avail_w >= INFO_SUMMARY_MIN_HEADER_W;
            let has_prov = self.provenance.is_some();
            let prov_verified = self.provenance.as_ref().is_some_and(|pr| pr.verified);
            let info_popup_open = egui::Popup::is_id_open(ui.ctx(), info_popup_id);
            let header_resp = egui::Frame::new()
                .fill(p.header)
                .inner_margin(Margin::symmetric(8, 3))
                .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);

                egui::Sides::new()
                    .shrink_left()
                    .spacing(8.0_f32)
                    .height(26.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            format_pill(ui, &p, presentation);

                            // Clickable archive breadcrumbs (if any; hide on narrow panes so filename retains >= 120px)
                            if !self.breadcrumbs.is_empty() && !narrow_switcher {
                                let last_is_filename = self
                                    .breadcrumbs
                                    .last()
                                    .is_some_and(|last| last == &display_name);
                                let crumb_count = if last_is_filename {
                                    self.breadcrumbs.len().saturating_sub(1)
                                } else {
                                    self.breadcrumbs.len()
                                };
                                for (idx, crumb) in
                                    self.breadcrumbs.iter().take(crumb_count).enumerate()
                                {
                                    let btn = egui::Button::new(
                                        RichText::new(crumb)
                                            .size(12.0_f32)
                                            .color(p.ink_on(p.muted, p.header)),
                                    )
                                    .frame(false)
                                    .wrap_mode(egui::TextWrapMode::Extend);
                                    if ui
                                        .add(btn)
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!("Open {crumb}"))
                                        .clicked()
                                    {
                                        let target = if idx == 0 {
                                            crumb.clone()
                                        } else {
                                            self.breadcrumbs[..=idx].join("/")
                                        };
                                        clicked_crumb = Some(target);
                                    }
                                    ui.label(RichText::new("/").size(12.0_f32).color(p.muted));
                                }
                            }

                            // Truncating filename (hover shows full path; keeps >= 120px on narrow panes)
                            ui.add(
                                egui::Label::new(
                                    design::semibold(&display_name, 13.0_f32).color(p.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&path_hover);
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            // Added right-to-left inside Sides right closure -> visual left-to-right:
                            // [Pill 1] [Pill 2] [Pill 3] [▾] | [!] [🔍 Find] [Wrap] [Fit] [Copy] | [5.0 KB · UTF-8 (i)]

                            let show_zoom_btn =
                                caps.zoomable && !has_own_hud && !narrow_switcher;
                            let show_wrap_btn = caps.wrappable && !narrow_switcher;
                            let has_mid_actions = caps.copyable
                                || show_zoom_btn
                                || show_wrap_btn
                                || caps.searchable
                                || fallback_note.is_some();

                            // Docked File Info & Provenance trigger (far right of chrome bar; zero canvas overlap).
                            if let Some((ref pill_summary, ref summary_galley)) = cached_pill {
                                let left_dot_w = if has_prov { 9.0_f32 } else { 0.0_f32 };
                                let btn_w = if show_info_summary {
                                    (8.0_f32 + left_dot_w + summary_galley.size().x + 21.0_f32)
                                        .ceil()
                                } else {
                                    22.0_f32
                                };
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(btn_w, INFO_PILL_H),
                                    egui::Sense::click(),
                                );
                                resp.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        true,
                                        format!("File info: {pill_summary}"),
                                    )
                                });
                                let active_bg = p
                                    .accent
                                    .gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 });
                                let bg = if info_popup_open {
                                    active_bg
                                } else if resp.hovered() {
                                    p.hover
                                } else {
                                    p.panel
                                };
                                let border_col = if info_popup_open || resp.has_focus() {
                                    p.accent.gamma_multiply(0.65_f32)
                                } else if resp.hovered() {
                                    p.muted
                                } else {
                                    p.border
                                };
                                let ink_surface = if info_popup_open {
                                    p.header.blend(active_bg)
                                } else {
                                    bg
                                };
                                let text_col = if info_popup_open {
                                    p.ink_on(p.accent, ink_surface)
                                } else {
                                    p.ink_on(p.muted, ink_surface)
                                };
                                let icon_col = if info_popup_open || resp.hovered() {
                                    p.ink_on(p.accent, ink_surface)
                                } else {
                                    p.ink_on(p.muted, ink_surface)
                                };
                                let painter = ui.painter();
                                painter.rect(
                                    rect,
                                    CornerRadius::same(5),
                                    bg,
                                    Stroke::new(0.85_f32, border_col),
                                    egui::StrokeKind::Inside,
                                );
                                let cy = rect.center().y;
                                if show_info_summary {
                                    let mut cursor_x = rect.left() + 8.0_f32;
                                    if has_prov {
                                        let dot_col = if prov_verified {
                                            p.ink_on(theme::GREEN, ink_surface)
                                        } else {
                                            p.ink_on(p.amber, ink_surface)
                                        };
                                        painter.circle_filled(
                                            egui::pos2(cursor_x + 2.5_f32, cy),
                                            2.5_f32,
                                            dot_col,
                                        );
                                        cursor_x += left_dot_w;
                                    }
                                    painter.galley(
                                        egui::pos2(
                                            cursor_x,
                                            cy - summary_galley.size().y * 0.5_f32,
                                        ),
                                        Arc::clone(summary_galley),
                                        text_col,
                                    );
                                    let icon_rect = egui::Rect::from_center_size(
                                        egui::pos2(rect.right() - 10.5_f32, cy),
                                        egui::vec2(11.0_f32, 11.0_f32),
                                    );
                                    paint_info_glyph(painter, icon_rect, icon_col);
                                } else {
                                    let icon_rect = egui::Rect::from_center_size(
                                        rect.center(),
                                        egui::vec2(11.0_f32, 11.0_f32),
                                    );
                                    paint_info_glyph(painter, icon_rect, icon_col);
                                    if has_prov {
                                        let dot_col = if prov_verified {
                                            p.ink_on(theme::GREEN, ink_surface)
                                        } else {
                                            p.ink_on(p.amber, ink_surface)
                                        };
                                        painter.circle_filled(
                                            egui::pos2(rect.right() - 3.5_f32, rect.top() + 3.5_f32),
                                            2.0_f32,
                                            dot_col,
                                        );
                                    }
                                }
                                let hover_tip = if show_info_summary {
                                    "File info, metadata & provenance".to_owned()
                                } else {
                                    format!("{pill_summary} · File info, metadata & provenance")
                                };
                                let resp = resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(hover_tip);

                                let pop_w = 340.0_f32.min(
                                    (ui.ctx().content_rect().width() - 24.0_f32).max(200.0_f32),
                                );
                                egui::Popup::from_toggle_button_response(&resp)
                                    .id(info_popup_id)
                                    .gap(4.0_f32)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .width(pop_w)
                                    .show(|ui| {
                                        ui.spacing_mut().item_spacing.y = 6.0_f32;

                                        // Compute view metadata chips lazily ONLY when the info popover is open.
                                        let view_chips = self
                                            .outcome
                                            .as_ref()
                                            .map(|o| o.view.metadata_chips())
                                            .unwrap_or_default();

                                        // Top row: format badge + format_id + confidence pill
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing =
                                                egui::vec2(6.0_f32, 4.0_f32);
                                            format_pill(ui, &p, presentation);
                                            ui.label(
                                                design::mono_bold(&probe_format_id, 12.0_f32)
                                                    .color(p.text),
                                            );
                                            let conf_fill = p.panel;
                                            let conf_ink = p.ink_on(p.muted, conf_fill);
                                            meta_chip_ui(
                                                ui,
                                                probe_confidence.short_label(),
                                                conf_fill,
                                                conf_ink,
                                                p.border,
                                                Some(probe_confidence.description()),
                                            );
                                        });

                                        ui.label(
                                            RichText::new(probe_confidence.description())
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        );

                                        // Core file properties
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.75_f32, p.hairline))
                                            .corner_radius(CornerRadius::same(6))
                                            .inner_margin(Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 3.0_f32;

                                                let size_detail = if probe_size >= 1024 {
                                                    format!(
                                                        "{} ({probe_size} B)",
                                                        format_byte_size(probe_size)
                                                    )
                                                } else {
                                                    format_byte_size(probe_size)
                                                };
                                                info_kv_row(ui, &p, "Size", &size_detail);

                                                let enc_detail = if probe_is_text
                                                    && probe_line_ending != "—"
                                                {
                                                    format!(
                                                        "{probe_encoding} · {probe_line_ending}"
                                                    )
                                                } else {
                                                    probe_encoding.to_owned()
                                                };
                                                info_kv_row(ui, &p, "Encoding", &enc_detail);

                                                if has_path {
                                                    info_kv_row(ui, &p, "Location", &path_hover);
                                                }
                                            });

                                        // All view.metadata_chips()
                                        if !view_chips.is_empty() {
                                            ui.label(
                                                design::semibold("View metadata", 11.0_f32)
                                                    .color(p.muted),
                                            );
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(5.0_f32, 4.0_f32);
                                                for chip in &view_chips {
                                                    let (fill, ink, border) = match chip.tone {
                                                        Some(tone) => {
                                                            let fill = tone.gamma_multiply(
                                                                if dark {
                                                                    0.14_f32
                                                                } else {
                                                                    0.11_f32
                                                                },
                                                            );
                                                            (
                                                                fill,
                                                                p.ink_on(
                                                                    tone,
                                                                    p.panel.blend(fill),
                                                                ),
                                                                tone.gamma_multiply(0.32_f32),
                                                            )
                                                        }
                                                        None => (
                                                            p.panel,
                                                            p.ink_on(p.muted, p.panel),
                                                            p.border,
                                                        ),
                                                    };
                                                    meta_chip_ui(
                                                        ui,
                                                        &chip.label,
                                                        fill,
                                                        ink,
                                                        border,
                                                        None,
                                                    );
                                                }
                                            });
                                        }

                                        // Converter / fallback notes (if any)
                                        if let Some(note) = &fallback_note {
                                            ui.label(
                                                design::semibold("Converter notes", 11.0_f32)
                                                    .color(p.ink(p.amber)),
                                            );
                                            egui::Frame::new()
                                                .fill(p.field)
                                                .stroke(Stroke::new(
                                                    0.75_f32,
                                                    p.amber.gamma_multiply(0.40),
                                                ))
                                                .corner_radius(CornerRadius::same(5))
                                                .inner_margin(Margin::same(6))
                                                .show(ui, |ui| {
                                                    ui.set_width(ui.available_width());
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(note)
                                                                .monospace()
                                                                .size(11.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .wrap()
                                                        .selectable(true),
                                                    );
                                                });
                                        }

                                        // Clickable SHA-256 provenance pill
                                        if let Some(prov) = &self.provenance {
                                            ui.separator();
                                            let tone = if prov.verified {
                                                theme::GREEN
                                            } else {
                                                p.amber
                                            };
                                            let fill = tone.gamma_multiply(if dark {
                                                0.16_f32
                                            } else {
                                                0.12_f32
                                            });
                                            let ink = p.ink_on(tone, p.panel.blend(fill));
                                            let status = if prov.verified {
                                                "Digest matched ✓"
                                            } else {
                                                "Digest unchecked"
                                            };
                                            let text = match &prov.label {
                                                Some(lbl) if !lbl.is_empty() => {
                                                    format!(
                                                        "{lbl} · {} · {status}",
                                                        prov.short_hash()
                                                    )
                                                }
                                                _ => format!(
                                                    "SHA-256 {} · {status}",
                                                    prov.short_hash()
                                                ),
                                            };
                                            let prov_resp = ui
                                                .add(
                                                    egui::Button::new(
                                                        design::mono_bold(text, 11.5_f32)
                                                            .color(ink),
                                                    )
                                                    .small()
                                                    .fill(fill)
                                                    .stroke(Stroke::new(
                                                        0.85_f32,
                                                        tone.gamma_multiply(0.45),
                                                    ))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!(
                                                    "SHA-256: {} (click to copy)",
                                                    prov.sha256
                                                ));
                                            if prov_resp.clicked() {
                                                copy_provenance_sha = Some(prov.sha256.clone());
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&prov.sha256)
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(p.muted),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        }
                                    });

                                if has_mid_actions {
                                    let (sep_r, _) = ui.allocate_exact_size(
                                        egui::vec2(5.0_f32, 16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(sep_r.center().x, sep_r.top() + 1.0_f32),
                                            egui::pos2(sep_r.center().x, sep_r.bottom() - 1.0_f32),
                                        ],
                                        Stroke::new(1.0_f32, p.hairline),
                                    );
                                }
                            }

                            let has_right_actions = has_mid_actions || cached_pill.is_some();

                            if caps.copyable {
                                let (label, fill, ink, stroke) = if is_copied {
                                    let fill = theme::GREEN
                                        .gamma_multiply(if dark { 0.20_f32 } else { 0.16_f32 });
                                    (
                                        "Copied ✓",
                                        fill,
                                        p.ink_on(theme::GREEN, p.header.blend(fill)),
                                        Stroke::new(0.9_f32, theme::GREEN.gamma_multiply(0.50)),
                                    )
                                } else {
                                    (
                                        "Copy",
                                        p.panel,
                                        p.ink_on(p.text, p.panel),
                                        Stroke::new(0.85_f32, p.border),
                                    )
                                };
                                let copy_rt = if is_copied {
                                    design::semibold(label, 11.5_f32).color(ink)
                                } else {
                                    design::medium(label, 11.5_f32).color(ink)
                                };
                                if ui
                                    .add(
                                        egui::Button::new(copy_rt)
                                        .small()
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Copy view contents to clipboard")
                                    .clicked()
                                {
                                    clicked_copy = true;
                                }
                            }

                            if show_zoom_btn {
                                let fill = p.panel;
                                let ink = p.ink_on(p.text, fill);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            design::medium("Fit", 11.5_f32).color(ink),
                                        )
                                        .small()
                                        .fill(fill)
                                        .stroke(Stroke::new(0.85_f32, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Reset zoom to fit")
                                    .clicked()
                                {
                                    clicked_reset_zoom = true;
                                }
                            }

                            if show_wrap_btn {
                                let fill = if self.wrap_enabled {
                                    p.accent
                                        .gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 })
                                } else {
                                    p.panel
                                };
                                let ink = if self.wrap_enabled {
                                    p.ink_on(p.accent, p.header.blend(fill))
                                } else {
                                    p.ink_on(p.text, fill)
                                };
                                let stroke = if self.wrap_enabled {
                                    Stroke::new(0.95_f32, p.accent.gamma_multiply(0.55))
                                } else {
                                    Stroke::new(0.85_f32, p.border)
                                };
                                let wrap_rt = if self.wrap_enabled {
                                    design::semibold("Wrap", 11.5_f32).color(ink)
                                } else {
                                    design::medium("Wrap", 11.5_f32).color(ink)
                                };
                                if ui
                                    .add(
                                        egui::Button::new(wrap_rt)
                                        .small()
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Toggle soft line wrapping")
                                    .clicked()
                                {
                                    toggled_wrap = true;
                                }
                            }

                            if caps.searchable {
                                if find_header_button(ui, &p, dark, self.find_open, narrow_switcher)
                                {
                                    toggled_find = true;
                                }
                            }

                            // Compact amber `!` clickable diagnostics popover button
                            if let Some(note) = &fallback_note {
                                let fill = p
                                    .amber
                                    .gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 });
                                let ink = p.ink_on(p.amber, p.header.blend(fill));
                                let diag_btn = ui
                                    .add(
                                        egui::Button::new(
                                            design::semibold("!", 12.0_f32).color(ink),
                                        )
                                        .small()
                                        .fill(fill)
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            p.amber.gamma_multiply(0.55_f32),
                                        ))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(egui::vec2(22.0_f32, 22.0_f32)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Fallback view active — click for diagnostics");
                                let pop_w = 340.0_f32.min(
                                    (ui.ctx().content_rect().width() - 24.0_f32).max(180.0_f32),
                                );
                                egui::Popup::from_toggle_button_response(&diag_btn)
                                    .id(diag_popup_id)
                                    .gap(4.0_f32)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .width(pop_w)
                                    .show(|ui| {
                                        ui.spacing_mut().item_spacing.y = 5.0_f32;
                                        ui.label(
                                            design::semibold(
                                                "Fallback view active",
                                                theme::SMALL_TEXT,
                                            )
                                            .color(p.ink(p.amber)),
                                        );
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.75_f32, p.border))
                                            .corner_radius(CornerRadius::same(5))
                                            .inner_margin(Margin::same(8))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(note)
                                                            .monospace()
                                                            .size(11.5_f32)
                                                            .color(p.text),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                            });
                                        if ui
                                            .small_button("Copy details")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            copy_diag_note = Some(note.clone());
                                            ui.close();
                                        }
                                    });
                            }

                            // Multi-view switcher pills:
                            // - Narrow panes (< 420px): collapse into a single sleek `View: <active> ▾` pill
                            //   so the filename always retains >= 120px.
                            // - Standard panes: up to 3 visible pills + compact ▾ overflow menu.
                            if !offers_snapshot.is_empty() {
                                if has_right_actions {
                                    let (sep_r, _) = ui.allocate_exact_size(
                                        egui::vec2(5.0_f32, 16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(sep_r.center().x, sep_r.top() + 1.0_f32),
                                            egui::pos2(sep_r.center().x, sep_r.bottom() - 1.0_f32),
                                        ],
                                        Stroke::new(1.0_f32, p.hairline),
                                    );
                                }

                                if narrow_switcher {
                                    let active_label = offers_snapshot
                                        .iter()
                                        .find(|(id, _, _)| id == &active_id)
                                        .map(|(_, lbl, _)| lbl.as_str())
                                        .unwrap_or_else(|| offers_snapshot[0].1.as_str());
                                    let btn_label = format!("View: {active_label} ▾");
                                    let fill = p.accent.gamma_multiply(if dark {
                                        0.20_f32
                                    } else {
                                        0.14_f32
                                    });
                                    let ink = p.ink_on(p.accent, p.header.blend(fill));
                                    let stroke =
                                        Stroke::new(0.95_f32, p.accent.gamma_multiply(0.50));
                                    let compact_btn = ui
                                        .add(
                                            egui::Button::new(
                                                design::semibold(btn_label, 11.5_f32).color(ink),
                                            )
                                            .small()
                                            .fill(fill)
                                            .stroke(stroke)
                                            .corner_radius(CornerRadius::same(5))
                                            .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Switch active file view");
                                    egui::Popup::from_toggle_button_response(&compact_btn)
                                        .id(overflow_popup_id)
                                        .gap(4.0_f32)
                                        .close_behavior(
                                            egui::PopupCloseBehavior::CloseOnClickOutside,
                                        )
                                        .width(200.0_f32)
                                        .show(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0_f32;
                                            for (offer_id, offer_label, offer_desc) in
                                                &offers_snapshot
                                            {
                                                let selected = offer_id == &active_id;
                                                let row_label = if selected {
                                                    format!("✓  {offer_label}")
                                                } else {
                                                    format!("    {offer_label}")
                                                };
                                                let rich = if selected {
                                                    design::semibold(row_label, 12.0_f32)
                                                        .color(p.ink(p.accent))
                                                } else {
                                                    design::medium(row_label, 12.0_f32)
                                                        .color(p.text)
                                                };
                                                let resp = ui.add(
                                                    egui::Button::new(rich)
                                                        .frame(false)
                                                        .min_size(egui::vec2(
                                                            ui.available_width(),
                                                            24.0_f32,
                                                        )),
                                                );
                                                let resp = resp.on_hover_cursor(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                                let resp = if offer_desc.is_empty() {
                                                    resp
                                                } else {
                                                    resp.on_hover_text(offer_desc)
                                                };
                                                if resp.clicked() {
                                                    if !selected {
                                                        switch_to = Some(offer_id.clone());
                                                    }
                                                    ui.close();
                                                }
                                            }
                                            let show_menu_zoom = caps.zoomable && !has_own_hud;
                                            if caps.wrappable || show_menu_zoom {
                                                ui.separator();
                                                if caps.wrappable {
                                                    let lbl = if self.wrap_enabled {
                                                        "✓  Soft line wrap"
                                                    } else {
                                                        "    Soft line wrap"
                                                    };
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new(lbl)
                                                                    .size(12.0_f32)
                                                                    .color(p.text),
                                                            )
                                                            .frame(false)
                                                            .min_size(egui::vec2(
                                                                ui.available_width(),
                                                                24.0_f32,
                                                            )),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        toggled_wrap = true;
                                                        ui.close();
                                                    }
                                                }
                                                if show_menu_zoom {
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new("    Fit to canvas")
                                                                    .size(12.0_f32)
                                                                    .color(p.text),
                                                            )
                                                            .frame(false)
                                                            .min_size(egui::vec2(
                                                                ui.available_width(),
                                                                24.0_f32,
                                                            )),
                                                        )
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        clicked_reset_zoom = true;
                                                        ui.close();
                                                    }
                                                }
                                            }
                                        });
                                } else {
                                    let visible_len =
                                        offers_snapshot.len().min(MAX_VISIBLE_SWITCHER_PILLS);
                                    let visible_offers = &offers_snapshot[..visible_len];
                                    let overflow_offers = &offers_snapshot[visible_len..];

                                    if !overflow_offers.is_empty() {
                                        let active_in_overflow = overflow_offers
                                            .iter()
                                            .find(|(id, _, _)| id == &active_id);
                                        let is_overflow_active = active_in_overflow.is_some();
                                        let btn_label = match active_in_overflow {
                                            Some((_, lbl, _)) => format!("{lbl} ▾"),
                                            None => format!("+{} ▾", overflow_offers.len()),
                                        };
                                        let fill = if is_overflow_active {
                                            p.accent.gamma_multiply(if dark {
                                                0.22_f32
                                            } else {
                                                0.16_f32
                                            })
                                        } else {
                                            p.panel
                                        };
                                        let ink = if is_overflow_active {
                                            p.ink_on(p.accent, p.header.blend(fill))
                                        } else {
                                            p.ink_on(p.muted, fill)
                                        };
                                        let stroke = if is_overflow_active {
                                            Stroke::new(0.95_f32, p.accent.gamma_multiply(0.55))
                                        } else {
                                            Stroke::new(0.85_f32, p.border)
                                        };
                                        let text = if is_overflow_active {
                                            design::semibold(btn_label, 11.5_f32).color(ink)
                                        } else {
                                            design::medium(btn_label, 11.5_f32).color(ink)
                                        };
                                        let overflow_btn = ui
                                            .add(
                                                egui::Button::new(text)
                                                    .small()
                                                    .fill(fill)
                                                    .stroke(stroke)
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("More views");
                                        egui::Popup::from_toggle_button_response(&overflow_btn)
                                            .id(overflow_popup_id)
                                            .gap(4.0_f32)
                                            .close_behavior(
                                                egui::PopupCloseBehavior::CloseOnClickOutside,
                                            )
                                            .width(200.0_f32)
                                            .show(|ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0_f32;
                                                for (offer_id, offer_label, offer_desc) in
                                                    overflow_offers
                                                {
                                                    let selected = offer_id == &active_id;
                                                    let row_label = if selected {
                                                        format!("✓  {offer_label}")
                                                    } else {
                                                        format!("    {offer_label}")
                                                    };
                                                    let rich = if selected {
                                                        design::semibold(row_label, 12.0_f32)
                                                            .color(p.ink(p.accent))
                                                    } else {
                                                        design::medium(row_label, 12.0_f32)
                                                            .color(p.text)
                                                    };
                                                    let resp = ui.add(
                                                        egui::Button::new(rich)
                                                            .frame(false)
                                                            .min_size(egui::vec2(
                                                                ui.available_width(),
                                                                24.0_f32,
                                                            )),
                                                    );
                                                    let resp = resp.on_hover_cursor(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                    let resp = if offer_desc.is_empty() {
                                                        resp
                                                    } else {
                                                        resp.on_hover_text(offer_desc)
                                                    };
                                                    if resp.clicked() {
                                                        if !selected {
                                                            switch_to = Some(offer_id.clone());
                                                        }
                                                        ui.close();
                                                    }
                                                }
                                            });
                                    }

                                    // Visible pills rendered in reverse order so visual left-to-right matches priority.
                                    for (offer_id, offer_label, offer_desc) in
                                        visible_offers.iter().rev()
                                    {
                                        let selected = offer_id == &active_id;
                                        let fill = if selected {
                                            p.accent.gamma_multiply(if dark {
                                                0.22_f32
                                            } else {
                                                0.16_f32
                                            })
                                        } else {
                                            p.panel
                                        };
                                        let ink = if selected {
                                            p.ink_on(p.accent, p.header.blend(fill))
                                        } else {
                                            p.ink_on(p.muted, fill)
                                        };
                                        let stroke = if selected {
                                            Stroke::new(0.95_f32, p.accent.gamma_multiply(0.55))
                                        } else {
                                            Stroke::new(0.85_f32, p.border)
                                        };
                                        let text = if selected {
                                            design::semibold(offer_label, 11.5_f32).color(ink)
                                        } else {
                                            design::medium(offer_label, 11.5_f32).color(ink)
                                        };
                                        let resp = ui
                                            .add(
                                                egui::Button::new(text)
                                                    .small()
                                                    .fill(fill)
                                                    .stroke(stroke)
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                                        let resp = if offer_desc.is_empty() {
                                            resp
                                        } else {
                                            resp.on_hover_text(offer_desc)
                                        };
                                        if resp.clicked() && !selected {
                                            switch_to = Some(offer_id.clone());
                                        }
                                    }
                                }
                            }
                        },
                    );
            })
            .response;

            // Crisp 1px bottom hairline under the 32px header bar.
            let hr = header_resp.rect;
            ui.painter().line_segment(
                [
                    egui::pos2(hr.left(), hr.bottom() - 0.5_f32),
                    egui::pos2(hr.right(), hr.bottom() - 0.5_f32),
                ],
                Stroke::new(1.0_f32, p.hairline),
            );
        }

        // Apply header interactions immediately so the view reflects them on this frame.
        if let Some(member) = clicked_crumb {
            actions.push(ShellAction::OpenMember { name: member });
        }
        if let Some(note) = copy_diag_note {
            ui.ctx().copy_text(note);
            self.copied_until = Some(now + COPIED_FEEDBACK_SECS);
        }
        if let Some(target_id) = switch_to {
            if !self.defer_renderer_switch {
                self.switch_renderer(&target_id, self.profile);
                caps = self
                    .outcome
                    .as_ref()
                    .map(|o| o.view.capabilities())
                    .unwrap_or_default();
            }
            actions.push(ShellAction::SwitchRenderer(target_id));
        }
        if toggled_find {
            self.find_open = !self.find_open;
            if self.find_open {
                self.find_just_opened = true;
            } else if !self.find_query.is_empty() {
                self.find_query.clear();
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome
                        .view
                        .on_command(ViewCommand::Find(String::new()), ui.ctx());
                }
            }
        }
        if toggled_wrap {
            self.wrap_enabled = !self.wrap_enabled;
            if let Some(outcome) = self.outcome.as_mut() {
                outcome.view.on_command(ViewCommand::ToggleWrap, ui.ctx());
            }
        }
        if clicked_reset_zoom {
            if let Some(outcome) = self.outcome.as_mut() {
                outcome.view.on_command(ViewCommand::ResetZoom, ui.ctx());
            }
        }
        if clicked_copy {
            if let Some(outcome) = self.outcome.as_mut() {
                outcome.view.on_command(ViewCommand::Copy, ui.ctx());
            }
            self.copied_until = Some(now + COPIED_FEEDBACK_SECS);
        }

        // 1b. Slim always-visible amber honesty banner whenever the active view reports
        // truncation, partial parsing, downscaling, or omitted content.
        let truncation_notice = if self.pending_render.is_none() {
            self.outcome
                .as_ref()
                .and_then(|o| o.view.truncation_notice())
        } else {
            None
        };
        if let Some(ref notice) = truncation_notice {
            chrome_kit::amber_notice_banner(ui, notice);
        }
        let banner_active = truncation_notice.is_some();

        // 2. Active view body filling 100% of vertical space below the 32px header
        let avail_h = ui.available_height();
        let body_height = match self.profile {
            RenderProfile::FullDesk if avail_h.is_finite() => {
                (avail_h - FOOTER_RESERVE_PX).max(120.0_f32)
            }
            RenderProfile::InlineBounded { .. } => {
                if avail_h.is_finite() && avail_h >= 160.0_f32 && avail_h <= 720.0_f32 {
                    (avail_h - FOOTER_RESERVE_PX).max(120.0_f32)
                } else {
                    320.0_f32
                }
            }
            _ => 320.0_f32,
        };

        // Pre-compute top-right Find overlay safe zone BEFORE rendering the view body
        // so canvas-first viewers never collide with it. File Info is docked cleanly in
        // the header bar, so bottom-right safe zones stay 0px.
        let body_w = ui.available_width();
        let pre_find_open = self.find_open
            && caps.searchable
            && body_w >= 140.0_f32
            && body_height >= 44.0_f32;
        set_hud_safe_zones(
            ui.ctx(),
            HudSafeZones {
                top_right_inset: if pre_find_open {
                    FIND_OVERLAY_H + 14.0_f32
                } else {
                    0.0_f32
                },
                bottom_right_width: 0.0_f32,
                bottom_right_height: 0.0_f32,
            },
        );

        let mut view_actions: Vec<ShellAction> = Vec::new();
        let mut cancelled_pending = false;
        let body_salt = self.id_salt.with(
            self.pending_render
                .as_ref()
                .map(|j| j.target_id.as_str())
                .or_else(|| self.outcome.as_ref().map(|o| o.active_id.as_str()))
                .unwrap_or("none"),
        );

        set_shell_truncation_banner_active(ui.ctx(), banner_active);
        let body_resp = ui.allocate_ui_with_layout(
            egui::vec2(body_w, body_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing = saved_spacing;
                ui.set_min_size(egui::vec2(ui.available_width(), body_height));
                ui.set_max_height(body_height);
                if let Some(job) = self.pending_render.as_ref() {
                    let elapsed_s = job.started_at.elapsed().as_secs();
                    let status_line = if elapsed_s > 0 {
                        format!("Running {}… ({elapsed_s}s)", job.label)
                    } else {
                        format!("Running {}…", job.label)
                    };
                    egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            let status_w = egui::WidgetText::from(
                                RichText::new(&status_line).size(theme::BODY_TEXT - 1.0_f32),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::FontSelection::Default,
                            )
                            .size()
                            .x;
                            ui.vertical_centered(|ui| {
                                ui.add_space(((body_height - 108.0_f32) * 0.42_f32).max(16.0_f32));
                                ui.horizontal(|ui| {
                                    let row_w = (16.0_f32 + 8.0_f32 + status_w)
                                        .min(ui.available_width());
                                    let pad =
                                        ((ui.available_width() - row_w) * 0.5_f32).max(0.0_f32);
                                    ui.add_space(pad);
                                    design::inline_calm_spinner(ui, 16.0_f32, p.accent);
                                    ui.add_space(6.0_f32);
                                    ui.label(
                                        RichText::new(status_line)
                                            .size(theme::BODY_TEXT - 1.0_f32)
                                            .color(p.text),
                                    );
                                });
                                ui.add_space(6.0_f32);
                                ui.label(
                                    RichText::new(
                                        "Executing sandboxed external renderer in background",
                                    )
                                    .size(theme::SMALL_TEXT - 1.0_f32)
                                    .color(p.muted),
                                );
                                ui.add_space(10.0_f32);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Cancel")
                                                .size(12.0_f32)
                                                .color(p.ink_on(p.text, p.header)),
                                        )
                                        .fill(p.header)
                                        .stroke(Stroke::new(0.9_f32, p.border))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    cancelled_pending = true;
                                }
                            });
                        });
                } else if let Some(outcome) = self.outcome.as_mut() {
                    ui.push_id(body_salt, |ui| {
                        outcome.view.ui(ui, &mut view_actions);
                    });
                } else if let Some(err) = &self.error {
                    egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            ui.label(
                                design::semibold("Unable to render file", theme::BODY_TEXT)
                                    .color(p.ink(theme::ACCENT)),
                            );
                            ui.add_space(4.0_f32);
                            ui.add(egui::Label::new(RichText::new(err).color(p.muted)).wrap());
                        });
                }
            },
        );
        // Reset HUD safe zones immediately after body render so sibling surfaces are unaffected.
        set_hud_safe_zones(ui.ctx(), HudSafeZones::default());
        set_shell_truncation_banner_active(ui.ctx(), false);

        if cancelled_pending {
            self.cancel_pending_render();
            if self.outcome.is_none() {
                if let Some(input) = self.input.clone() {
                    let offers = self.registry.match_all(&input.probe, self.profile);
                    match self.render_sync_non_external(&input, None, &offers, self.profile) {
                        Ok(mut outcome) => {
                            if !self.pending_markers.is_empty() {
                                outcome.view.set_section_markers(&self.pending_markers);
                            }
                            if let Some(ordinal) = self.pending_scroll_section.take() {
                                outcome.view.scroll_to_section(ordinal);
                            }
                            self.outcome = Some(outcome);
                            self.error = None;
                        }
                        Err(_) => {
                            self.error = Some("External renderer cancelled.".into());
                        }
                    }
                }
            }
        }
        let body_rect = body_resp.response.rect;
        ui.spacing_mut().item_spacing = saved_spacing;

        // Handle actions emitted by the active view while still forwarding them to callers.
        let mut deferred_switch: Option<String> = None;
        for action in view_actions {
            match &action {
                ShellAction::CopyText(text) => {
                    ui.ctx().copy_text(text.clone());
                    self.copied_until = Some(now + COPIED_FEEDBACK_SECS);
                }
                ShellAction::SwitchRenderer(id) => {
                    deferred_switch = Some(id.clone());
                }
                _ => {}
            }
            actions.push(action);
        }
        if let Some(target_id) = deferred_switch {
            if !self.defer_renderer_switch {
                self.switch_renderer(&target_id, self.profile);
            }
        }

        // 3. Floating Top-Right Ctrl+F Find Overlay (0px reserved vertical height)
        if self.find_open
            && caps.searchable
            && body_rect.width() >= 140.0_f32
            && body_rect.height() >= 44.0_f32
        {
            let find_w = FIND_OVERLAY_W.min((body_rect.width() - 18.0_f32).max(120.0_f32));
            let find_h = FIND_OVERLAY_H.min((body_rect.height() - 12.0_f32).max(26.0_f32));
            let find_rect = egui::Rect::from_min_size(
                egui::pos2(
                    (body_rect.right() - 10.0_f32 - find_w).max(body_rect.left() + 4.0_f32),
                    body_rect.top() + 8.0_f32,
                ),
                egui::vec2(find_w, find_h),
            );
            let find_status = self.outcome.as_ref().and_then(|o| o.view.find_status());
            let find_capped = self
                .outcome
                .as_ref()
                .is_some_and(|o| o.view.find_matches_capped());
            let find_id = self.id_salt.with("find-input");
            let mut query_changed = false;
            let mut do_prev = false;
            let mut do_next = false;
            let mut close_find = false;

            let find_bg = Color32::from_rgba_unmultiplied(
                p.panel.r(),
                p.panel.g(),
                p.panel.b(),
                if dark { 236 } else { 242 },
            );

            ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt(self.id_salt.with("find-overlay"))
                    .max_rect(find_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    egui::Frame::new()
                        .fill(find_bg)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(CornerRadius::same(7))
                        .shadow(p.elevated_shadow())
                        .inner_margin(Margin::symmetric(6, 3))
                        .show(ui, |ui| {
                            ui.set_min_size(egui::vec2(
                                (find_w - 14.0_f32).max(80.0_f32),
                                (find_h - 8.0_f32).max(20.0_f32),
                            ));
                            ui.spacing_mut().interact_size.y = 22.0_f32;
                            ui.spacing_mut().item_spacing.x = 3.0_f32;
                            ui.spacing_mut().button_padding = egui::vec2(4.0_f32, 1.0_f32);

                            let status_text = find_status.map(|(cur, total)| {
                                if find_capped && total > 0 {
                                    format!("{cur}/{total}+")
                                } else {
                                    format!("{cur}/{total}")
                                }
                            });
                            let status_w = if let Some(txt) = &status_text {
                                egui::WidgetText::from(
                                    RichText::new(txt).monospace().size(10.5_f32),
                                )
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    egui::FontSelection::Default,
                                )
                                .size()
                                .x
                                    + 6.0_f32
                            } else {
                                0.0_f32
                            };
                            // 3 compact 20px buttons (▲ ▼ ×) + gaps
                            let controls_w = 69.0_f32 + status_w;
                            let input_w = (find_w - 16.0_f32 - controls_w).clamp(64.0_f32, 200.0_f32);

                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.find_query)
                                    .id(find_id)
                                    .hint_text("Search…")
                                    .font(egui::FontId::proportional(12.0_f32))
                                    .desired_width(input_w),
                            );
                            if self.find_just_opened {
                                resp.request_focus();
                                self.find_just_opened = false;
                            }
                            if resp.changed() {
                                query_changed = true;
                            }
                            if resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                if ui.input(|i| i.modifiers.shift) {
                                    do_prev = true;
                                } else {
                                    do_next = true;
                                }
                                resp.request_focus();
                            }

                            if let (Some((_cur, total)), Some(txt)) = (find_status, &status_text) {
                                let status_col = if total == 0 && !self.find_query.is_empty() {
                                    p.ink_on(theme::CORAL, p.panel)
                                } else {
                                    p.muted
                                };
                                ui.label(
                                    RichText::new(txt)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(status_col),
                                );
                            }

                            let can_step = !self.find_query.is_empty()
                                && find_status.map_or(true, |(_, total)| total > 0);
                            if ui
                                .add_enabled(
                                    can_step,
                                    egui::Button::new(
                                        RichText::new("▲").size(10.0_f32).color(p.text),
                                    )
                                    .small()
                                    .frame(false)
                                    .min_size(egui::vec2(20.0_f32, 20.0_f32)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Previous match (Shift+Enter)")
                                .clicked()
                            {
                                do_prev = true;
                            }
                            if ui
                                .add_enabled(
                                    can_step,
                                    egui::Button::new(
                                        RichText::new("▼").size(10.0_f32).color(p.text),
                                    )
                                    .small()
                                    .frame(false)
                                    .min_size(egui::vec2(20.0_f32, 20.0_f32)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Next match (Enter)")
                                .clicked()
                            {
                                do_next = true;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("×").size(12.5_f32).color(p.muted),
                                    )
                                    .small()
                                    .frame(false)
                                    .min_size(egui::vec2(20.0_f32, 20.0_f32)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Close find (Esc)")
                                .clicked()
                            {
                                close_find = true;
                            }
                        });
                },
            );

            if close_find {
                self.find_open = false;
                if !self.find_query.is_empty() {
                    self.find_query.clear();
                    query_changed = true;
                }
            }
            if query_changed {
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome
                        .view
                        .on_command(ViewCommand::Find(self.find_query.clone()), ui.ctx());
                }
                ui.ctx().request_repaint();
            }
            if do_prev {
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome.view.find_prev();
                }
                ui.ctx().request_repaint();
            }
            if do_next {
                if let Some(outcome) = self.outcome.as_mut() {
                    outcome.view.find_next();
                }
                ui.ctx().request_repaint();
            }
        }

        if let Some(sha) = copy_provenance_sha {
            ui.ctx().copy_text(sha.clone());
            self.copied_until = Some(now + COPIED_FEEDBACK_SECS);
            actions.push(ShellAction::CopyText(sha));
        }

        actions
    }
}

fn find_header_button(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    dark: bool,
    active: bool,
    compact_icon_only: bool,
) -> bool {
    let fill = if active {
        p.accent.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 })
    } else {
        p.panel
    };
    let ink = if active {
        p.ink_on(p.accent, p.header.blend(fill))
    } else {
        p.ink_on(p.text, fill)
    };
    let stroke = if active {
        Stroke::new(0.95_f32, p.accent.gamma_multiply(0.55_f32))
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    let galley = if compact_icon_only {
        None
    } else {
        let find_rt = if active {
            design::semibold("Find", 11.5_f32).color(ink)
        } else {
            design::medium("Find", 11.5_f32).color(ink)
        };
        Some(
            egui::WidgetText::from(find_rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            ),
        )
    };
    let width = match &galley {
        Some(g) => (22.0_f32 + g.size().x + 6.0_f32).ceil(),
        None => 24.0_f32,
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 22.0_f32), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, "Find in file")
    });
    let bg = if resp.hovered() && !active {
        p.hover
    } else {
        fill
    };
    let final_stroke = if resp.has_focus() {
        Stroke::new(1.2_f32, p.accent)
    } else {
        stroke
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(5),
        bg,
        final_stroke,
        egui::StrokeKind::Inside,
    );
    let icon_cx = if galley.is_some() {
        rect.left() + 11.0_f32
    } else {
        rect.center().x
    };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(icon_cx, rect.center().y),
        egui::vec2(11.0_f32, 11.0_f32),
    );
    theme::paint_icon(painter, icon_rect, theme::Icon::Search, ink);
    if let Some(galley) = galley {
        painter.galley(
            egui::pos2(
                rect.left() + 20.0_f32,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
    let tip = if cfg!(target_os = "macos") {
        "Find in file (⌘F)"
    } else {
        "Find in file (Ctrl+F)"
    };
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

fn paint_info_glyph(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let c = rect.center();
    painter.circle_stroke(c, 4.8_f32, Stroke::new(1.0_f32, color));
    painter.circle_filled(egui::pos2(c.x, c.y - 2.1_f32), 0.85_f32, color);
    painter.line_segment(
        [
            egui::pos2(c.x, c.y - 0.5_f32),
            egui::pos2(c.x, c.y + 2.6_f32),
        ],
        Stroke::new(1.1_f32, color),
    );
}

fn info_kv_row(ui: &mut egui::Ui, p: &theme::Palette, key: &str, value: &str) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0_f32;
        ui.add_sized(
            [62.0_f32, 16.0_f32],
            egui::Label::new(RichText::new(key).size(11.0_f32).color(p.muted)),
        );
        ui.add(
            egui::Label::new(RichText::new(value).monospace().size(11.0_f32).color(p.text))
                .wrap()
                .selectable(true),
        );
    });
}

fn format_pill(ui: &mut egui::Ui, p: &theme::Palette, pres: FormatPresentation) {
    let fill = pres
        .color
        .gamma_multiply(if ui.visuals().dark_mode { 0.16_f32 } else { 0.12_f32 });
    let ink = p.ink_on(pres.color, p.header.blend(fill));
    let border = pres.color.gamma_multiply(0.38_f32);
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.85_f32, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(pres.tag, 10.5_f32).color(ink))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            )
        })
        .response;
    resp.on_hover_text(format!("{} · {}", pres.display_name, pres.discipline));
}

fn meta_chip_ui(
    ui: &mut egui::Ui,
    text: &str,
    fill: Color32,
    ink: Color32,
    border: Color32,
    hover: Option<&str>,
) {
    let resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, border))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::medium(text, 11.0_f32).color(ink))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            )
        })
        .response;
    if let Some(tip) = hover {
        resp.on_hover_text(tip);
    }
}

/// Human-formatted byte size (`0 B`, `412 B`, `5.0 KB`, `12.8 MB`, `1.4 GB`).
pub fn format_byte_size(bytes: u64) -> String {
    fmt::format_bytes(bytes)
}
