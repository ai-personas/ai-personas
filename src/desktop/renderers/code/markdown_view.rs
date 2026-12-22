//! Rich Markdown document renderer (`MarkdownDocRenderer`, `MarkdownDocView`),
//! floating Outline pill, docked wide outline rail, and Find highlight upgrader.

use super::find_highlight_colors;
use crate::desktop::fmt::format_count;
use crate::desktop::renderers::search_kit::find_matches_ci;
use crate::desktop::renderers::shell;
use crate::desktop::renderers::{
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, SectionMarkerTone, ShellAction, ViewCapabilities,
    ViewCommand,
};
use crate::desktop::{design, document, theme};
use eframe::egui::{self, Align, Color32, Rect, RichText, Stroke, Ui};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_MARKDOWN_BYTES: u64 = 8 * 1024 * 1024;
/// Minimum viewport width (px) before showing the floating top-right `Outline (N)` pill.
/// Keeps ultra-narrow embedded drawers (such as the ~389px Focus Drawer) uncluttered while
/// preserving the outline pill on Stage, Visual Delta, File Desk, Files, and File History.
const FLOATING_OUTLINE_MIN_WIDTH: f32 = 430.0_f32;
/// Minimum heading count before auto-docking the 216px left `Outline` rail on wide viewports.
/// Shorter documents (2–7 headings) default to the centered reading plate + unobtrusive
/// floating `Outline (N)` pill so we never allocate a mostly-empty sidebar column.
const AUTO_DOCK_OUTLINE_MIN_HEADINGS: usize = 8;

/// Rich Markdown document view with readable ~760–860px editorial measure,
/// floating translucent Outline pill (overlay card or wide side rail), and host-wired Find/Copy.
pub struct MarkdownDocView {
    text: String,
    base_dir: Option<PathBuf>,
    headings: Vec<document::MarkdownHeading>,
    toc_override: Option<bool>,
    query: String,
    match_count: usize,
    active_match: usize,
    pending_scroll_match: bool,
    pending_scroll_heading: Option<usize>,
    section_markers: Vec<(usize, SectionMarkerTone)>,
    truncated: bool,
    word_count: usize,
    id_salt: String,
}

impl MarkdownDocView {
    pub fn new(text: String, base_dir: Option<PathBuf>, truncated: bool) -> Self {
        let headings = document::markdown_headings(&text);
        let word_count = text.split_whitespace().count();
        Self {
            text,
            base_dir,
            headings,
            toc_override: None,
            query: String::new(),
            match_count: 0,
            active_match: 0,
            pending_scroll_match: false,
            pending_scroll_heading: None,
            section_markers: Vec::new(),
            truncated,
            word_count,
            id_salt: "markdown-doc".to_owned(),
        }
    }

    pub fn from_input(input: &RenderInput) -> Result<Self, String> {
        let (text, truncated) = input.read_text_capped(MAX_MARKDOWN_BYTES)?;
        let base_dir = if input.allow_adjacent_resources {
            input
                .path
                .as_ref()
                .and_then(|p| p.parent().map(Path::to_path_buf))
        } else {
            None
        };
        let mut view = Self::new(text, base_dir, truncated);
        view.id_salt = format!("markdown-doc:{}", input.display_name);
        Ok(view)
    }

    fn set_query(&mut self, query: String) {
        if self.query == query {
            return;
        }
        self.query = query;
        self.active_match = 0;
        self.pending_scroll_match = !self.query.is_empty();
    }

    fn next_match(&mut self) {
        if self.match_count == 0 {
            return;
        }
        self.active_match = (self.active_match + 1) % self.match_count;
        self.pending_scroll_match = true;
    }

    fn prev_match(&mut self) {
        if self.match_count == 0 {
            return;
        }
        self.active_match = if self.active_match == 0 {
            self.match_count.saturating_sub(1)
        } else {
            self.active_match.saturating_sub(1)
        };
        self.pending_scroll_match = true;
    }

