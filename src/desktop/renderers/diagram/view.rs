use super::detect::PreparedDiagram;
use super::layout::{compute_fit_scale, compute_graph_layout};
use super::model::{
    DiagramModel, EdgeStyle, GraphLayout, GraphModel, LayoutDir, NodeShape, PieLayout, PieModel,
    SeqLayout, SequenceModel, TaskStatus, TimelineLayout, TimelineModel,
};
use super::super::{
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use super::{MAX_DIAGRAM_BYTES, MAX_ZOOM, MIN_ZOOM};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Shape, Stroke,
    StrokeKind, Ui, UiBuilder, Vec2,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Interactive Diagram View & Renderer Registration
// ---------------------------------------------------------------------------

pub(super) struct DiagramRenderer {
    desc: RendererDescriptor,
}

impl DiagramRenderer {
    pub(super) fn new() -> Self {
        Self {
            desc: RendererDescriptor::builtin(
                "builtin.diagram",
                "Diagram",
                RendererGroup::Visual,
                90,
                Some(MAX_DIAGRAM_BYTES),
                true,
                "Pure-Rust interactive Graphviz DOT & Mermaid diagram renderer",
            ),
        }
    }
}

const INLINE_DIAGRAM_LRU_CAP: usize = 32;

type InlineDiagramEntry = ((u64, usize), Option<Arc<PreparedDiagram>>);

#[derive(Clone, Default)]
struct InlineDiagramLru {
    entries: std::collections::VecDeque<InlineDiagramEntry>,
}

fn hash_inline_diagram(lang: &str, source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    lang.hash(&mut h);
    source.hash(&mut h);
    h.finish()
}

/// Reusable bounded inline diagram renderer for Markdown code blocks (`mermaid`, `mmd`, `dot`, `graphviz`, `gv`).
///
/// Caches parsed & laid-out `DiagramModel` by content hash in `ui.ctx().data` and paints
/// a clean bounded Studio vector diagram canvas without hijacking scroll wheel events.
/// Returns `false` if `lang` is not a diagram language or parsing fails so callers can
/// fall back to `code_view`.
pub(crate) fn render_inline_diagram(
    ui: &mut egui::Ui,
    source: &str,
    lang: &str,
    _id: egui::Id,
) -> bool {
    let lang_low = lang.trim().to_ascii_lowercase();
    let ext = match lang_low.as_str() {
        "mermaid" | "mmd" => "mmd",
        "dot" | "graphviz" | "gv" => "dot",
        _ => return false,
    };
    if source.trim().is_empty() || (source.len() as u64) > MAX_DIAGRAM_BYTES {
        return false;
    }

    let digest = hash_inline_diagram(ext, source);
    let key = (digest, source.len());
    let cache_id = egui::Id::new("md-inline-diagram-lru");
    let cached: Option<Option<Arc<PreparedDiagram>>> = ui.ctx().data_mut(|data| {
        let lru = data.get_temp_mut_or_default::<InlineDiagramLru>(cache_id);
        let pos = lru.entries.iter().position(|(k, _)| *k == key)?;
        let entry = lru.entries.remove(pos)?;
        let out = entry.1.clone();
        lru.entries.push_back(entry);
        Some(out)
    });
    let prepared: Option<Arc<PreparedDiagram>> = match cached {
        Some(hit) => hit,
        None => {
            let built = PreparedDiagram::from_source(source, ext).ok().map(Arc::new);
            ui.ctx().data_mut(|data| {
                let lru = data.get_temp_mut_or_default::<InlineDiagramLru>(cache_id);
                if let Some(pos) = lru.entries.iter().position(|(k, _)| *k == key) {
                    lru.entries.remove(pos);
                }
                while lru.entries.len() >= INLINE_DIAGRAM_LRU_CAP {
                    lru.entries.pop_front();
                }
                lru.entries.push_back((key, built.clone()));
            });
            built
        }
    };

    let Some(bundle) = prepared else {
        return false;
    };

    let dark = ui.visuals().dark_mode;
    let p = theme::palette(ui);
    let bounds = bundle.bounds();
    let title = bundle.model.title();
    let title_h = if title.is_some() { 28.0_f32 } else { 0.0_f32 };
    let avail_w = ui.available_width().max(180.0_f32);
    let inner_w = (avail_w - 28.0_f32).max(120.0_f32);
    let natural_scale = (inner_w / bounds.width().max(1.0_f32)).clamp(MIN_ZOOM, 1.0_f32);
    let desired_h = (bounds.height() * natural_scale + title_h + 26.0_f32).clamp(150.0_f32, 420.0_f32);

    let (rect, _resp) = ui.allocate_exact_size(egui::vec2(avail_w, desired_h), Sense::hover());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::same(6), p.plinth);

    let fit_rect = Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + title_h),
        rect.max,
    );
    let scale = compute_fit_scale(fit_rect, bounds).min(1.15_f32);
    let world_center = bounds.center();
    let screen_center = fit_rect.center();
    let to_screen = |pt: Pos2| -> Pos2 { screen_center + (pt - world_center) * scale };
    let rect_to_screen = |r: Rect| -> Rect { Rect::from_min_max(to_screen(r.min), to_screen(r.max)) };

    paint_dot_grid(
        &painter,
        rect,
        screen_center,
        (28.0_f32 * scale).clamp(14.0_f32, 40.0_f32),
        p,
    );

    match &bundle.model {
        DiagramModel::Graph(g) => {
            if let Some(gl) = &bundle.graph_layout {
                paint_graph_model(
                    &painter,
                    g,
                    gl,
                    &to_screen,
                    &rect_to_screen,
                    scale,
                    None,
                    None,
                    None,
                    None,
                    &[],
                    p,
                    dark,
                );
            }
        }
        DiagramModel::Sequence(s) => {
            if let Some(sl) = &bundle.seq_layout {
                paint_sequence_model(
                    &painter,
                    s,
                    sl,
                    &to_screen,
                    &rect_to_screen,
                    scale,
                    None,
                    None,
                    None,
                    &[],
                    p,
                    dark,
                );
            }
        }
        DiagramModel::Pie(pie) => {
            if let Some(pl) = &bundle.pie_layout {
                paint_pie_model(
                    &painter,
                    pie,
                    pl,
                    &to_screen,
                    &rect_to_screen,
                    scale,
                    None,
                    None,
                    &[],
                    p,
                    dark,
                );
            }
        }
        DiagramModel::Timeline(tl) => {
            if let Some(tll) = &bundle.timeline_layout {
                paint_timeline_model(
                    &painter,
                    tl,
                    tll,
                    &to_screen,
                    &rect_to_screen,
                    scale,
                    None,
                    None,
                    &[],
                    p,
                    dark,
                );
            }
        }
    }

    if let Some(t) = title {
        paint_diagram_title(&painter, rect, t, 0.0_f32, p, dark);
    } else {
        // Subtle bottom-right flavor watermark for untitled inline diagrams
        let tag_fg = p.ink_on(p.muted_subtle(), p.plinth);
        painter.text(
            egui::pos2(rect.right() - 8.0_f32, rect.bottom() - 6.0_f32),
            egui::Align2::RIGHT_BOTTOM,
            bundle.flavor.chip_label(),
            FontId::monospace(9.5_f32),
            tag_fg,
        );
    }

    painter.rect_stroke(rect, CornerRadius::same(6), Stroke::new(1.0_f32, p.border), StrokeKind::Inside);
    design::specimen_card_chrome(&painter, rect, 6.0_f32, None, p, dark);
    ui.add_space(4.0_f32);
    true
}

impl FileRenderer for DiagramRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.desc
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if matches!(ext, "dot" | "gv" | "mmd" | "mermaid")
            || matches!(fmt, "dot" | "gv" | "graphviz" | "mmd" | "mermaid")
        {
            return Some(90);
        }
        let mime = probe.declared_mime.to_ascii_lowercase();
        if mime.contains("graphviz") || mime.contains("mermaid") {
            return Some(88);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (source, truncated) = input.read_text_capped(MAX_DIAGRAM_BYTES)?;
        let diagram = PreparedDiagram::from_source(&source, &input.probe.ext)?;

        Ok(Box::new(DiagramView {
            diagram,
            source,
            truncated,
            hosted_chrome: true,
            fit_mode: true,
            auto_orient_checked: false,
            zoom: 1.0,
            pan: Vec2::ZERO,
            selected: None,
            pending_focus_item: None,
            search_query: String::new(),
            search_query_lower: String::new(),
            cached_search_hits: Vec::new(),
            active_search_cursor: 0,
            prev_hud_rect: None,
        }))
    }
}

struct DiagramView {
    diagram: PreparedDiagram,
    source: String,
    truncated: bool,
    hosted_chrome: bool,
    fit_mode: bool,
    auto_orient_checked: bool,
    zoom: f32,
    pan: Vec2,
    selected: Option<usize>,
    pending_focus_item: Option<usize>,
    search_query: String,
    search_query_lower: String,
    cached_search_hits: Vec<usize>,
    active_search_cursor: usize,
    prev_hud_rect: Option<Rect>,
}

impl DiagramView {
    fn set_dir(&mut self, dir: LayoutDir) {
        self.auto_orient_checked = true;
        if self.diagram.dir == dir {
            return;
        }
        self.diagram.dir = dir;
        if let DiagramModel::Graph(g) = &self.diagram.model {
            self.diagram.graph_layout = Some(compute_graph_layout(g, dir));
            self.fit_mode = true;
            self.pan = Vec2::ZERO;
        }
    }

    fn diagram_bounds(&self) -> Rect {
        self.diagram.bounds()
    }

    fn item_world_center(&self, idx: usize) -> Option<Pos2> {
        match &self.diagram.model {
            DiagramModel::Graph(_) => self
                .diagram
                .graph_layout
                .as_ref()
                .and_then(|gl| gl.nodes.get(idx))
                .map(|pn| pn.rect.center()),
            DiagramModel::Sequence(_) => self
                .diagram
                .seq_layout
                .as_ref()
                .and_then(|sl| sl.header_rects.get(idx))
                .map(|hr| hr.center()),
            DiagramModel::Pie(_) => self
                .diagram
                .pie_layout
                .as_ref()
                .and_then(|pl| pl.legend_rects.get(idx))
                .map(|lr| lr.center()),
            DiagramModel::Timeline(_) => self
                .diagram
                .timeline_layout
                .as_ref()
                .and_then(|tl| tl.item_rects.get(idx))
                .map(|ir| ir.center()),
        }
    }

    fn set_search_query(&mut self, query: String) {
        if self.search_query == query {
            return;
        }
        self.search_query = query;
        self.search_query_lower = self.search_query.trim().to_ascii_lowercase();
        self.cached_search_hits.clear();
        self.active_search_cursor = 0;
        if self.search_query_lower.is_empty() {
            return;
        }
        let q = self.search_query_lower.as_str();
        match &self.diagram.model {
            DiagramModel::Graph(g) => {
                for (idx, n) in g.nodes.iter().enumerate() {
                    if n.label.to_ascii_lowercase().contains(q)
                        || n.id.to_ascii_lowercase().contains(q)
                    {
                        self.cached_search_hits.push(idx);
                    }
                }
            }
            DiagramModel::Sequence(s) => {
                for (idx, p) in s.participants.iter().enumerate() {
                    if p.label.to_ascii_lowercase().contains(q)
                        || p.id.to_ascii_lowercase().contains(q)
                    {
                        self.cached_search_hits.push(idx);
                    }
                }
            }
            DiagramModel::Pie(pie) => {
                for (idx, sl) in pie.slices.iter().enumerate() {
                    if sl.label.to_ascii_lowercase().contains(q) {
                        self.cached_search_hits.push(idx);
                    }
                }
            }
            DiagramModel::Timeline(tl) => {
                for (idx, it) in tl.items.iter().enumerate() {
                    let sec = tl
                        .sections
                        .get(it.section_idx)
                        .map(String::as_str)
                        .unwrap_or("");
                    if it.label.to_ascii_lowercase().contains(q)
                        || sec.to_ascii_lowercase().contains(q)
                        || it.range_text.to_ascii_lowercase().contains(q)
                    {
                        self.cached_search_hits.push(idx);
                    }
                }
            }
        }
        if let Some(&first) = self.cached_search_hits.first() {
            self.selected = Some(first);
            self.pending_focus_item = Some(first);
        }
    }
}