    fn render_outline_entries(&mut self, ui: &mut Ui, p: theme::Palette) {
        let mut clicked_ordinal = None;
        let row_h = 22.0_f32;
        ui.spacing_mut().item_spacing.y = 2.0_f32;
        for heading in &self.headings {
            let indent = match heading.level {
                1 => 0.0_f32,
                2 => 10.0_f32,
                _ => 20.0_f32,
            };
            let avail_w = ui.available_width();
            let row_w = if avail_w.is_finite() {
                avail_w.max(24.0_f32)
            } else {
                194.0_f32
            };
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    heading.title.clone(),
                )
            });
            let hovered = resp.hovered() || resp.has_focus();
            if ui.is_rect_visible(rect) {
                if hovered {
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::same(4), p.hover);
                }
                if resp.has_focus() {
                    ui.painter().rect_stroke(
                        rect,
                        egui::CornerRadius::same(4),
                        Stroke::new(1.0_f32, p.accent),
                        egui::StrokeKind::Inside,
                    );
                }
                let text_col = if hovered {
                    p.ink_on(p.text, p.hover)
                } else if heading.level <= 2 {
                    p.text
                } else {
                    p.muted
                };
                let text = match heading.level {
                    1 => design::semibold(&heading.title, 13.0_f32).color(text_col),
                    2 => design::medium(&heading.title, 12.5_f32).color(text_col),
                    _ => RichText::new(&heading.title).size(12.0_f32).color(text_col),
                };
                let pad_l = 4.0_f32 + indent;
                let pad_r = 4.0_f32;
                let text_max_w = (rect.width() - pad_l - pad_r).max(16.0_f32);
                let galley = egui::WidgetText::from(text).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    text_max_w,
                    egui::FontSelection::Default,
                );
                let text_pos = egui::pos2(
                    rect.left() + pad_l,
                    rect.center().y - galley.size().y * 0.5_f32,
                );
                ui.painter().galley(text_pos, galley, text_col);
            }
            let resp = resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(&heading.title);
            if resp.clicked() {
                clicked_ordinal = Some(heading.ordinal);
            }
        }
        if let Some(ord) = clicked_ordinal {
            self.pending_scroll_heading = Some(ord);
        }
    }

    fn render_reading_plate(
        &mut self,
        ui: &mut Ui,
        p: theme::Palette,
        dark: bool,
        show_floating_pill: bool,
    ) -> Rect {
        let outer_avail_w = ui.available_width();
        let scroll_heading = self.pending_scroll_heading.take();
        let scroll_match = std::mem::take(&mut self.pending_scroll_match);

        let body_id = egui::Id::new((&self.id_salt, "body", self.text.len()));
        let scroll_out = egui::ScrollArea::vertical()
            .id_salt(body_id)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let raw_w = ui.available_width();
                let avail_w = if raw_w.is_finite() {
                    raw_w
                } else if outer_avail_w.is_finite() {
                    outer_avail_w
                } else {
                    860.0_f32
                }
                .max(180.0_f32);
                ui.set_min_width(avail_w);
                let plate_w = avail_w.min(860.0_f32).max(180.0_f32);
                let pad_x = ((avail_w - plate_w) * 0.5_f32).max(0.0_f32);
                let (pad_h, base_top, pad_bottom) = if avail_w < 560.0_f32 {
                    (14_i8, 14_i8, 14_i8)
                } else if avail_w < 780.0_f32 {
                    (18_i8, 16_i8, 14_i8)
                } else {
                    (22_i8, 18_i8, 16_i8)
                };
                // When the floating top-right `Outline (N)` pill sits over the reading plate
                // (narrow/embedded panes or whenever right gutter `pad_x` cannot clear the pill),
                // reserve top clearance inside the plate so H1 / opening content never clips behind it.
                let pill_overlaps_plate = show_floating_pill && pad_x < 128.0_f32;
                let inner_margin = egui::Margin {
                    left: pad_h,
                    right: pad_h,
                    top: if pill_overlaps_plate {
                        base_top.max(34)
                    } else {
                        base_top
                    },
                    bottom: pad_bottom,
                };
                let content_w = (plate_w - inner_margin.sum().x - 2.0_f32).max(120.0_f32);

                ui.add_space(4.0_f32);
                let plate_top = ui.cursor().top();
                let plate_left = ui.cursor().left() + pad_x;
                let plate_max_rect = Rect::from_min_max(
                    egui::pos2(plate_left, plate_top),
                    egui::pos2(
                        plate_left + plate_w,
                        ui.max_rect().bottom().max(plate_top),
                    ),
                );
                let plate_span = ui
                    .scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(plate_max_rect)
                            .layout(egui::Layout::top_down(Align::Min)),
                        |ui| {
                            ui.set_width(plate_w);
                            let frame = egui::Frame::new()
                                .fill(p.panel)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(6)
                                .inner_margin(inner_margin)
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(content_w);
                                        if self.query.is_empty()
                                            && scroll_heading.is_none()
                                            && self.section_markers.is_empty()
                                        {
                                            self.match_count = 0;
                                            if let Some(base) = self.base_dir.as_deref() {
                                                document::markdown_at(ui, &self.text, Some(base));
                                            } else {
                                                document::markdown(ui, &self.text);
                                            }
                                        } else {
                                            let layer_id = ui.painter().layer_id();
                                            let start_idx = (!self.query.is_empty())
                                                .then(|| ui.painter().add(egui::Shape::Noop));
                                            let report = document::markdown_document(
                                                ui,
                                                &self.text,
                                                self.base_dir.as_deref(),
                                                document::MarkdownViewOptions {
                                                    find_query: &self.query,
                                                    active_match: self.active_match,
                                                    scroll_to_match: scroll_match,
                                                    scroll_to_heading: scroll_heading,
                                                    section_markers: &self.section_markers,
                                                    ..Default::default()
                                                },
                                            );
                                            if let Some(start_idx) = start_idx {
                                                let end_idx = ui.painter().add(egui::Shape::Noop);
                                                upgrade_markdown_find_highlights(
                                                    ui,
                                                    layer_id,
                                                    start_idx,
                                                    end_idx,
                                                    &self.query,
                                                    p,
                                                    dark,
                                                );
                                            }
                                            self.match_count = report.match_count;
                                            if self.match_count == 0 {
                                                self.active_match = 0;
                                            } else if self.active_match >= self.match_count {
                                                self.active_match =
                                                    self.match_count.saturating_sub(1);
                                            }
                                        }
                                        ui.add_space(6.0_f32);
                                    });
                                });
                            design::specimen_card_chrome(
                                ui.painter(),
                                frame.response.rect,
                                6.0_f32,
                                None,
                                p,
                                dark,
                            );
                            (
                                frame.response.rect.left() + 1.0_f32,
                                frame.response.rect.right() - 1.0_f32,
                            )
                        },
                    )
                    .inner;
                ui.add_space(4.0_f32);
                plate_span
            });
        // Subtle 16px bottom scroll fade inside the reading plate whenever more prose lies below.
        let vp = scroll_out.inner_rect;
        let hidden_below =
            scroll_out.state.offset.y + vp.height() < scroll_out.content_size.y - 6.0_f32;
        if hidden_below && vp.is_finite() && vp.is_positive() && vp.height() >= 28.0_f32 {
            let (plate_x0, plate_x1) = scroll_out.inner;
            let x0 = plate_x0.max(vp.left());
            let x1 = plate_x1.min(vp.right());
            let fade_h = 16.0_f32.min(vp.height() * 0.25_f32);
            if x0.is_finite()
                && x1.is_finite()
                && x1 > x0 + 2.0_f32
                && fade_h.is_finite()
                && fade_h > 1.0_f32
            {
                let fade_r = Rect::from_min_max(
                    egui::pos2(x0, vp.bottom() - fade_h),
                    egui::pos2(x1, vp.bottom()),
                );
                if fade_r.is_finite() && fade_r.is_positive() {
                    let solid = Color32::from_rgb(p.panel.r(), p.panel.g(), p.panel.b());
                    let mut mesh = egui::Mesh::default();
                    mesh.colored_vertex(fade_r.left_top(), Color32::TRANSPARENT);
                    mesh.colored_vertex(fade_r.right_top(), Color32::TRANSPARENT);
                    mesh.colored_vertex(fade_r.right_bottom(), solid);
                    mesh.colored_vertex(fade_r.left_bottom(), solid);
                    mesh.add_triangle(0, 1, 2);
                    mesh.add_triangle(0, 2, 3);
                    ui.painter()
                        .with_clip_rect(ui.clip_rect().intersect(vp))
                        .add(egui::Shape::mesh(mesh));
                }
            }
        }
        vp
    }

    fn toc_popup_id(&self, ui: &Ui) -> egui::Id {
        ui.id().with((&self.id_salt, "toc-overlay-card"))
    }

    fn render_floating_outline_pill(
        &self,
        ui: &mut Ui,
        plate_rect: Rect,
        show_toc: bool,
        p: theme::Palette,
        dark: bool,
    ) -> (bool, Option<Rect>) {
        let vis = plate_rect.intersect(ui.clip_rect());
        let top_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
        if !vis.is_finite()
            || !vis.is_positive()
            || vis.width() < 200.0_f32
            || vis.height() < 40.0_f32 + top_inset
        {
            return (false, None);
        }
        let parent_layer = ui.layer_id();
        if !ui.ctx().memory(|m| m.is_above_modal_layer(parent_layer)) {
            return (false, None);
        }

        let pill_h = 24.0_f32;
        let top = vis.top() + 8.0_f32 + top_inset;
        let right = (vis.right() - 16.0_f32).max(vis.left() + 80.0_f32);
        let pill_rect = Rect::from_min_max(
            egui::pos2(vis.left() + 8.0_f32, top),
            egui::pos2(right, (top + pill_h).min(vis.bottom())),
        );

        let base_bg = if show_toc {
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
        let stroke = if show_toc {
            Stroke::new(0.9_f32, p.accent.gamma_multiply(0.55_f32))
        } else {
            Stroke::new(0.85_f32, p.border)
        };
        let ink = if show_toc {
            p.ink_on(p.accent, fill)
        } else {
            p.ink_on(p.text, fill)
        };

        // Always render inline on `parent_layer` via a child `Ui` so this floating pill NEVER
        // spawns an independent `egui::Area`: background panes stay strictly behind Studio sheets,
        // and sheets (`Tool::Artifacts` / `Tool::Delivery`) never mistake a stray foreground area
        // for a child modal on the next frame.
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt((&self.id_salt, "floating-outline-pill"))
                .max_rect(pill_rect)
                .layout(egui::Layout::right_to_left(Align::Center)),
        );
        child.shrink_clip_rect(vis);
        child.spacing_mut().interact_size.y = pill_h;
        child.spacing_mut().button_padding = egui::vec2(9.0_f32, 2.0_f32);
        let pill_text = format!("Outline ({})", self.headings.len());
        let pill_label = if show_toc {
            design::semibold(pill_text, 11.5_f32).color(ink)
        } else {
            design::medium(pill_text, 11.5_f32).color(ink)
        };
        let resp = child
            .add(
                egui::Button::new(pill_label)
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(egui::CornerRadius::same(12))
                    .min_size(egui::vec2(0.0_f32, pill_h))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .sense(egui::Sense::click_and_drag()),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if show_toc {
                "Hide heading outline"
            } else {
                "Show heading outline"
            });
        (resp.clicked(), Some(resp.rect))
    }

    fn render_toc_overlay_card(
        &mut self,
        ui: &mut Ui,
        plate_rect: Rect,
        pill_rect: Option<Rect>,
        p: theme::Palette,
        dark: bool,
    ) {
        let card_id = self.toc_popup_id(ui);
        let vis = plate_rect.intersect(ui.clip_rect());
        let top_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
        let parent_layer = ui.layer_id();
        let has_higher_overlay = ui.ctx().memory(|m| {
            m.areas().visible_layer_ids().iter().any(|l| {
                l.id != card_id
                    && l.order > parent_layer.order
                    && l.order <= egui::Order::Foreground
            })
        });
        if !vis.is_finite()
            || !vis.is_positive()
            || vis.width() < 200.0_f32
            || vis.height() < 80.0_f32 + top_inset
            || !ui.ctx().memory(|m| m.is_above_modal_layer(parent_layer))
            || has_higher_overlay
        {
            if egui::Popup::is_id_open(ui.ctx(), card_id) {
                egui::Popup::close_id(ui.ctx(), card_id);
            }
            if has_higher_overlay {
                self.toc_override = Some(false);
            }
            return;
        }

        let card_w = 248.0_f32.min((vis.width() - 24.0_f32).max(140.0_f32));
        let card_top = pill_rect
            .map(|r| r.bottom() + 4.0_f32)
            .unwrap_or(vis.top() + 36.0_f32 + top_inset);
        let card_scroll_h = (vis.bottom() - card_top - 48.0_f32).clamp(40.0_f32, 320.0_f32);
        let card_pos = egui::pos2(
            (vis.right() - 16.0_f32 - card_w).max(vis.left() + 8.0_f32),
            card_top,
        );
        let global_card_pos = ui
            .ctx()
            .layer_transform_to_global(parent_layer)
            .map_or(card_pos, |to_global| to_global * card_pos);
        let card_bg = Color32::from_rgba_unmultiplied(
            p.panel.r(),
            p.panel.g(),
            p.panel.b(),
            if dark { 246 } else { 250 },
        );

        // Register this actively open overlay as an `egui::Popup` so `Popup::is_id_open` tracks
        // it cleanly (preventing Studio tool sheets from treating it as a blocking child modal)
        // and closed states allocate zero extra `egui::Area` layers.
        if !egui::Popup::is_id_open(ui.ctx(), card_id) {
            if egui::Popup::is_any_open(ui.ctx()) {
                self.toc_override = Some(false);
                return;
            }
            egui::Popup::open_id(ui.ctx(), card_id);
        }

        let had_heading_before = self.pending_scroll_heading;
        let mut close_overlay = false;
        let popup_resp = egui::Popup::new(card_id, ui.ctx().clone(), global_card_pos, parent_layer)
            .align(egui::RectAlign::BOTTOM_START)
            .align_alternatives(&[])
            .frame(egui::Frame::new())
            .width(card_w)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .open_memory(Option::<egui::SetOpenCommand>::None)
            .show(|ui| {
                let card = egui::Frame::new()
                    .fill(card_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .shadow(p.elevated_shadow())
                    .show(ui, |ui| {
                        ui.set_width((card_w - 22.0_f32).max(120.0_f32));
                        egui::Sides::new().height(20.0_f32).show(
                            ui,
                            |ui| {
                                ui.label(design::caption("Outline", p.muted));
                            },
                            |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            design::semibold("×", 12.5_f32).color(p.muted),
                                        )
                                        .frame(false)
                                        .min_size(egui::vec2(18.0_f32, 18.0_f32)),
                                    )
                                    .on_hover_text("Close outline")
                                    .clicked()
                                {
                                    close_overlay = true;
                                }
                            },
                        );
                        ui.add_space(4.0_f32);
                        let toc_id = egui::Id::new((&self.id_salt, "toc-overlay-scroll"));
                        egui::ScrollArea::vertical()
                            .id_salt(toc_id)
                            .max_height(card_scroll_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                self.render_outline_entries(ui, p);
                            });
                    });
                design::specimen_card_chrome(
                    ui.painter(),
                    card.response.rect,
                    8.0_f32,
                    None,
                    p,
                    dark,
                );
            });

        let clicked_heading = self.pending_scroll_heading != had_heading_before;
        let still_open = popup_resp.is_some() && egui::Popup::is_id_open(ui.ctx(), card_id);
        if popup_resp.is_some() && !still_open {
            // Consume Escape when the popup just dismissed itself so enclosing sheets stay open.
            let _ = ui
                .ctx()
                .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        }

        if close_overlay || clicked_heading || !still_open {
            egui::Popup::close_id(ui.ctx(), card_id);
            self.toc_override = Some(false);
            ui.ctx().request_repaint();
        }
    }
}

impl RenderedView for MarkdownDocView {
    fn renderer_id(&self) -> &str {
        "builtin.markdown"
    }

    fn label(&self) -> &str {
        "Document"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(query) => self.set_query(query),
            ViewCommand::Copy => ctx.copy_text(self.text.clone()),
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        self.next_match();
    }

    fn find_prev(&mut self) {
        self.prev_match();
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.query.is_empty() {
            None
        } else if self.match_count == 0 {
            Some((0, 0))
        } else {
            Some((self.active_match.saturating_add(1), self.match_count))
        }
    }

    fn set_section_markers(&mut self, markers: &[(usize, SectionMarkerTone)]) {
        if self.section_markers.as_slice() != markers {
            self.section_markers.clear();
            self.section_markers.extend_from_slice(markers);
        }
    }

    fn scroll_to_section(&mut self, ordinal: usize) {
        self.pending_scroll_heading = Some(ordinal);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mins = (self.word_count / 200).max(1);
        let mut chips = vec![
            MetadataChip::tinted("MARKDOWN", theme::ACCENT),
            MetadataChip::plain(format!(
                "{} words · {mins} min read",
                format_count(self.word_count as u64)
            )),
        ];
        if !self.headings.is_empty() {
            chips.push(MetadataChip::plain(format!(
                "{} {}",
                self.headings.len(),
                if self.headings.len() == 1 {
                    "section"
                } else {
                    "sections"
                }
            )));
        }
        if self.truncated {
            chips.push(MetadataChip::tinted(
                "Truncated preview",
                Color32::from_rgb(232, 178, 94),
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.truncated {
            Some(
                "Showing first 8 MiB of Markdown document — trailing sections and search matches are omitted."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        if self.truncated
            && !crate::desktop::renderers::shell::shell_truncation_banner_active(ui.ctx())
        {
            if let Some(msg) = self.truncation_notice() {
                crate::desktop::renderers::chrome_kit::amber_notice_banner(ui, &msg);
            }
        }

        let avail_w = ui.available_width().max(180.0_f32);
        let avail_h = ui.available_height().max(120.0_f32);
        let wide_rail = avail_w >= 980.0_f32;
        let allow_floating_outline = avail_w >= FLOATING_OUTLINE_MIN_WIDTH;
        let has_headings = !self.headings.is_empty();
        let can_show_outline = has_headings && allow_floating_outline;
        let show_toc = can_show_outline
            && self
                .toc_override
                .unwrap_or(wide_rail && self.headings.len() >= AUTO_DOCK_OUTLINE_MIN_HEADINGS);
        let rail_open = show_toc && wide_rail;
        // Hide the floating top-right `Outline (N)` pill whenever the left docked
        // OUTLINE sidebar is already open (it has its own `×` close button),
        // reclaiming 32px of vertical space above H1.
        let show_floating_pill = can_show_outline && !rail_open;

        let mut close_rail = false;
        let plate_rect = if rail_open {
            let toc_w = 216.0_f32;
            let mut inner_plate_rect = ui.available_rect_before_wrap();
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(toc_w, avail_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(toc_w);
                        let card = egui::Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width((toc_w - 22.0_f32).max(60.0_f32));
                                egui::Sides::new().height(20.0_f32).show(
                                    ui,
                                    |ui| {
                                        ui.label(design::caption("Outline", p.muted));
                                    },
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    design::semibold("×", 12.5_f32).color(p.muted),
                                                )
                                                .frame(false)
                                                .min_size(egui::vec2(18.0_f32, 18.0_f32)),
                                            )
                                            .on_hover_text("Hide outline rail")
                                            .clicked()
                                        {
                                            close_rail = true;
                                        }
                                    },
                                );
                                ui.add_space(4.0_f32);
                                let scroll_max_h = ui
                                    .available_height()
                                    .min((avail_h - 48.0_f32).max(48.0_f32))
                                    .max(48.0_f32);
                                let toc_id = egui::Id::new((&self.id_salt, "toc-side"));
                                egui::ScrollArea::vertical()
                                    .id_salt(toc_id)
                                    .max_height(scroll_max_h)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        self.render_outline_entries(ui, p);
                                    });
                            });
                        design::specimen_card_chrome(
                            ui.painter(),
                            card.response.rect,
                            6.0_f32,
                            None,
                            p,
                            dark,
                        );
                    },
                );
                ui.add_space(6.0_f32);
                let body_w = ui.available_width().max(200.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(body_w, avail_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(body_w);
                        inner_plate_rect =
                            self.render_reading_plate(ui, p, dark, show_floating_pill);
                    },
                );
            });
            inner_plate_rect
        } else {
            self.render_reading_plate(ui, p, dark, show_floating_pill)
        };

        if close_rail {
            self.toc_override = Some(false);
            ui.ctx().request_repaint();
        }

        let toc_popup_id = self.toc_popup_id(ui);
        if show_floating_pill {
            let (pill_clicked, pill_rect) =
                self.render_floating_outline_pill(ui, plate_rect, show_toc, p, dark);
            if pill_clicked {
                let next_show = !show_toc;
                self.toc_override = Some(next_show);
                if next_show && !wide_rail {
                    egui::Popup::open_id(ui.ctx(), toc_popup_id);
                } else {
                    egui::Popup::close_id(ui.ctx(), toc_popup_id);
                }
                ui.ctx().request_repaint();
            } else if show_toc && !wide_rail {
                self.render_toc_overlay_card(ui, plate_rect, pill_rect, p, dark);
            } else if egui::Popup::is_id_open(ui.ctx(), toc_popup_id) {
                egui::Popup::close_id(ui.ctx(), toc_popup_id);
            }
        } else if egui::Popup::is_id_open(ui.ctx(), toc_popup_id) {
            egui::Popup::close_id(ui.ctx(), toc_popup_id);
        }
    }
}