impl RenderedView for DiagramView {
    fn renderer_id(&self) -> &str {
        "builtin.diagram"
    }

    fn label(&self) -> &str {
        "Diagram"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: !self.hosted_chrome,
            wrappable: false,
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::ResetZoom => {
                self.fit_mode = true;
                self.zoom = 1.0;
                self.pan = Vec2::ZERO;
            }
            ViewCommand::Copy => {
                ctx.copy_text(self.source.clone());
            }
            ViewCommand::Find(query) => {
                self.set_search_query(query);
            }
            ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        if self.cached_search_hits.is_empty() {
            return;
        }
        self.active_search_cursor = (self.active_search_cursor + 1) % self.cached_search_hits.len();
        let hit = self.cached_search_hits[self.active_search_cursor];
        self.selected = Some(hit);
        self.pending_focus_item = Some(hit);
    }

    fn find_prev(&mut self) {
        if self.cached_search_hits.is_empty() {
            return;
        }
        self.active_search_cursor = if self.active_search_cursor == 0 {
            self.cached_search_hits.len() - 1
        } else {
            self.active_search_cursor - 1
        };
        let hit = self.cached_search_hits[self.active_search_cursor];
        self.selected = Some(hit);
        self.pending_focus_item = Some(hit);
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.search_query_lower.is_empty() {
            return None;
        }
        let total = self.cached_search_hits.len();
        if total == 0 {
            Some((0, 0))
        } else {
            Some((self.active_search_cursor.min(total - 1) + 1, total))
        }
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = vec![MetadataChip::tinted(
            self.diagram.flavor.chip_label(),
            theme::BLUE,
        )];
        match &self.diagram.model {
            DiagramModel::Graph(g) => {
                chips.push(MetadataChip::plain(format!("{} nodes", g.nodes.len())));
                chips.push(MetadataChip::plain(format!("{} edges", g.edges.len())));
                if !g.clusters.is_empty() {
                    chips.push(MetadataChip::plain(format!("{} groups", g.clusters.len())));
                }
            }
            DiagramModel::Sequence(s) => {
                chips.push(MetadataChip::plain(format!(
                    "{} participants",
                    s.participants.len()
                )));
                chips.push(MetadataChip::plain(format!("{} messages", s.messages.len())));
            }
            DiagramModel::Pie(pie) => {
                chips.push(MetadataChip::plain(format!("{} slices", pie.slices.len())));
            }
            DiagramModel::Timeline(tl) => {
                chips.push(MetadataChip::plain(format!(
                    "{} {}",
                    tl.items.len(),
                    if tl.is_gantt { "tasks" } else { "events" }
                )));
                if tl.sections.len() > 1 {
                    chips.push(MetadataChip::plain(format!("{} sections", tl.sections.len())));
                }
            }
        }
        if self.truncated {
            chips.push(MetadataChip::tinted(
                "Truncated at 4 MiB",
                super::super::chrome_kit::AMBER_TONE,
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.truncated {
            Some(
                "Diagram source truncated at 4 MiB — trailing nodes, edges, or sections are omitted."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        if self.truncated
            && !crate::desktop::renderers::shell::shell_truncation_banner_active(ui.ctx())
        {
            if let Some(msg) = self.truncation_notice() {
                super::super::chrome_kit::amber_notice_banner(ui, &msg);
            }
        }
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let is_graph = matches!(self.diagram.model, DiagramModel::Graph(_));
        let title_owned = self.diagram.model.title().map(str::to_owned);
        let title_reserve = if title_owned.is_some() { 30.0_f32 } else { 0.0_f32 };

        // Edge-to-edge Interactive Diagram Canvas (0px top chrome).
        let (rect, mut response) = ui.allocate_exact_size(
            ui.available_size().max(egui::vec2(120.0_f32, 120.0_f32)),
            Sense::click_and_drag(),
        );
        let fit_rect = Rect::from_min_max(
            egui::pos2(rect.left(), (rect.top() + title_reserve).min(rect.bottom() - 40.0_f32)),
            rect.max,
        );

        let safe = super::super::shell::hud_safe_zones(ui.ctx());

        // Compute floating inspector card rect up front so canvas hit-testing excludes it
        // (offsets cleanly below ViewerShell's top-right Find overlay when open).
        let inspector_card_rect = self.selected.map(|_| {
            let top_y = rect.top() + 10.0_f32 + safe.top_right_inset.max(title_reserve);
            let cw = 264.0_f32.min((rect.width() - 24.0_f32).max(160.0_f32));
            let avail_h = (rect.bottom() - top_y - 46.0_f32).max(100.0_f32);
            let ch = 268.0_f32.min(avail_h);
            Rect::from_min_size(
                egui::pos2(rect.right() - cw - 10.0_f32, top_y),
                egui::vec2(cw, ch),
            )
        });

        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
        let press_origin = ui.input(|i| i.pointer.press_origin());
        let interact_pos = response.interact_pointer_pos();
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let in_overlay = |pos: Pos2| {
            self.prev_hud_rect.is_some_and(|r| r.contains(pos))
                || inspector_card_rect.is_some_and(|cr| cr.contains(pos))
        };
        let pointer_over_overlay = popup_open || pointer_pos.is_some_and(in_overlay);
        let press_in_overlay = popup_open
            || press_origin.is_some_and(in_overlay)
            || interact_pos.is_some_and(in_overlay);

        if response.dragged() && !press_in_overlay {
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        }

        // On first pass with real viewport dimensions, auto-switch ultra-wide LR graphs
        // to TB if LR auto-fit would crush below 46% and TB yields a clearly larger zoom.
        let mut needs_hud_sync = false;
        if self.fit_mode && !self.auto_orient_checked && self.diagram.dir == LayoutDir::LR {
            self.auto_orient_checked = true;
            let next_tb_layout =
                if let (DiagramModel::Graph(g), Some(gl)) =
                    (&self.diagram.model, &self.diagram.graph_layout)
                {
                    let lr_bounds = gl.bounds;
                    let lr_aspect = lr_bounds.width() / lr_bounds.height().max(1.0_f32);
                    let lr_fit = compute_fit_scale(fit_rect, lr_bounds);
                    if lr_fit < 0.46_f32 && lr_aspect > 2.4_f32 {
                        let tb_layout = compute_graph_layout(g, LayoutDir::TB);
                        let tb_fit = compute_fit_scale(fit_rect, tb_layout.bounds);
                        (tb_fit > lr_fit * 1.18_f32).then_some(tb_layout)
                    } else {
                        None
                    }
                } else {
                    None
                };
            if let Some(tb_layout) = next_tb_layout {
                self.diagram.dir = LayoutDir::TB;
                self.diagram.graph_layout = Some(tb_layout);
                needs_hud_sync = true;
            }
        }

        let prev_zoom = self.zoom;
        let bounds = self.diagram_bounds();
        let fit_scale = compute_fit_scale(fit_rect, bounds);

        let mut scale = if self.fit_mode {
            fit_scale
        } else {
            self.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        };

        // Pan viewport cleanly to matched item on find / find_next / find_prev.
        if let Some(target_idx) = self.pending_focus_item.take() {
            if let Some(world_pt) = self.item_world_center(target_idx) {
                self.fit_mode = false;
                scale = scale.max(fit_scale).clamp(0.85_f32, MAX_ZOOM);
                self.pan = (bounds.center() - world_pt) * scale;
                needs_hud_sync = true;
            }
        }

        // Drag pan (excluded over HUD and inspector card).
        if response.dragged() && !press_in_overlay {
            self.fit_mode = false;
            self.pan += ui.input(|i| i.pointer.delta());
        }

        // Pointer-anchored scroll & Ctrl+scroll zoom (excluded over HUD and inspector card).
        if response.hovered() && !pointer_over_overlay {
            let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
            let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                zoom_delta
            } else if scroll_y.abs() > 0.01_f32 {
                (scroll_y * 0.0028_f32).exp()
            } else {
                1.0_f32
            };
            if (factor - 1.0_f32).abs() > 1e-4_f32 {
                let prev = scale;
                let next = (prev * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                if let Some(cursor) = response.hover_pos() {
                    let anchor = cursor - fit_rect.center();
                    let ratio = next / prev.max(1e-4_f32);
                    self.pan = anchor * (1.0_f32 - ratio) + self.pan * ratio;
                }
                self.fit_mode = false;
                scale = next;
            }
        }

        if response.double_clicked() && !press_in_overlay && !pointer_over_overlay {
            self.fit_mode = true;
            scale = fit_scale;
            self.pan = Vec2::ZERO;
        }

        // Clamp pan gently around diagram bounds
        let max_pan_x = (bounds.width() * scale * 0.65_f32 + fit_rect.width() * 0.35_f32).max(80.0_f32);
        let max_pan_y =
            (bounds.height() * scale * 0.65_f32 + fit_rect.height() * 0.35_f32).max(80.0_f32);
        self.pan.x = self.pan.x.clamp(-max_pan_x, max_pan_x);
        self.pan.y = self.pan.y.clamp(-max_pan_y, max_pan_y);
        self.zoom = scale;
        if needs_hud_sync || (self.zoom - prev_zoom).abs() > 0.005_f32 {
            ui.ctx().request_repaint();
        }

        let world_center = bounds.center();
        let screen_center = fit_rect.center() + self.pan;
        let to_screen = |pt: Pos2| -> Pos2 { screen_center + (pt - world_center) * scale };
        let rect_to_screen = |r: Rect| -> Rect { Rect::from_min_max(to_screen(r.min), to_screen(r.max)) };

        // Paint canvas background + subtle calibration dot grid
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 7, p.plinth);
        paint_dot_grid(&painter, rect, screen_center, (28.0_f32 * scale).clamp(14.0_f32, 48.0_f32), p);

        // Compute hovered item and handle click selection (excluding HUD and inspector card).
        let hover_pos = if pointer_over_overlay {
            None
        } else {
            response.hover_pos().filter(|pos| !in_overlay(*pos))
        };

        let hit_test_item = |pos: Pos2| -> Option<usize> {
            match &self.diagram.model {
                DiagramModel::Graph(_) => self.diagram.graph_layout.as_ref().and_then(|gl| {
                    gl.nodes
                        .iter()
                        .enumerate()
                        .find(|(_, pn)| rect_to_screen(pn.rect).contains(pos))
                        .map(|(i, _)| i)
                }),
                DiagramModel::Sequence(_) => self.diagram.seq_layout.as_ref().and_then(|sl| {
                    sl.header_rects
                        .iter()
                        .enumerate()
                        .find(|(i, hr)| {
                            rect_to_screen(**hr).contains(pos)
                                || rect_to_screen(sl.footer_rects[*i]).contains(pos)
                        })
                        .map(|(i, _)| i)
                }),
                DiagramModel::Pie(_) => self.diagram.pie_layout.as_ref().and_then(|pl| {
                    if let Some((i, _)) = pl
                        .legend_rects
                        .iter()
                        .enumerate()
                        .find(|(_, lr)| rect_to_screen(**lr).contains(pos))
                    {
                        return Some(i);
                    }
                    let c = to_screen(pl.center);
                    let r_screen = pl.radius * scale;
                    let d = pos - c;
                    if d.length_sq() <= r_screen * r_screen {
                        let mut ang = d.y.atan2(d.x);
                        if ang < -std::f32::consts::FRAC_PI_2 {
                            ang += std::f32::consts::TAU;
                        }
                        for (i, &(a0, a1)) in pl.slice_angles.iter().enumerate() {
                            if ang >= a0 && ang <= a1 {
                                return Some(i);
                            }
                        }
                    }
                    None
                }),
                DiagramModel::Timeline(_) => self.diagram.timeline_layout.as_ref().and_then(|tl| {
                    tl.item_rects
                        .iter()
                        .enumerate()
                        .find(|(i, ir)| {
                            rect_to_screen(**ir).expand(4.0_f32).contains(pos)
                                || rect_to_screen(tl.row_rects[*i]).contains(pos)
                        })
                        .map(|(i, _)| i)
                }),
            }
        };

        let hovered_node = hover_pos.and_then(hit_test_item);
        let hovered_edge = if hovered_node.is_none() {
            hover_pos.and_then(|pos| match &self.diagram.model {
                DiagramModel::Graph(_) => self.diagram.graph_layout.as_ref().and_then(|gl| {
                    let max_dist_sq = 14.0_f32 * 14.0_f32;
                    let mut best: Option<(usize, f32)> = None;
                    for pe in &gl.edges {
                        let mut min_d2 = f32::INFINITY;
                        for seg in pe.points.windows(2) {
                            let d2 = dist_sq_point_to_segment(
                                pos,
                                to_screen(seg[0]),
                                to_screen(seg[1]),
                            );
                            if d2 < min_d2 {
                                min_d2 = d2;
                            }
                        }
                        if min_d2 <= max_dist_sq && best.is_none_or(|(_, bd)| min_d2 < bd) {
                            best = Some((pe.edge_idx, min_d2));
                        }
                    }
                    best.map(|(idx, _)| idx)
                }),
                _ => None,
            })
        } else {
            None
        };
        if hovered_node.is_some() && !response.dragged() {
            response = response.on_hover_cursor(CursorIcon::PointingHand);
        }

        if response.clicked() && !press_in_overlay {
            if let Some(click_pos) = response.interact_pointer_pos() {
                if !in_overlay(click_pos) {
                    let hit = hit_test_item(click_pos);
                    self.selected = hit;
                }
            }
        }

        // Paint diagram content
        let focus_node = self.selected.or(hovered_node);
        match &self.diagram.model {
            DiagramModel::Graph(graph) => {
                if let Some(layout) = &self.diagram.graph_layout {
                    paint_graph_model(
                        &painter,
                        graph,
                        layout,
                        &to_screen,
                        &rect_to_screen,
                        scale,
                        self.selected,
                        focus_node,
                        hovered_node,
                        hovered_edge,
                        &self.cached_search_hits,
                        p,
                        dark,
                    );
                }
            }
            DiagramModel::Sequence(seq) => {
                if let Some(layout) = &self.diagram.seq_layout {
                    paint_sequence_model(
                        &painter,
                        seq,
                        layout,
                        &to_screen,
                        &rect_to_screen,
                        scale,
                        self.selected,
                        focus_node,
                        hovered_node,
                        &self.cached_search_hits,
                        p,
                        dark,
                    );
                }
            }
            DiagramModel::Pie(pie) => {
                if let Some(layout) = &self.diagram.pie_layout {
                    paint_pie_model(
                        &painter,
                        pie,
                        layout,
                        &to_screen,
                        &rect_to_screen,
                        scale,
                        self.selected,
                        hovered_node,
                        &self.cached_search_hits,
                        p,
                        dark,
                    );
                }
            }
            DiagramModel::Timeline(tl) => {
                if let Some(layout) = &self.diagram.timeline_layout {
                    paint_timeline_model(
                        &painter,
                        tl,
                        layout,
                        &to_screen,
                        &rect_to_screen,
                        scale,
                        self.selected,
                        hovered_node,
                        &self.cached_search_hits,
                        p,
                        dark,
                    );
                }
            }
        }

        // Render parsed diagram title neatly above the diagram when present.
        if let Some(ref title) = title_owned {
            paint_diagram_title(&painter, rect, title, safe.top_right_inset, p, dark);
        }

        if self.truncated {
            let badge_fill = if dark {
                Color32::from_rgba_unmultiplied(64, 46, 14, 236)
            } else {
                Color32::from_rgba_unmultiplied(255, 246, 224, 240)
            };
            let badge_border = p.amber.gamma_multiply(if dark { 0.72 } else { 0.85 });
            let badge_ink = if dark {
                Color32::from_rgb(252, 212, 114)
            } else {
                Color32::from_rgb(138, 82, 0)
            };
            let galley = painter.layout_no_wrap(
                "! Truncated at 4 MiB".to_owned(),
                FontId::proportional(11.0_f32),
                badge_ink,
            );
            let pad = egui::vec2(8.0_f32, 3.0_f32);
            let badge_rect = Rect::from_min_size(
                egui::pos2(rect.left() + 10.0_f32, rect.top() + 10.0_f32),
                galley.size() + pad * 2.0_f32,
            );
            painter.rect_filled(badge_rect, CornerRadius::same(5), badge_fill);
            painter.rect_stroke(
                badge_rect,
                CornerRadius::same(5),
                Stroke::new(0.9_f32, badge_border),
                StrokeKind::Inside,
            );
            painter.galley(badge_rect.min + pad, galley, badge_ink);
        }

        // Outer canvas frame & specular chrome
        painter.rect_stroke(rect, 7, Stroke::new(1.0_f32, p.border), StrokeKind::Inside);
        design::specimen_card_chrome(&painter, rect, 7.0_f32, None, p, dark);

        // Interactive 26px translucent floating glass HUD capsule anchored at bottom-center
        // (keeping bottom-right strictly clear for ViewerShell's info micro-pill).
        if rect.width() >= 120.0_f32 && rect.height() >= 56.0_f32 {
            let inset = 10.0_f32;
            let capsule_h = 26.0_f32;
            let est_w = if is_graph { 216.0_f32 } else { 148.0_f32 };
            let right_reserve = if safe.bottom_right_width > 0.0_f32 {
                safe.bottom_right_width + 8.0_f32
            } else {
                0.0_f32
            };
            let max_avail_w = (rect.width() - inset * 2.0_f32).max(80.0_f32);
            let prev_w = self.prev_hud_rect.map(|r| r.width());
            let target_w = prev_w.unwrap_or(est_w).min(max_avail_w);
            let right_limit =
                (rect.right() - inset - right_reserve).max(rect.left() + inset + 40.0_f32);
            let fits_bottom_row =
                rect.left() + inset + target_w <= rect.right() - inset - right_reserve + 1.0_f32;
            let ideal_left = rect.center().x - target_w * 0.5_f32;
            let (left, hud_bottom, max_right) =
                if fits_bottom_row || safe.bottom_right_height <= 0.0_f32 {
                    let l = if ideal_left + target_w <= right_limit {
                        ideal_left.max(rect.left() + inset)
                    } else {
                        (right_limit - target_w).max(rect.left() + inset)
                    };
                    (l, rect.bottom() - inset, right_limit.max(l + 40.0_f32))
                } else {
                    let full_right = rect.right() - inset;
                    let l = ideal_left.clamp(
                        rect.left() + inset,
                        (full_right - target_w).max(rect.left() + inset),
                    );
                    let lifted_bottom = (rect.bottom() - inset - safe.bottom_right_height - 6.0_f32)
                        .max(rect.top() + inset + capsule_h);
                    (l, lifted_bottom, full_right.max(l + 40.0_f32))
                };
            let hud_max = Rect::from_min_max(
                egui::pos2(left, hud_bottom - capsule_h),
                egui::pos2(max_right, hud_bottom),
            );

            // Derive all HUD glass surface and ink colors from the active theme palette `p`.
            let hud_bg = Color32::from_rgba_unmultiplied(
                p.panel.r(),
                p.panel.g(),
                p.panel.b(),
                if dark { 224 } else { 236 },
            );
            let hud_border = Color32::from_rgba_unmultiplied(
                p.border.r(),
                p.border.g(),
                p.border.b(),
                if dark { 200 } else { 210 },
            );
            let hud_text = p.ink_on(p.text, hud_bg);
            let hud_muted = p.ink_on(p.muted, hud_bg);
            let hud_accent = p.ink_on(p.accent, hud_bg);
            let hud_active_bg = Color32::from_rgba_unmultiplied(
                p.accent.r(),
                p.accent.g(),
                p.accent.b(),
                if dark { 38 } else { 28 },
            );
            let hud_hover_bg = Color32::from_rgba_unmultiplied(
                p.hover.r(),
                p.hover.g(),
                p.hover.b(),
                if dark { 150 } else { 175 },
            );

            let pct = (scale * 100.0_f32).round().max(1.0_f32) as u32;
            let is_fit = self.fit_mode && self.pan.length_sq() < 4.0_f32;
            let mut hud_changed = false;

            let graph_default_dir = match &self.diagram.model {
                DiagramModel::Graph(g) => g.default_dir,
                _ => LayoutDir::TB,
            };

            let hud_resp = ui.scope_builder(
                UiBuilder::new()
                    .id_salt("diagram-canvas-hud")
                    .max_rect(hud_max)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    {
                        let w = &mut ui.visuals_mut().widgets;
                        w.hovered.weak_bg_fill = hud_hover_bg;
                        w.hovered.bg_fill = hud_hover_bg;
                        w.hovered.bg_stroke = Stroke::NONE;
                        w.active.weak_bg_fill = hud_active_bg;
                        w.active.bg_fill = hud_active_bg;
                        w.active.bg_stroke = Stroke::NONE;
                    }
                    egui::Frame::new()
                        .fill(hud_bg)
                        .stroke(Stroke::new(1.0_f32, hud_border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(7, 3))
                        .show(ui, |ui| {
                            ui.set_height(20.0_f32);
                            ui.spacing_mut().item_spacing = egui::vec2(2.0_f32, 0.0_f32);
                            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                            ui.spacing_mut().interact_size = egui::vec2(18.0_f32, 20.0_f32);

                            // [ − | 100% | + | Fit ]
                            if diagram_hud_btn(ui, "−", hud_text, false, hud_active_bg, true)
                                .on_hover_text("Zoom out")
                                .clicked()
                            {
                                self.fit_mode = false;
                                self.zoom = (scale / 1.2_f32).clamp(MIN_ZOOM, MAX_ZOOM);
                                hud_changed = true;
                            }
                            let zoom_lbl = format!("{pct}%");
                            if diagram_hud_btn(
                                ui,
                                &zoom_lbl,
                                if is_fit { hud_muted } else { hud_text },
                                false,
                                hud_active_bg,
                                true,
                            )
                            .on_hover_text("Click to set 100% scale · Scroll to zoom · Click an item to inspect")
                            .clicked()
                            {
                                self.fit_mode = false;
                                self.zoom = 1.0_f32;
                                hud_changed = true;
                            }
                            if diagram_hud_btn(ui, "+", hud_text, false, hud_active_bg, true)
                                .on_hover_text("Zoom in")
                                .clicked()
                            {
                                self.fit_mode = false;
                                self.zoom = (scale * 1.2_f32).clamp(MIN_ZOOM, MAX_ZOOM);
                                hud_changed = true;
                            }
                            if diagram_hud_btn(
                                ui,
                                "Fit",
                                if is_fit { hud_accent } else { hud_text },
                                is_fit,
                                hud_active_bg,
                                false,
                            )
                            .on_hover_text("Fit entire diagram inside canvas (double-click canvas)")
                            .clicked()
                            {
                                self.fit_mode = true;
                                self.pan = Vec2::ZERO;
                                hud_changed = true;
                            }

                            // [ TB/BT | LR/RL ] for graph flavor
                            if is_graph {
                                diagram_hud_divider(ui, hud_border);
                                let vert_dir = if graph_default_dir == LayoutDir::BT {
                                    LayoutDir::BT
                                } else {
                                    LayoutDir::TB
                                };
                                let horiz_dir = if graph_default_dir == LayoutDir::RL {
                                    LayoutDir::RL
                                } else {
                                    LayoutDir::LR
                                };
                                let vert_lbl = if vert_dir == LayoutDir::BT { "BT" } else { "TB" };
                                let horiz_lbl = if horiz_dir == LayoutDir::RL { "RL" } else { "LR" };
                                for (d, label, tip) in [
                                    (vert_dir, vert_lbl, "Vertical layered layout"),
                                    (horiz_dir, horiz_lbl, "Horizontal layered layout"),
                                ] {
                                    let active = self.diagram.dir == d;
                                    if diagram_hud_btn(
                                        ui,
                                        label,
                                        if active { hud_accent } else { hud_muted },
                                        active,
                                        hud_active_bg,
                                        true,
                                    )
                                    .on_hover_text(tip)
                                    .clicked()
                                    {
                                        self.set_dir(d);
                                        hud_changed = true;
                                    }
                                }
                            }
                        })
                        .response
                        .rect
                },
            );

            let actual_rect = hud_resp.inner;
            let width_shifted = prev_w.is_none_or(|w| (w - actual_rect.width()).abs() > 0.5_f32);
            self.prev_hud_rect = Some(actual_rect);
            if hud_changed || width_shifted {
                ui.ctx().request_repaint();
            }
        } else {
            self.prev_hud_rect = None;
        }

        // Floating corner inspector card for the selected node/participant/slice/task.
        if let (Some(sel_idx), Some(card_rect)) = (self.selected, inspector_card_rect) {
            self.show_inspector_card(ui, card_rect, sel_idx, p, dark);
        }
    }
}

fn paint_diagram_title(
    painter: &egui::Painter,
    canvas_rect: Rect,
    title: &str,
    top_right_inset: f32,
    p: theme::Palette,
    dark: bool,
) {
    let strip_h = 26.0_f32;
    let right_margin = if top_right_inset > 0.0_f32 {
        308.0_f32
    } else {
        16.0_f32
    };
    let max_w = (canvas_rect.width() - 16.0_f32 - right_margin).max(60.0_f32);
    let bg = Color32::from_rgba_unmultiplied(
        p.panel.r(),
        p.panel.g(),
        p.panel.b(),
        if dark { 216 } else { 232 },
    );
    let fg = p.ink_on(p.text, bg);
    let galley = fit_single_line_galley(
        painter,
        title,
        FontId::new(13.0_f32, theme::font_semibold()),
        fg,
        (max_w - 20.0_f32).max(40.0_f32),
    );
    let pill_w = (galley.size().x + 20.0_f32).min(max_w);
    let pill_h = (galley.size().y + 8.0_f32).min(strip_h);
    let center_x = if top_right_inset > 0.0_f32 {
        canvas_rect.left() + 12.0_f32 + pill_w * 0.5_f32
    } else {
        canvas_rect.center().x
    };
    let pill = Rect::from_center_size(
        egui::pos2(center_x, canvas_rect.top() + 16.0_f32),
        egui::vec2(pill_w, pill_h),
    );
    painter.rect_filled(pill, CornerRadius::same(7), bg);
    painter.rect_stroke(
        pill,
        CornerRadius::same(7),
        Stroke::new(0.85_f32, p.border),
        StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(
            pill.center().x - galley.size().x * 0.5_f32,
            pill.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_graph_model(
    painter: &egui::Painter,
    graph: &GraphModel,
    layout: &GraphLayout,
    to_screen: &impl Fn(Pos2) -> Pos2,
    rect_to_screen: &impl Fn(Rect) -> Rect,
    scale: f32,
    selected: Option<usize>,
    focus_node: Option<usize>,
    hovered_node: Option<usize>,
    hovered_edge: Option<usize>,
    search_hits: &[usize],
    p: theme::Palette,
    dark: bool,
) {
    let cluster_palette = [p.blue, p.green, p.accent, p.purple];

    let canvas_clip = painter.clip_rect();
    let node_screen_rects: Vec<Rect> = layout
        .nodes
        .iter()
        .map(|pn| rect_to_screen(pn.rect))
        .collect();

    // 1. Cluster containers
    for pc in &layout.clusters {
        let sr = rect_to_screen(pc.rect);
        let hue = cluster_palette[pc.cluster_idx % cluster_palette.len()];
        let fill = p
            .panel
            .lerp_to_gamma(hue, if dark { 0.14_f32 } else { 0.08_f32 });
        let stroke_col = hue.gamma_multiply(if dark { 0.55_f32 } else { 0.48_f32 });
        let radius = (8.0_f32 * scale).clamp(4.0_f32, 12.0_f32).round() as u8;
        painter.rect_filled(sr, CornerRadius::same(radius), fill);
        painter.rect_stroke(
            sr,
            CornerRadius::same(radius),
            Stroke::new((1.1_f32 * scale.sqrt()).clamp(0.85_f32, 1.5_f32), stroke_col),
            StrokeKind::Inside,
        );

        let pad_x = (10.0_f32 * scale).clamp(4.0_f32, 12.0_f32);
        let pad_y = (7.0_f32 * scale).clamp(2.0_f32, 9.0_f32);
        let header_band_h = (34.0_f32 * scale).min(sr.height());
        let header_clip = Rect::from_min_max(
            egui::pos2(sr.left() + 2.0_f32, sr.top() + 1.0_f32),
            egui::pos2(
                sr.right() - 2.0_f32,
                (sr.top() + header_band_h - 1.0_f32).min(sr.bottom() - 1.0_f32),
            ),
        )
        .intersect(canvas_clip);
        let avail_w = (sr.width() - pad_x * 2.0_f32).max(4.0_f32);
        let avail_h = (header_band_h - pad_y - 1.5_f32).max(4.0_f32);
        if header_clip.is_positive() && avail_w >= 10.0_f32 && avail_h >= 5.5_f32 {
            let title_col = p.ink_on(hue, fill);
            let mut group_font = (10.5_f32 * scale).clamp(7.0_f32, 16.0_f32);
            if group_font * 1.15_f32 > avail_h {
                group_font = (avail_h / 1.15_f32).clamp(5.5_f32, group_font);
            }
            let galley = fit_single_line_galley(
                painter,
                &graph.clusters[pc.cluster_idx].label,
                FontId::new(group_font, theme::font_mono_bold()),
                title_col,
                avail_w,
            );
            let text_y = sr.top()
                + ((header_band_h - galley.size().y) * 0.5_f32).max(pad_y * 0.5_f32);
            let header_painter = painter.with_clip_rect(header_clip);
            header_painter.galley(egui::pos2(sr.left() + pad_x, text_y), galley, title_col);
        }
    }

    // 2. Edge curves & arrowheads
    let incoming_col = p.ink(p.blue);
    let outgoing_col = p.ink(p.accent);
    let default_edge_col = p.muted.lerp_to_gamma(p.text, 0.25_f32);

    for pe in &layout.edges {
        let e = &graph.edges[pe.edge_idx];
        let is_outgoing = focus_node == Some(e.from);
        let is_incoming = focus_node == Some(e.to);
        let is_hovered_edge = hovered_edge == Some(pe.edge_idx);
        let is_related = is_outgoing || is_incoming || is_hovered_edge;
        let dimmed = focus_node.is_some() && !is_related;

        let col = if is_outgoing || is_hovered_edge {
            outgoing_col
        } else if is_incoming {
            incoming_col
        } else if dimmed {
            default_edge_col.gamma_multiply(0.32_f32)
        } else {
            default_edge_col
        };
        let base_w = match e.style {
            EdgeStyle::Thick => 2.5_f32,
            EdgeStyle::Solid | EdgeStyle::Dashed => 1.4_f32,
        };
        let width = (base_w * if is_related { 1.35_f32 } else { 1.0_f32 } * scale.sqrt())
            .clamp(0.9_f32, 4.0_f32);
        let stroke = Stroke::new(width, col);

        let screen_pts: Vec<Pos2> = pe.points.iter().map(|&pt| to_screen(pt)).collect();
        match e.style {
            EdgeStyle::Dashed => {
                let dash = (6.0_f32 * scale).clamp(3.0_f32, 12.0_f32);
                let gap = (4.5_f32 * scale).clamp(2.5_f32, 9.0_f32);
                painter.extend(Shape::dashed_line(&screen_pts, stroke, dash, gap));
            }
            EdgeStyle::Solid | EdgeStyle::Thick => {
                painter.add(Shape::line(screen_pts, stroke));
            }
        }

        let arrow_len = (9.5_f32 * scale.sqrt()).clamp(6.0_f32, 14.0_f32);
        if e.directed {
            paint_arrowhead(painter, to_screen(pe.arrow_tip), pe.arrow_dir, arrow_len, col);
        }
        if e.bidirectional {
            paint_arrowhead(painter, to_screen(pe.start_tip), pe.start_dir, arrow_len, col);
        }
    }

    // 3. Nodes
    for (ni, pn) in layout.nodes.iter().enumerate() {
        let node = &graph.nodes[ni];
        let sr = node_screen_rects[ni];
        let is_selected = selected == Some(ni);
        let is_hovered = hovered_node == Some(ni);
        let is_search_hit = !search_hits.is_empty() && search_hits.binary_search(&ni).is_ok();

        let shape_tint = match node.shape {
            NodeShape::Diamond => p.amber,
            NodeShape::Circle => p.green,
            NodeShape::Stadium => p.blue,
            NodeShape::Box => p.purple,
            NodeShape::Rounded => p.accent,
        };
        let fill = if is_selected {
            p.panel.lerp_to_gamma(p.accent, if dark { 0.28_f32 } else { 0.18_f32 })
        } else if is_hovered {
            p.hover
        } else {
            p.panel
                .lerp_to_gamma(shape_tint, if dark { 0.14_f32 } else { 0.08_f32 })
        };
        let border_col = if is_selected {
            p.accent
        } else if is_search_hit {
            p.amber
        } else if is_hovered {
            p.ink_on(shape_tint, p.plinth)
        } else {
            p.border.lerp_to_gamma(shape_tint, 0.35_f32)
        };
        let border_w = if is_selected || is_search_hit {
            2.0_f32
        } else if is_hovered {
            1.6_f32
        } else {
            (1.15_f32 * scale.sqrt()).clamp(0.85_f32, 1.4_f32)
        };
        let stroke = Stroke::new(border_w, border_col);

        match node.shape {
            NodeShape::Box => {
                painter.rect_filled(sr, CornerRadius::same(3), fill);
                painter.rect_stroke(sr, CornerRadius::same(3), stroke, StrokeKind::Inside);
            }
            NodeShape::Rounded => {
                let r = (8.0_f32 * scale).clamp(4.0_f32, 12.0_f32).round() as u8;
                painter.rect_filled(sr, CornerRadius::same(r), fill);
                painter.rect_stroke(sr, CornerRadius::same(r), stroke, StrokeKind::Inside);
            }
            NodeShape::Stadium => {
                let r = (sr.height() * 0.5_f32).clamp(6.0_f32, 32.0_f32).round() as u8;
                painter.rect_filled(sr, CornerRadius::same(r), fill);
                painter.rect_stroke(sr, CornerRadius::same(r), stroke, StrokeKind::Inside);
            }
            NodeShape::Circle => {
                let radius = sr.width().min(sr.height()) * 0.5_f32;
                painter.circle_filled(sr.center(), radius, fill);
                painter.circle_stroke(sr.center(), radius, stroke);
            }
            NodeShape::Diamond => {
                let c = sr.center();
                let pts = vec![
                    egui::pos2(c.x, sr.top()),
                    egui::pos2(sr.right(), c.y),
                    egui::pos2(c.x, sr.bottom()),
                    egui::pos2(sr.left(), c.y),
                ];
                painter.add(Shape::convex_polygon(pts, fill, stroke));
            }
        }

        let clip_rect = sr.shrink(2.0_f32).intersect(canvas_clip);
        if !clip_rect.is_positive() || sr.width() < 12.0_f32 || sr.height() < 8.0_f32 {
            continue;
        }
        let (inner_w, inner_h) = match node.shape {
            NodeShape::Diamond => (
                (sr.width() * 0.68_f32 - 4.0_f32).max(4.0_f32),
                (sr.height() * 0.62_f32 - 4.0_f32).max(4.0_f32),
            ),
            NodeShape::Circle => (
                (sr.width() * 0.78_f32 - 4.0_f32).max(4.0_f32),
                (sr.height() * 0.78_f32 - 4.0_f32).max(4.0_f32),
            ),
            NodeShape::Stadium => (
                (sr.width() - (sr.height() * 0.35_f32).max(8.0_f32)).max(4.0_f32),
                (sr.height() - 4.0_f32).max(4.0_f32),
            ),
            NodeShape::Box | NodeShape::Rounded => (
                (sr.width() - 6.0_f32).max(4.0_f32),
                (sr.height() - 4.0_f32).max(4.0_f32),
            ),
        };

        let text_col = p.ink_on(p.text, fill);
        let mut node_font = (12.0_f32 * scale).clamp(7.0_f32, 20.0_f32);
        let node_family = if is_selected {
            theme::font_semibold()
        } else {
            theme::font_medium()
        };
        let mut galleys: Vec<Arc<egui::Galley>> = pn
            .lines
            .iter()
            .map(|line| {
                painter.layout_no_wrap(
                    line.clone(),
                    FontId::new(node_font, node_family.clone()),
                    text_col,
                )
            })
            .collect();
        let max_w = galleys.iter().map(|g| g.size().x).fold(0.0_f32, f32::max);
        let line_h_raw = galleys
            .iter()
            .map(|g| g.size().y)
            .fold(node_font * 1.2_f32, f32::max);
        let total_h_raw = line_h_raw * pn.lines.len() as f32;

        if max_w > inner_w || total_h_raw > inner_h {
            let fit_w = if max_w > 0.1_f32 {
                inner_w / max_w
            } else {
                1.0_f32
            };
            let fit_h = if total_h_raw > 0.1_f32 {
                inner_h / total_h_raw
            } else {
                1.0_f32
            };
            let adjusted = (node_font * fit_w.min(fit_h)).clamp(5.0_f32, node_font);
            if (adjusted - node_font).abs() > 0.15_f32 {
                node_font = adjusted;
                galleys = pn
                    .lines
                    .iter()
                    .map(|line| {
                        fit_single_line_galley(
                            painter,
                            line,
                            FontId::new(node_font, node_family.clone()),
                            text_col,
                            inner_w,
                        )
                    })
                    .collect();
            } else if max_w > inner_w {
                galleys = pn
                    .lines
                    .iter()
                    .map(|line| {
                        fit_single_line_galley(
                            painter,
                            line,
                            FontId::new(node_font, node_family.clone()),
                            text_col,
                            inner_w,
                        )
                    })
                    .collect();
            }
        }

        let line_h = galleys
            .iter()
            .map(|g| g.size().y)
            .fold(node_font * 1.2_f32, f32::max);
        let total_h = line_h * galleys.len() as f32;
        let top_y = sr.center().y - total_h * 0.5_f32;
        let text_painter = painter.with_clip_rect(clip_rect);
        for (li, galley) in galleys.into_iter().enumerate() {
            let sz = galley.size();
            let pos = egui::pos2(
                sr.center().x - sz.x * 0.5_f32,
                top_y + li as f32 * line_h + (line_h - sz.y) * 0.5_f32,
            );
            text_painter.galley(pos, galley, text_col);
        }
    }

    // 4. Edge label pills
    let mut placed_pills: Vec<Rect> = Vec::new();
    for pass_focused in [false, true] {
        for pe in &layout.edges {
            let e = &graph.edges[pe.edge_idx];
            let Some(lbl) = &e.label else {
                continue;
            };
            let is_outgoing = focus_node == Some(e.from);
            let is_incoming = focus_node == Some(e.to);
            let is_hovered_edge = hovered_edge == Some(pe.edge_idx);
            let is_related = is_outgoing || is_incoming || is_hovered_edge;
            if is_related != pass_focused {
                continue;
            }
            if scale < 0.55_f32 && !is_related {
                continue;
            }
            let dimmed = focus_node.is_some() && !is_related;
            let zoom_fade = if is_related {
                1.0_f32
            } else {
                ((scale - 0.55_f32) / 0.15_f32).clamp(0.55_f32, 1.0_f32)
            };
            let col = if is_outgoing || is_hovered_edge {
                outgoing_col
            } else if is_incoming {
                incoming_col
            } else if dimmed {
                default_edge_col.gamma_multiply(0.32_f32)
            } else {
                default_edge_col
            };

            let edge_font = if is_related {
                (10.5_f32 * scale).clamp(9.5_f32, 15.0_f32)
            } else {
                (10.0_f32 * scale).clamp(7.0_f32, 15.0_f32)
            };
            let bg_alpha = if dimmed {
                0.65_f32 * zoom_fade
            } else {
                0.96_f32 * zoom_fade
            };
            let bg = p.panel.gamma_multiply(bg_alpha);
            let base_fg = p.ink_on(if is_related { col } else { p.text }, p.panel);
            let fg = if zoom_fade < 0.99_f32 {
                base_fg.gamma_multiply(zoom_fade)
            } else {
                base_fg
            };
            let display_lbl = if !is_related && scale < 0.72_f32 && lbl.chars().count() > 14 {
                truncate_toolbar_title(lbl, 14)
            } else {
                lbl.clone()
            };
            let galley =
                painter.layout_no_wrap(display_lbl, FontId::proportional(edge_font), fg);
            let pad_x = if is_related {
                (8.5_f32 * scale).clamp(6.0_f32, 11.0_f32)
            } else {
                (7.5_f32 * scale).clamp(4.0_f32, 10.0_f32)
            };
            let pad_y = if is_related {
                (4.0_f32 * scale).clamp(3.0_f32, 5.5_f32)
            } else {
                (3.5_f32 * scale).clamp(2.0_f32, 5.0_f32)
            };
            let pill_size = galley.size() + egui::vec2(pad_x, pad_y);

            let mid = to_screen(pe.label_pos);
            let mut candidates = Vec::with_capacity(7);
            candidates.push(mid);
            if pe.points.len() >= 16 {
                candidates.push(to_screen(pe.points[pe.points.len() / 3]));
                candidates.push(to_screen(pe.points[(pe.points.len() * 2) / 3]));
                let mid_idx = pe.points.len() / 2;
                let tang = (to_screen(pe.points[mid_idx + 1])
                    - to_screen(pe.points[mid_idx - 1]))
                .normalized();
                if tang.length_sq() > 0.25_f32 {
                    let norm = egui::vec2(-tang.y, tang.x);
                    let nudge = pill_size.y * 0.75_f32 + 5.0_f32;
                    candidates.push(mid + norm * nudge);
                    candidates.push(mid - norm * nudge);
                }
                candidates.push(to_screen(pe.points[pe.points.len() / 4]));
                candidates.push(to_screen(pe.points[(pe.points.len() * 3) / 4]));
            }

            let mut chosen_pill: Option<Rect> = None;
            for &cand in &candidates {
                let cand_rect = Rect::from_center_size(cand, pill_size);
                let hits_pill = placed_pills
                    .iter()
                    .any(|r| r.expand(2.0_f32).intersects(cand_rect));
                let hits_node = node_screen_rects
                    .iter()
                    .any(|nr| nr.expand(2.0_f32).intersects(cand_rect));
                if !hits_pill && !hits_node {
                    chosen_pill = Some(cand_rect);
                    break;
                }
            }
            let Some(pill) = chosen_pill.or_else(|| {
                if is_related || scale >= 0.85_f32 {
                    Some(Rect::from_center_size(candidates[0], pill_size))
                } else {
                    None
                }
            }) else {
                continue;
            };

            placed_pills.push(pill);
            let pill_r = (4.0_f32 * scale).clamp(2.0_f32, 5.0_f32).round() as u8;
            let border_col = if is_related {
                col
            } else {
                p.border.gamma_multiply(zoom_fade)
            };
            painter.rect_filled(pill, CornerRadius::same(pill_r), bg);
            painter.rect_stroke(
                pill,
                CornerRadius::same(pill_r),
                Stroke::new(if is_related { 1.0_f32 } else { 0.75_f32 }, border_col),
                StrokeKind::Inside,
            );
            painter.galley(
                egui::pos2(
                    pill.center().x - galley.size().x * 0.5_f32,
                    pill.center().y - galley.size().y * 0.5_f32,
                ),
                galley,
                fg,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_sequence_model(
    painter: &egui::Painter,
    seq: &SequenceModel,
    layout: &SeqLayout,
    to_screen: &impl Fn(Pos2) -> Pos2,
    rect_to_screen: &impl Fn(Rect) -> Rect,
    scale: f32,
    selected: Option<usize>,
    focus_part: Option<usize>,
    hovered_part: Option<usize>,
    search_hits: &[usize],
    p: theme::Palette,
    dark: bool,
) {
    // 1. Control bands (`loop`, `alt`, `opt`, etc.) using pre-computed non-clipping band_rects
    for (bi, band) in seq.bands.iter().enumerate() {
        let Some(&world_r) = layout.band_rects.get(bi) else {
            continue;
        };
        if !world_r.is_positive() {
            continue;
        }
        let sr = rect_to_screen(world_r);
        let fill = p
            .panel
            .lerp_to_gamma(p.amber, if dark { 0.11_f32 } else { 0.07_f32 });
        painter.rect_filled(sr, 5, fill);
        painter.rect_stroke(
            sr,
            5,
            Stroke::new(1.0_f32, p.amber.gamma_multiply(0.55_f32)),
            StrokeKind::Inside,
        );
        let tag = if band.label.is_empty() {
            band.kind.clone()
        } else {
            format!("{} · {}", band.kind, band.label)
        };
        let fg = p.ink_on(p.amber, fill);
        let band_clip = sr.shrink(2.0_f32).intersect(painter.clip_rect());
        if band_clip.is_positive() {
            let band_font = (10.0_f32 * scale).clamp(7.0_f32, 15.0_f32);
            let pad_x = (8.0_f32 * scale).clamp(4.0_f32, 10.0_f32);
            let pad_y = (4.0_f32 * scale).clamp(2.0_f32, 6.0_f32);
            let galley = fit_single_line_galley(
                painter,
                &tag,
                FontId::new(band_font, theme::font_mono_bold()),
                fg,
                (sr.width() - pad_x * 2.0_f32).max(8.0_f32),
            );
            painter
                .with_clip_rect(band_clip)
                .galley(egui::pos2(sr.left() + pad_x, sr.top() + pad_y), galley, fg);
        }
    }

    // 2. Vertical dashed lifelines
    for (pi, &px) in layout.participant_x.iter().enumerate() {
        let active = focus_part == Some(pi);
        let col = if active {
            p.accent
        } else {
            p.border.lerp_to_gamma(p.muted, 0.35_f32)
        };
        let top = to_screen(egui::pos2(px, layout.lifeline_top));
        let bot = to_screen(egui::pos2(px, layout.lifeline_bottom));
        let dash = (6.0_f32 * scale).clamp(3.0_f32, 12.0_f32);
        let gap = (5.0_f32 * scale).clamp(2.5_f32, 10.0_f32);
        painter.extend(Shape::dashed_line(
            &[top, bot],
            Stroke::new(if active { 1.6_f32 } else { 1.1_f32 }, col),
            dash,
            gap,
        ));
    }

    // 3. Messages
    let out_col = p.ink(p.accent);
    let in_col = p.ink(p.blue);
    for (mi, msg) in seq.messages.iter().enumerate() {
        let y = layout.row_y[mi];
        let x_from = layout.participant_x[msg.from];
        let x_to = layout.participant_x[msg.to];

        let is_out = focus_part == Some(msg.from);
        let is_in = focus_part == Some(msg.to);
        let related = is_out || is_in;
        let dimmed = focus_part.is_some() && !related;
        let col = if is_out {
            out_col
        } else if is_in {
            in_col
        } else if dimmed {
            p.muted.gamma_multiply(0.35_f32)
        } else {
            p.text.gamma_multiply(0.86_f32)
        };
        let stroke = Stroke::new(if related { 1.85_f32 } else { 1.3_f32 }, col);
        let arrow_len = (9.0_f32 * scale.sqrt()).clamp(6.0_f32, 13.0_f32);

        let label_anchor = if msg.from == msg.to {
            let p0 = to_screen(egui::pos2(x_from, y - 6.0_f32));
            let p1 = to_screen(egui::pos2(x_from + 46.0_f32, y - 6.0_f32));
            let p2 = to_screen(egui::pos2(x_from + 46.0_f32, y + 12.0_f32));
            let p3 = to_screen(egui::pos2(x_from, y + 12.0_f32));
            if msg.dashed {
                painter.extend(Shape::dashed_line(&[p0, p1, p2, p3], stroke, 5.0_f32, 4.0_f32));
            } else {
                painter.add(Shape::line(vec![p0, p1, p2, p3], stroke));
            }
            paint_arrowhead(painter, p3, egui::vec2(-1.0_f32, 0.0_f32), arrow_len, col);
            if msg.bidirectional {
                paint_arrowhead(painter, p0, egui::vec2(-1.0_f32, 0.0_f32), arrow_len, col);
            }
            egui::pos2(p1.x + 6.0_f32, (p1.y + p2.y) * 0.5_f32)
        } else {
            let a = to_screen(egui::pos2(x_from, y));
            let b = to_screen(egui::pos2(x_to, y));
            if msg.dashed {
                painter.extend(Shape::dashed_line(&[a, b], stroke, 6.0_f32, 4.0_f32));
            } else {
                painter.line_segment([a, b], stroke);
            }
            let dir = if b.x >= a.x {
                egui::vec2(1.0_f32, 0.0_f32)
            } else {
                egui::vec2(-1.0_f32, 0.0_f32)
            };
            if msg.cross_end {
                let s = arrow_len * 0.5_f32;
                painter.line_segment([b - egui::vec2(s, s), b + egui::vec2(s, s)], stroke);
                painter.line_segment([b - egui::vec2(s, -s), b + egui::vec2(s, -s)], stroke);
            } else if msg.async_arrow {
                let back = b - dir * arrow_len;
                let wing = egui::vec2(-dir.y, dir.x) * (arrow_len * 0.45_f32);
                painter.line_segment([b, back + wing], stroke);
                painter.line_segment([b, back - wing], stroke);
            } else {
                paint_arrowhead(painter, b, dir, arrow_len, col);
                if msg.bidirectional {
                    paint_arrowhead(painter, a, -dir, arrow_len, col);
                }
            }
            egui::pos2((a.x + b.x) * 0.5_f32, a.y - 10.0_f32 * scale.clamp(0.7_f32, 1.2_f32))
        };

        let display_msg = if seq.autonumber {
            format!("{}. {}", mi + 1, msg.label)
        } else {
            msg.label.clone()
        };
        if !display_msg.trim().is_empty() && (scale >= 0.55_f32 || related) {
            let font_sz = (10.0_f32 * scale).clamp(7.0_f32, 15.0_f32);
            let pill_bg = p.panel.gamma_multiply(if dimmed { 0.65_f32 } else { 0.94_f32 });
            let fg = p.ink_on(if related { col } else { p.text }, pill_bg);
            let galley =
                painter.layout_no_wrap(display_msg, FontId::proportional(font_sz), fg);
            let pad_x = (8.0_f32 * scale).clamp(4.0_f32, 10.0_f32);
            let pad_y = (4.0_f32 * scale).clamp(2.0_f32, 5.0_f32);
            let pill = if msg.from == msg.to {
                Rect::from_min_size(
                    egui::pos2(
                        label_anchor.x,
                        label_anchor.y - (galley.size().y + pad_y) * 0.5_f32,
                    ),
                    galley.size() + egui::vec2(pad_x, pad_y),
                )
            } else {
                Rect::from_center_size(label_anchor, galley.size() + egui::vec2(pad_x, pad_y))
            };
            painter.rect_filled(pill, 4, pill_bg);
            painter.galley(
                egui::pos2(
                    pill.left() + pad_x * 0.5_f32,
                    pill.center().y - galley.size().y * 0.5_f32,
                ),
                galley,
                fg,
            );
        }
    }

    // 4. Notes (using pre-laid-out non-colliding `layout.note_rects`)
    for (ni, note) in seq.notes.iter().enumerate() {
        let Some(&world_nr) = layout.note_rects.get(ni) else {
            continue;
        };
        if !world_nr.is_positive() {
            continue;
        }
        let nr = rect_to_screen(world_nr);
        let fill = p
            .panel
            .lerp_to_gamma(p.amber, if dark { 0.22_f32 } else { 0.16_f32 });
        let fg = p.ink_on(p.text, fill);
        painter.rect_filled(nr, 4, fill);
        painter.rect_stroke(nr, 4, Stroke::new(0.85_f32, p.amber), StrokeKind::Inside);

        let clip = nr.shrink(2.0_f32).intersect(painter.clip_rect());
        if clip.is_positive() && nr.width() >= 14.0_f32 {
            let font_sz = (10.0_f32 * scale).clamp(6.5_f32, 14.5_f32);
            let inner_w = (nr.width() - 8.0_f32).max(6.0_f32);
            let lines: Vec<&str> = note.text.lines().collect();
            let galleys: Vec<Arc<egui::Galley>> = lines
                .iter()
                .map(|l| fit_single_line_galley(painter, l, FontId::proportional(font_sz), fg, inner_w))
                .collect();
            let line_h = galleys
                .iter()
                .map(|g| g.size().y)
                .fold(font_sz * 1.2_f32, f32::max);
            let total_h = line_h * galleys.len().max(1) as f32;
            let top_y = nr.center().y - total_h * 0.5_f32;
            let note_painter = painter.with_clip_rect(clip);
            for (li, g) in galleys.into_iter().enumerate() {
                note_painter.galley(
                    egui::pos2(
                        nr.center().x - g.size().x * 0.5_f32,
                        top_y + li as f32 * line_h + (line_h - g.size().y) * 0.5_f32,
                    ),
                    g,
                    fg,
                );
            }
        }
    }

    // 5. Participant header & footer boxes
    for (pi, part) in seq.participants.iter().enumerate() {
        let is_sel = selected == Some(pi);
        let is_hov = hovered_part == Some(pi);
        let is_hit = !search_hits.is_empty() && search_hits.binary_search(&pi).is_ok();
        let fill = if is_sel {
            p.panel.lerp_to_gamma(p.accent, if dark { 0.28_f32 } else { 0.18_f32 })
        } else if is_hov {
            p.hover
        } else {
            p.panel
        };
        let stroke = Stroke::new(
            if is_sel || is_hit { 2.0_f32 } else { 1.2_f32 },
            if is_sel {
                p.accent
            } else if is_hit {
                p.amber
            } else {
                p.border
            },
        );
        let fg = p.ink_on(p.text, fill);
        let base_font_sz = (12.0_f32 * scale).clamp(7.0_f32, 20.0_f32);
        let display = if part.is_actor {
            format!("◉ {}", part.label)
        } else {
            part.label.clone()
        };
        let seq_clip = painter.clip_rect();
        for r in [layout.header_rects[pi], layout.footer_rects[pi]] {
            let sr = rect_to_screen(r);
            painter.rect_filled(sr, 6, fill);
            painter.rect_stroke(sr, 6, stroke, StrokeKind::Inside);
            let clip_rect = sr.shrink(2.0_f32).intersect(seq_clip);
            if clip_rect.is_positive() && sr.width() >= 12.0_f32 && sr.height() >= 8.0_f32 {
                let inner_w = (sr.width() - 6.0_f32).max(4.0_f32);
                let part_family = if is_sel {
                    theme::font_semibold()
                } else {
                    theme::font_medium()
                };
                let mut font_sz = base_font_sz;
                let mut galley = painter.layout_no_wrap(
                    display.clone(),
                    FontId::new(font_sz, part_family.clone()),
                    fg,
                );
                if galley.size().x > inner_w {
                    let fit = (inner_w / galley.size().x.max(0.1_f32)).min(1.0_f32);
                    font_sz = (font_sz * fit).clamp(5.0_f32, font_sz);
                    galley = fit_single_line_galley(
                        painter,
                        &display,
                        FontId::new(font_sz, part_family),
                        fg,
                        inner_w,
                    );
                }
                let pos = egui::pos2(
                    sr.center().x - galley.size().x * 0.5_f32,
                    sr.center().y - galley.size().y * 0.5_f32,
                );
                painter.with_clip_rect(clip_rect).galley(pos, galley, fg);
            }
        }
    }
}

fn pie_palette(p: theme::Palette) -> [Color32; 8] {
    [
        p.blue,
        p.green,
        p.amber,
        p.accent,
        p.purple,
        p.teal,
        p.coral,
        p.blue.lerp_to_gamma(p.muted, 0.35_f32),
    ]
}

#[allow(clippy::too_many_arguments)]
fn paint_pie_model(
    painter: &egui::Painter,
    pie: &PieModel,
    layout: &PieLayout,
    to_screen: &impl Fn(Pos2) -> Pos2,
    rect_to_screen: &impl Fn(Rect) -> Rect,
    scale: f32,
    selected: Option<usize>,
    hovered: Option<usize>,
    search_hits: &[usize],
    p: theme::Palette,
    dark: bool,
) {
    let pal = pie_palette(p);
    let total: f64 = pie.slices.iter().map(|s| s.value).sum::<f64>().max(1e-9);
    let base_center = to_screen(layout.center);
    let radius = layout.radius * scale;
    let divider_stroke = Stroke::new((1.6_f32 * scale.sqrt()).clamp(1.0_f32, 2.4_f32), p.plinth);

    // 1. Vector sectors rendered via exact triangle-fan Mesh (supports any angle up to 360°!)
    for (idx, (slice, &(a0, a1))) in pie.slices.iter().zip(layout.slice_angles.iter()).enumerate() {
        let is_sel = selected == Some(idx);
        let is_hov = hovered == Some(idx);
        let is_hit = !search_hits.is_empty() && search_hits.binary_search(&idx).is_ok();
        let base_col = pal[idx % pal.len()];
        let fill = if is_sel || is_hov {
            base_col
        } else {
            p.panel
                .lerp_to_gamma(base_col, if dark { 0.80_f32 } else { 0.78_f32 })
        };

        let mid_ang = (a0 + a1) * 0.5_f32;
        let pop = if is_sel {
            8.0_f32 * scale
        } else if is_hov || is_hit {
            4.5_f32 * scale
        } else {
            0.0_f32
        };
        let c = base_center + egui::vec2(mid_ang.cos(), mid_ang.sin()) * pop;
        let sweep = (a1 - a0).max(0.001_f32);
        let steps = ((sweep * 22.0_f32).ceil() as usize).clamp(4, 72);

        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(c, fill);
        let mut arc_pts = Vec::with_capacity(steps + 1);
        for s in 0..=steps {
            let ang = a0 + sweep * (s as f32 / steps as f32);
            let pt = c + egui::vec2(ang.cos(), ang.sin()) * radius;
            mesh.colored_vertex(pt, fill);
            arc_pts.push(pt);
        }
        for s in 0..steps {
            mesh.add_triangle(0, (s + 1) as u32, (s + 2) as u32);
        }
        painter.add(Shape::mesh(mesh));

        // Clean sector border dividers
        if pie.slices.len() > 1 {
            if let (Some(&first), Some(&last)) = (arc_pts.first(), arc_pts.last()) {
                painter.line_segment([c, first], divider_stroke);
                painter.line_segment([c, last], divider_stroke);
            }
        }
        if is_sel || is_hit {
            let ring_col = if is_sel { p.accent } else { p.amber };
            painter.add(Shape::line(arc_pts, Stroke::new(2.2_f32, ring_col)));
        }

        // Percentage callout inside sectors >= 7%
        let pct = (slice.value / total) * 100.0;
        if pct >= 7.0 && radius >= 44.0_f32 {
            let lbl_pos = c + egui::vec2(mid_ang.cos(), mid_ang.sin()) * (radius * 0.62_f32);
            let fg = p.ink_on(p.text, fill);
            let lbl = format!("{pct:.0}%");
            painter.text(
                lbl_pos,
                egui::Align2::CENTER_CENTER,
                lbl,
                FontId::new((11.0_f32 * scale).clamp(7.5_f32, 15.0_f32), theme::font_mono_bold()),
                fg,
            );
        }
    }

    // Subtle crisp outer ring
    painter.circle_stroke(
        base_center,
        radius,
        Stroke::new((1.0_f32 * scale.sqrt()).clamp(0.8_f32, 1.5_f32), p.border),
    );

    // 2. Right-side legend rows
    let clip = painter.clip_rect();
    for (idx, slice) in pie.slices.iter().enumerate() {
        let Some(&wr) = layout.legend_rects.get(idx) else {
            continue;
        };
        let sr = rect_to_screen(wr);
        let is_sel = selected == Some(idx);
        let is_hov = hovered == Some(idx);
        let is_hit = !search_hits.is_empty() && search_hits.binary_search(&idx).is_ok();
        let swatch = pal[idx % pal.len()];

        let row_bg = if is_sel {
            p.panel.lerp_to_gamma(p.accent, if dark { 0.24_f32 } else { 0.16_f32 })
        } else if is_hov {
            p.hover
        } else {
            p.panel.lerp_to_gamma(swatch, if dark { 0.08_f32 } else { 0.05_f32 })
        };
        let border = if is_sel {
            Stroke::new(1.5_f32, p.accent)
        } else if is_hit {
            Stroke::new(1.5_f32, p.amber)
        } else {
            Stroke::new(0.75_f32, p.hairline)
        };
        painter.rect_filled(sr, CornerRadius::same(5), row_bg);
        painter.rect_stroke(sr, CornerRadius::same(5), border, StrokeKind::Inside);

        let row_clip = sr.shrink(2.0_f32).intersect(clip);
        if !row_clip.is_positive() || sr.width() < 24.0_f32 {
            continue;
        }
        let rp = painter.with_clip_rect(row_clip);
        let dot_r = (4.5_f32 * scale).clamp(3.0_f32, 6.0_f32);
        let dot_x = sr.left() + (10.0_f32 * scale).clamp(6.0_f32, 12.0_f32);
        rp.circle_filled(egui::pos2(dot_x, sr.center().y), dot_r, swatch);

        let pct = (slice.value / total) * 100.0;
        let metric_s = if pie.show_data {
            format!("{} ({pct:.1}%)", format_pie_value(slice.value))
        } else {
            format!("{pct:.1}%")
        };
        let font_sz = (11.0_f32 * scale).clamp(7.5_f32, 14.5_f32);
        let metric_fg = p.ink_on(p.muted, row_bg);
        let metric_g = rp.layout_no_wrap(metric_s, FontId::monospace((font_sz - 0.5).max(7.0)), metric_fg);
        let pad_r = (8.0_f32 * scale).clamp(4.0_f32, 10.0_f32);
        let metric_x = sr.right() - pad_r - metric_g.size().x;
        rp.galley(
            egui::pos2(metric_x, sr.center().y - metric_g.size().y * 0.5_f32),
            metric_g,
            metric_fg,
        );

        let lbl_x = dot_x + dot_r + (7.0_f32 * scale).clamp(4.0_f32, 9.0_f32);
        let max_lbl_w = (metric_x - lbl_x - 6.0_f32).max(12.0_f32);
        let lbl_fg = p.ink_on(p.text, row_bg);
        let lbl_g = fit_single_line_galley(
            painter,
            &slice.label,
            FontId::proportional(font_sz),
            lbl_fg,
            max_lbl_w,
        );
        rp.galley(
            egui::pos2(lbl_x, sr.center().y - lbl_g.size().y * 0.5_f32),
            lbl_g,
            lbl_fg,
        );
    }
}

fn format_pie_value(v: f64) -> String {
    if (v - v.round()).abs() < 1e-4 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.2}")
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_timeline_model(
    painter: &egui::Painter,
    tl: &TimelineModel,
    layout: &TimelineLayout,
    to_screen: &impl Fn(Pos2) -> Pos2,
    rect_to_screen: &impl Fn(Rect) -> Rect,
    scale: f32,
    selected: Option<usize>,
    hovered: Option<usize>,
    search_hits: &[usize],
    p: theme::Palette,
    dark: bool,
) {
    let sec_palette = [p.blue, p.teal, p.purple, p.accent, p.green];
    let clip = painter.clip_rect();

    // 1. Section background bands & headers
    for sb in &layout.section_bands {
        let sr = rect_to_screen(sb.rect);
        let hue = sec_palette[sb.section_idx % sec_palette.len()];
        let band_bg = p
            .panel
            .lerp_to_gamma(hue, if dark { 0.08_f32 } else { 0.045_f32 });
        let hdr_h = (24.0_f32 * scale).min(sr.height());
        let hdr_bg = p
            .panel
            .lerp_to_gamma(hue, if dark { 0.16_f32 } else { 0.10_f32 });
        painter.rect_filled(sr, CornerRadius::same(6), band_bg);
        let hdr_rect = Rect::from_min_max(sr.min, egui::pos2(sr.right(), sr.top() + hdr_h));
        painter.rect_filled(
            hdr_rect,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            hdr_bg,
        );
        painter.rect_stroke(
            sr,
            CornerRadius::same(6),
            Stroke::new(0.85_f32, hue.gamma_multiply(0.35_f32)),
            StrokeKind::Inside,
        );
        if let Some(sec_name) = tl.sections.get(sb.section_idx) {
            let fg = p.ink_on(hue, hdr_bg);
            let hclip = hdr_rect.shrink(2.0_f32).intersect(clip);
            if hclip.is_positive() {
                let g = fit_single_line_galley(
                    painter,
                    sec_name,
                    FontId::new(
                        (10.5_f32 * scale).clamp(7.0_f32, 14.0_f32),
                        theme::font_mono_bold(),
                    ),
                    fg,
                    (hdr_rect.width() - 16.0_f32).max(12.0_f32),
                );
                painter.with_clip_rect(hclip).galley(
                    egui::pos2(hdr_rect.left() + 8.0_f32 * scale.clamp(0.6, 1.2), hdr_rect.center().y - g.size().y * 0.5_f32),
                    g,
                    fg,
                );
            }
        }
    }

    // 2. Top time axis bar & vertical grid hairlines
    let axis_y_screen = to_screen(egui::pos2(layout.track_left, layout.axis_y)).y;
    let track_l_screen = to_screen(egui::pos2(layout.track_left, layout.axis_y)).x;
    let track_r_screen = to_screen(egui::pos2(layout.track_right, layout.axis_y)).x;
    let grid_bot = layout
        .section_bands
        .last()
        .map(|b| rect_to_screen(b.rect).bottom())
        .unwrap_or(axis_y_screen + 100.0_f32);

    painter.line_segment(
        [
            egui::pos2(track_l_screen, axis_y_screen),
            egui::pos2(track_r_screen, axis_y_screen),
        ],
        Stroke::new(1.0_f32, p.border),
    );
    let tick_fg = p.ink_on(p.muted, p.plinth);
    let tick_font = FontId::monospace((10.0_f32 * scale).clamp(7.0_f32, 13.5_f32));
    for (wx, lbl) in &layout.tick_x {
        let sx = to_screen(egui::pos2(*wx, layout.axis_y)).x;
        painter.line_segment(
            [egui::pos2(sx, axis_y_screen), egui::pos2(sx, grid_bot)],
            Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32)),
        );
        painter.text(
            egui::pos2(sx, axis_y_screen - 6.0_f32 * scale.clamp(0.7, 1.2)),
            egui::Align2::CENTER_BOTTOM,
            lbl,
            tick_font.clone(),
            tick_fg,
        );
    }

    // 3. Task/Event rows & horizontal bars
    let lbl_font = FontId::proportional((11.0_f32 * scale).clamp(7.5_f32, 14.5_f32));
    let bar_font = FontId::proportional((10.0_f32 * scale).clamp(7.0_f32, 13.5_f32));
    for (idx, item) in tl.items.iter().enumerate() {
        let row_sr = rect_to_screen(layout.row_rects[idx]);
        let bar_sr = rect_to_screen(layout.item_rects[idx]);
        let is_sel = selected == Some(idx);
        let is_hov = hovered == Some(idx);
        let is_hit = !search_hits.is_empty() && search_hits.binary_search(&idx).is_ok();

        if is_sel || is_hov {
            let row_hl = if is_sel {
                p.accent.gamma_multiply(if dark { 0.16_f32 } else { 0.11_f32 })
            } else {
                p.hover.gamma_multiply(0.65_f32)
            };
            painter.rect_filled(row_sr, CornerRadius::same(3), row_hl);
        }

        // Left label column
        let lbl_rect = Rect::from_min_max(
            egui::pos2(row_sr.left() + 8.0_f32 * scale.clamp(0.6, 1.2), row_sr.top()),
            egui::pos2((track_l_screen - 8.0_f32).max(row_sr.left() + 16.0_f32), row_sr.bottom()),
        );
        let lbl_clip = lbl_rect.intersect(clip);
        if lbl_clip.is_positive() && lbl_rect.width() >= 14.0_f32 {
            let fg = if is_sel {
                p.ink_on(p.accent, p.panel)
            } else {
                p.ink_on(p.text, p.panel)
            };
            let g = fit_single_line_galley(painter, &item.label, lbl_font.clone(), fg, lbl_rect.width());
            painter.with_clip_rect(lbl_clip).galley(
                egui::pos2(lbl_rect.left(), lbl_rect.center().y - g.size().y * 0.5_f32),
                g,
                fg,
            );
        }

        let bar_hue = match item.status {
            TaskStatus::Done => p.green,
            TaskStatus::Active => p.blue,
            TaskStatus::Crit => p.coral,
            TaskStatus::Milestone => p.amber,
            TaskStatus::Normal => sec_palette[item.section_idx % sec_palette.len()],
        };
        let bar_fill = p
            .panel
            .lerp_to_gamma(bar_hue, if dark { 0.72_f32 } else { 0.76_f32 });
        let bar_stroke = if is_sel {
            Stroke::new(2.0_f32, p.accent)
        } else if is_hit {
            Stroke::new(2.0_f32, p.amber)
        } else {
            Stroke::new(1.0_f32, bar_hue)
        };

        if item.status == TaskStatus::Milestone {
            let c = bar_sr.center();
            let rad = (bar_sr.height() * 0.48_f32).clamp(5.0_f32, 12.0_f32);
            let pts = vec![
                egui::pos2(c.x, c.y - rad),
                egui::pos2(c.x + rad, c.y),
                egui::pos2(c.x, c.y + rad),
                egui::pos2(c.x - rad, c.y),
            ];
            painter.add(Shape::convex_polygon(pts, bar_fill, bar_stroke));
            let tag_fg = p.ink_on(p.text, p.panel);
            painter.text(
                egui::pos2(c.x + rad + 6.0_f32, c.y),
                egui::Align2::LEFT_CENTER,
                &item.label,
                bar_font.clone(),
                tag_fg,
            );
        } else {
            let r = (5.0_f32 * scale).clamp(3.0_f32, 7.0_f32).round() as u8;
            painter.rect_filled(bar_sr, CornerRadius::same(r), bar_fill);
            painter.rect_stroke(bar_sr, CornerRadius::same(r), bar_stroke, StrokeKind::Inside);

            let inner_text = if tl.is_gantt && !item.range_text.is_empty() {
                item.range_text.as_str()
            } else {
                item.label.as_str()
            };
            if bar_sr.width() >= 48.0_f32 {
                let bclip = bar_sr.shrink(3.0_f32).intersect(clip);
                if bclip.is_positive() {
                    let bfg = p.ink_on(p.text, bar_fill);
                    let g = fit_single_line_galley(
                        painter,
                        inner_text,
                        bar_font.clone(),
                        bfg,
                        (bar_sr.width() - 8.0_f32).max(10.0_f32),
                    );
                    painter.with_clip_rect(bclip).galley(
                        egui::pos2(
                            bar_sr.center().x - g.size().x * 0.5_f32,
                            bar_sr.center().y - g.size().y * 0.5_f32,
                        ),
                        g,
                        bfg,
                    );
                }
            }
        }
    }
}

impl DiagramView {
    fn show_inspector_card(
        &mut self,
        ui: &mut Ui,
        card_rect: Rect,
        sel_idx: usize,
        p: theme::Palette,
        dark: bool,
    ) {
        let mut next_selection = self.selected;
        ui.scope_builder(
            UiBuilder::new()
                .id_salt(("diagram-node-inspector", sel_idx))
                .max_rect(card_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                let frame = egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width((card_rect.width() - 22.0_f32).max(120.0_f32));
                        match &self.diagram.model {
                            DiagramModel::Graph(g) => {
                                let Some(node) = g.nodes.get(sel_idx) else {
                                    next_selection = None;
                                    return;
                                };
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(
                                                node.label.replace('\n', " "),
                                                13.5_f32,
                                            )
                                            .color(p.ink_on(p.text, p.panel)),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").on_hover_text("Close").clicked()
                                            {
                                                next_selection = None;
                                            }
                                        },
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    diagram_pill(ui, &node.id, p.muted, p);
                                    diagram_pill(ui, node.shape.label(), p.accent, p);
                                    if let Some(cid) = node.cluster {
                                        if let Some(c) = g.clusters.get(cid) {
                                            diagram_pill(ui, &c.label, p.ink(p.blue), p);
                                        }
                                    }
                                });
                                if let Some(detail) = &node.detail {
                                    ui.add_space(4.0_f32);
                                    ui.label(
                                        RichText::new(detail)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                }
                                ui.separator();
                                let incoming: Vec<(usize, Option<&str>)> = g
                                    .edges
                                    .iter()
                                    .filter(|e| e.to == sel_idx)
                                    .map(|e| (e.from, e.label.as_deref()))
                                    .collect();
                                let outgoing: Vec<(usize, Option<&str>)> = g
                                    .edges
                                    .iter()
                                    .filter(|e| e.from == sel_idx)
                                    .map(|e| (e.to, e.label.as_deref()))
                                    .collect();
                                egui::ScrollArea::vertical()
                                    .id_salt(("diagram-inspector-scroll", sel_idx))
                                    .max_height((card_rect.height() - 104.0_f32).max(60.0_f32))
                                    .show(ui, |ui| {
                                        ui.label(
                                            design::semibold(
                                                format!("Incoming ({})", incoming.len()),
                                                11.5_f32,
                                            )
                                            .color(p.ink_on(p.blue, p.panel)),
                                        );
                                        if incoming.is_empty() {
                                            ui.weak("None");
                                        } else {
                                            for (src, lbl) in incoming {
                                                let name = g.nodes[src].label.replace('\n', " ");
                                                let text = match lbl {
                                                    Some(l) => format!("← {name} [{l}]"),
                                                    None => format!("← {name}"),
                                                };
                                                if ui.small_button(text).clicked() {
                                                    next_selection = Some(src);
                                                }
                                            }
                                        }
                                        ui.add_space(4.0_f32);
                                        ui.label(
                                            design::semibold(
                                                format!("Outgoing ({})", outgoing.len()),
                                                11.5_f32,
                                            )
                                            .color(p.ink_on(p.accent, p.panel)),
                                        );
                                        if outgoing.is_empty() {
                                            ui.weak("None");
                                        } else {
                                            for (dst, lbl) in outgoing {
                                                let name = g.nodes[dst].label.replace('\n', " ");
                                                let text = match lbl {
                                                    Some(l) => format!("→ {name} [{l}]"),
                                                    None => format!("→ {name}"),
                                                };
                                                if ui.small_button(text).clicked() {
                                                    next_selection = Some(dst);
                                                }
                                            }
                                        }
                                    });
                            }
                            DiagramModel::Sequence(seq) => {
                                let Some(part) = seq.participants.get(sel_idx) else {
                                    next_selection = None;
                                    return;
                                };
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&part.label, 13.5_f32)
                                                .color(p.ink_on(p.text, p.panel)),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").on_hover_text("Close").clicked()
                                            {
                                                next_selection = None;
                                            }
                                        },
                                    );
                                });
                                diagram_pill(
                                    ui,
                                    if part.is_actor { "Actor" } else { "Participant" },
                                    p.accent,
                                    p,
                                );
                                ui.separator();
                                let sent: Vec<(usize, &str)> = seq
                                    .messages
                                    .iter()
                                    .filter(|m| m.from == sel_idx)
                                    .map(|m| (m.to, m.label.as_str()))
                                    .collect();
                                let recv: Vec<(usize, &str)> = seq
                                    .messages
                                    .iter()
                                    .filter(|m| m.to == sel_idx)
                                    .map(|m| (m.from, m.label.as_str()))
                                    .collect();
                                egui::ScrollArea::vertical()
                                    .id_salt(("seq-inspector-scroll", sel_idx))
                                    .max_height((card_rect.height() - 96.0_f32).max(60.0_f32))
                                    .show(ui, |ui| {
                                        ui.label(
                                            design::semibold(
                                                format!("Sent ({})", sent.len()),
                                                11.5_f32,
                                            )
                                            .color(p.ink_on(p.accent, p.panel)),
                                        );
                                        for (to, msg) in sent {
                                            let target = &seq.participants[to].label;
                                            let text = if msg.is_empty() {
                                                format!("→ {target}")
                                            } else {
                                                format!("→ {target}: {msg}")
                                            };
                                            if ui.small_button(text).clicked() {
                                                next_selection = Some(to);
                                            }
                                        }
                                        ui.add_space(4.0_f32);
                                        ui.label(
                                            design::semibold(
                                                format!("Received ({})", recv.len()),
                                                11.5_f32,
                                            )
                                            .color(p.ink_on(p.blue, p.panel)),
                                        );
                                        for (from, msg) in recv {
                                            let src = &seq.participants[from].label;
                                            let text = if msg.is_empty() {
                                                format!("← {src}")
                                            } else {
                                                format!("← {src}: {msg}")
                                            };
                                            if ui.small_button(text).clicked() {
                                                next_selection = Some(from);
                                            }
                                        }
                                    });
                            }
                            DiagramModel::Pie(pie) => {
                                let Some(slice) = pie.slices.get(sel_idx) else {
                                    next_selection = None;
                                    return;
                                };
                                let total: f64 =
                                    pie.slices.iter().map(|s| s.value).sum::<f64>().max(1e-9);
                                let pct = (slice.value / total) * 100.0;
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&slice.label, 13.5_f32)
                                                .color(p.ink_on(p.text, p.panel)),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").on_hover_text("Close").clicked()
                                            {
                                                next_selection = None;
                                            }
                                        },
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    diagram_pill(ui, &format!("{pct:.1}%"), p.accent, p);
                                    diagram_pill(ui, &format_pie_value(slice.value), p.blue, p);
                                });
                            }
                            DiagramModel::Timeline(tl) => {
                                let Some(item) = tl.items.get(sel_idx) else {
                                    next_selection = None;
                                    return;
                                };
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&item.label, 13.5_f32)
                                                .color(p.ink_on(p.text, p.panel)),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").on_hover_text("Close").clicked()
                                            {
                                                next_selection = None;
                                            }
                                        },
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    if let Some(sec) = tl.sections.get(item.section_idx) {
                                        diagram_pill(ui, sec, p.blue, p);
                                    }
                                    diagram_pill(ui, item.status.label(), p.accent, p);
                                });
                                if !item.range_text.is_empty() {
                                    ui.add_space(4.0_f32);
                                    ui.label(
                                        RichText::new(&item.range_text)
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(p.muted),
                                    );
                                }
                                if let Some(ref detail) = item.detail {
                                    ui.label(
                                        RichText::new(detail)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            }
                        }
                    });
                design::specimen_card_chrome(
                    ui.painter(),
                    frame.response.rect,
                    8.0_f32,
                    Some(p.accent),
                    p,
                    dark,
                );
            },
        );
        self.selected = next_selection;
    }
}