/// Primary rich Markdown document renderer (`builtin.markdown`).
pub struct MarkdownDocRenderer {
    descriptor: RendererDescriptor,
}

impl MarkdownDocRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.markdown",
                "Document",
                RendererGroup::Primary,
                90,
                Some(MAX_MARKDOWN_BYTES),
                true,
                "Rich Markdown document with outline, callouts, tables, and math",
            ),
        }
    }
}

impl Default for MarkdownDocRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for MarkdownDocRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let ext = probe.ext.to_ascii_lowercase();
        let fmt = probe.format_id.to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "md" | "mdx" | "markdown" | "mdown" | "mkd" | "mkdn"
        ) || matches!(fmt.as_str(), "md" | "mdx" | "markdown" | "mdown")
            || probe.declared_mime.eq_ignore_ascii_case("text/markdown")
            || probe.declared_mime.eq_ignore_ascii_case("text/x-markdown")
        {
            Some(90)
        } else {
            None
        }
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        Ok(Box::new(MarkdownDocView::from_input(input)?))
    }
}

#[allow(clippy::too_many_arguments)]
fn recolor_markdown_find_job(
    job: &egui::text::LayoutJob,
    query: &str,
    doc_active_bg: Color32,
    doc_inactive_bg: Color32,
    active_bg: Color32,
    active_fg: Color32,
    inactive_bg: Color32,
    inactive_fg: Color32,
) -> Option<(egui::text::LayoutJob, Vec<Range<usize>>)> {
    if job.text.is_empty() || query.is_empty() {
        return None;
    }
    let mut has_doc_marks = false;
    let mut active_ranges: Vec<Range<usize>> = Vec::new();
    for sec in &job.sections {
        if sec.format.background == doc_active_bg {
            has_doc_marks = true;
            if sec.byte_range.start < sec.byte_range.end {
                active_ranges.push(sec.byte_range.clone());
            }
        } else if sec.format.background == doc_inactive_bg {
            has_doc_marks = true;
        }
    }

    // Only run full-galley text scan on prose/headings/lists/tables/code blocks
    // (skip single-line chrome labels such as `Copy`, `Wrap`, or gutter line numbers).
    let eligible_for_text_scan = has_doc_marks
        || job.wrap.max_width.is_finite()
        || job.sections.len() > 1
        || job.text.contains('\n');
    if !eligible_for_text_scan {
        return None;
    }

    let matches = find_matches_ci(&job.text, query);
    if !has_doc_marks && matches.is_empty() {
        return None;
    }

    let text_len = job.text.len();
    let mut new_sections: Vec<egui::text::LayoutSection> =
        Vec::with_capacity(job.sections.len() + matches.len() * 2);
    for sec in &job.sections {
        let s0 = sec.byte_range.start.min(text_len);
        let s1 = sec.byte_range.end.min(text_len);
        if s0 >= s1 {
            new_sections.push(sec.clone());
            continue;
        }
        if sec.format.background == doc_active_bg {
            let mut updated = sec.clone();
            updated.format.background = active_bg;
            updated.format.color = active_fg;
            updated.format.expand_bg = updated.format.expand_bg.max(2.0_f32);
            new_sections.push(updated);
            continue;
        }
        if sec.format.background == doc_inactive_bg {
            let mut updated = sec.clone();
            updated.format.background = inactive_bg;
            updated.format.color = inactive_fg;
            updated.format.expand_bg = updated.format.expand_bg.max(1.75_f32);
            new_sections.push(updated);
            continue;
        }

        let mut cur = s0;
        let mut first_piece = true;
        for &(m0, m1) in &matches {
            if m1 <= cur {
                continue;
            }
            if m0 >= s1 {
                break;
            }
            let ov0 = m0.max(cur);
            let ov1 = m1.min(s1);
            if ov0 > cur {
                new_sections.push(egui::text::LayoutSection {
                    leading_space: if first_piece {
                        sec.leading_space
                    } else {
                        0.0_f32
                    },
                    byte_range: cur..ov0,
                    format: sec.format.clone(),
                });
                first_piece = false;
            }
            if ov1 > ov0 {
                let is_active = active_ranges
                    .iter()
                    .any(|ar| ov0 < ar.end && ov1 > ar.start);
                let mut hl_fmt = sec.format.clone();
                hl_fmt.background = if is_active { active_bg } else { inactive_bg };
                hl_fmt.color = if is_active { active_fg } else { inactive_fg };
                hl_fmt.expand_bg = hl_fmt
                    .expand_bg
                    .max(if is_active { 2.0_f32 } else { 1.75_f32 });
                new_sections.push(egui::text::LayoutSection {
                    leading_space: if first_piece {
                        sec.leading_space
                    } else {
                        0.0_f32
                    },
                    byte_range: ov0..ov1,
                    format: hl_fmt,
                });
                first_piece = false;
            }
            cur = ov1;
        }
        if cur < s1 {
            new_sections.push(egui::text::LayoutSection {
                leading_space: if first_piece {
                    sec.leading_space
                } else {
                    0.0_f32
                },
                byte_range: cur..s1,
                format: sec.format.clone(),
            });
        }
    }

    let mut new_job = job.clone();
    new_job.sections = new_sections;
    Some((new_job, active_ranges))
}

fn galley_byte_range_rects(
    galley: &egui::Galley,
    galley_pos: egui::Pos2,
    byte_range: Range<usize>,
) -> Vec<Rect> {
    let text = galley.job.text.as_str();
    if byte_range.start >= byte_range.end
        || byte_range.end > text.len()
        || !text.is_char_boundary(byte_range.start)
        || !text.is_char_boundary(byte_range.end)
    {
        return Vec::new();
    }
    let char_start = text[..byte_range.start].chars().count();
    let char_end = char_start + text[byte_range.start..byte_range.end].chars().count();
    let mut rects = Vec::new();
    let mut cur_char = 0_usize;
    for placed in &galley.rows {
        let row_len = placed.glyphs.len();
        let row_start = cur_char;
        let row_end = cur_char + row_len;
        let ov0 = char_start.max(row_start);
        let ov1 = char_end.min(row_end);
        if ov0 < ov1 {
            let offset = galley_pos.to_vec2() + placed.pos.to_vec2();
            let mut r = Rect::NOTHING;
            for g in &placed.glyphs[(ov0 - row_start)..(ov1 - row_start)] {
                r = r.union(g.logical_rect().translate(offset));
            }
            if r.is_positive() {
                rects.push(r.expand(2.0_f32));
            }
        }
        cur_char = row_end + usize::from(placed.ends_with_newline);
        if cur_char >= char_end {
            break;
        }
    }
    rects
}