fn truncate_toolbar_title(title: &str, max_chars: usize) -> String {
    let mut chars = title.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = prefix
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{trimmed}…")
    } else {
        prefix
    }
}

fn fit_single_line_galley(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= max_width || max_width <= 6.0_f32 {
        return full;
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2 {
        return full;
    }
    let mut lo = 1usize;
    let mut hi = chars.len() - 1;
    let mut best = painter.layout_no_wrap("…".to_owned(), font.clone(), color);
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        let g = painter.layout_no_wrap(candidate, font.clone(), color);
        if g.size().x <= max_width {
            best = g;
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    best
}

fn dist_sq_point_to_segment(pt: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_sq();
    if len_sq <= 1e-6_f32 {
        return (pt - a).length_sq();
    }
    let ap = pt - a;
    let t = ((ap.x * ab.x + ap.y * ab.y) / len_sq).clamp(0.0_f32, 1.0_f32);
    let proj = a + ab * t;
    (pt - proj).length_sq()
}

fn paint_arrowhead(
    painter: &egui::Painter,
    tip: Pos2,
    dir: Vec2,
    len: f32,
    color: Color32,
) {
    if dir.length_sq() < 1e-6_f32 {
        return;
    }
    let u = dir.normalized();
    let perp = egui::vec2(-u.y, u.x);
    let base = tip - u * len;
    let wing = perp * (len * 0.42_f32);
    painter.add(Shape::convex_polygon(
        vec![tip, base + wing, base - wing],
        color,
        Stroke::NONE,
    ));
}

fn paint_dot_grid(
    painter: &egui::Painter,
    rect: Rect,
    origin: Pos2,
    spacing: f32,
    p: theme::Palette,
) {
    let dot_col = p.hairline.gamma_multiply(0.85_f32);
    let x0 = ((rect.left() - origin.x) / spacing).floor() as i32;
    let x1 = ((rect.right() - origin.x) / spacing).ceil() as i32;
    let y0 = ((rect.top() - origin.y) / spacing).floor() as i32;
    let y1 = ((rect.bottom() - origin.y) / spacing).ceil() as i32;
    if i64::from((x1 - x0).abs()).saturating_mul(i64::from((y1 - y0).abs())) > 3600 {
        return;
    }
    for iy in y0..=y1 {
        let y = origin.y + iy as f32 * spacing;
        if y < rect.top() || y > rect.bottom() {
            continue;
        }
        for ix in x0..=x1 {
            let x = origin.x + ix as f32 * spacing;
            if x < rect.left() || x > rect.right() {
                continue;
            }
            painter.circle_filled(egui::pos2(x, y), 1.0_f32, dot_col);
        }
    }
}

fn diagram_hud_btn(
    ui: &mut Ui,
    label: &str,
    color: Color32,
    active: bool,
    active_bg: Color32,
    mono: bool,
) -> egui::Response {
    let rt = if mono {
        if active {
            design::mono_bold(label, 11.0_f32).color(color)
        } else {
            RichText::new(label).monospace().size(11.0_f32).color(color)
        }
    } else if active {
        design::semibold(label, 11.0_f32).color(color)
    } else {
        design::medium(label, 11.0_f32).color(color)
    };
    ui.add(
        egui::Button::new(rt)
            .fill(if active {
                active_bg
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(5))
            .min_size(Vec2::new(18.0_f32, 20.0_f32)),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

fn diagram_hud_divider(ui: &mut Ui, border: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(5.0_f32, 16.0_f32), Sense::hover());
    if ui.is_rect_visible(rect) {
        let x = rect.center().x;
        ui.painter().line_segment(
            [
                egui::pos2(x, rect.top() + 2.5_f32),
                egui::pos2(x, rect.bottom() - 2.5_f32),
            ],
            Stroke::new(1.0_f32, border.gamma_multiply(0.75_f32)),
        );
    }
}

fn diagram_pill(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) {
    let ink = p.ink_on(color, p.plinth);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 11.5_f32).color(ink))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}