pub(crate) fn upgrade_markdown_find_highlights(
    ui: &Ui,
    layer_id: egui::LayerId,
    start_idx: egui::layers::ShapeIdx,
    end_idx: egui::layers::ShapeIdx,
    query: &str,
    p: theme::Palette,
    dark: bool,
) {
    if query.is_empty() || end_idx.0 <= start_idx.0 + 1 {
        return;
    }
    let doc_active_bg = p.amber;
    let doc_inactive_bg = p
        .amber
        .gamma_multiply(if dark { 0.30_f32 } else { 0.34_f32 });
    let (active_bg, active_fg) = find_highlight_colors(p, dark, true);
    let (inactive_bg, inactive_fg) = find_highlight_colors(p, dark, false);

    struct PendingGalley {
        shape_idx: egui::layers::ShapeIdx,
        pos: egui::Pos2,
        clip_rect: Rect,
        job: egui::text::LayoutJob,
        active_ranges: Vec<Range<usize>>,
    }

    // Pass 1 (read-only graphics lock):
    // - Prose/heading/list/table galleys already shaped with calibrated highlight colors
    //   on Pass 1 need ZERO re-shaping; just collect active match focus rings directly.
    // - Only un-highlighted eligible galleys (e.g. fenced code blocks) are queued for
    //   Pass 2 highlight re-shaping.
    let (pending, mut active_rings): (Vec<PendingGalley>, Vec<(Rect, Rect)>) =
        ui.ctx().graphics(|g| {
            let Some(list) = g.get(layer_id) else {
                return (Vec::new(), Vec::new());
            };
            let mut out = Vec::new();
            let mut rings = Vec::new();
            let first = start_idx.0 + 1;
            let count = end_idx.0.saturating_sub(first);
            for (shape_i, clipped) in list.all_entries().enumerate().skip(first).take(count) {
                let egui::Shape::Text(ts) = &clipped.shape else {
                    continue;
                };
                let job = ts.galley.job.as_ref();
                if job.text.is_empty() {
                    continue;
                }
                let mut has_calibrated = false;
                let mut has_legacy_doc_marks = false;
                for sec in &job.sections {
                    if sec.format.background == active_bg {
                        has_calibrated = true;
                        if sec.byte_range.start < sec.byte_range.end {
                            for rect in galley_byte_range_rects(
                                &ts.galley,
                                ts.pos,
                                sec.byte_range.clone(),
                            ) {
                                rings.push((clipped.clip_rect, rect));
                            }
                        }
                    } else if sec.format.background == inactive_bg {
                        has_calibrated = true;
                    } else if sec.format.background == doc_active_bg
                        || sec.format.background == doc_inactive_bg
                    {
                        has_legacy_doc_marks = true;
                    }
                }
                if has_calibrated && !has_legacy_doc_marks {
                    continue;
                }
                if let Some((new_job, active_ranges)) = recolor_markdown_find_job(
                    job,
                    query,
                    doc_active_bg,
                    doc_inactive_bg,
                    active_bg,
                    active_fg,
                    inactive_bg,
                    inactive_fg,
                ) {
                    out.push(PendingGalley {
                        shape_idx: egui::layers::ShapeIdx(shape_i),
                        pos: ts.pos,
                        clip_rect: clipped.clip_rect,
                        job: new_job,
                        active_ranges,
                    });
                }
            }
            (out, rings)
        });

    if !pending.is_empty() {
        // Pass 2 (fonts lock only): re-shape remaining matching galleys (e.g., code blocks).
        let mut shaped: Vec<(egui::layers::ShapeIdx, Arc<egui::Galley>)> =
            Vec::with_capacity(pending.len());
        ui.fonts_mut(|fonts| {
            for item in pending {
                let new_galley = fonts.layout_job(item.job);
                for range in item.active_ranges {
                    for rect in galley_byte_range_rects(&new_galley, item.pos, range) {
                        active_rings.push((item.clip_rect, rect));
                    }
                }
                shaped.push((item.shape_idx, new_galley));
            }
        });

        // Pass 3 (write graphics lock): install upgraded galleys in-place without layout shift.
        ui.ctx().graphics_mut(|g| {
            if let Some(list) = g.get_mut(layer_id) {
                for (shape_idx, new_galley) in shaped {
                    list.mutate_shape(shape_idx, |clipped| {
                        if let egui::Shape::Text(ts) = &mut clipped.shape {
                            ts.galley = new_galley;
                        }
                    });
                }
            }
        });
    }

    // Paint a subtle crisp warm outline around the active match (`1/N`) for instant visual focus.
    if !active_rings.is_empty() {
        let ring_col = if dark {
            Color32::from_rgb(255, 224, 148)
        } else {
            Color32::from_rgb(176, 108, 16)
        };
        for (clip_rect, ring_rect) in active_rings {
            ui.painter().with_clip_rect(clip_rect).rect_stroke(
                ring_rect,
                egui::CornerRadius::same(3),
                Stroke::new(1.25_f32, ring_col),
                egui::StrokeKind::Outside,
            );
        }
    }
}
