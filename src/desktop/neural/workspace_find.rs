use super::*;

mod event;
mod index;
use index::{Index, Kind, MatchReason};

const FIND_SHORTCUT: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::F);
const QUERY: &str = "workspace-find-query";
const OVERLAY: &str = "workspace-find";
const GERBER_COLOR: Color32 = Color32::from_rgb(94, 214, 178);
const EDA_COLOR: Color32 = Color32::from_rgb(238, 178, 88);

#[derive(Default)]
pub(super) struct Finder {
    pub(super) open: bool,
    focus_input: bool,
    previous_focus: Option<egui::Id>,
    query: String,
    kind: Option<Kind>,
    index: Index,
    hits: Vec<usize>,
    all_count: usize,
    kind_counts: [usize; 6],
    cursor: usize,
}

struct RowMeta<'a> {
    actor: &'a str,
    badge: &'a str,
    members: &'a [String],
    tokens: &'a [&'a str],
    match_reason: Option<MatchReason>,
}

fn text_edit_focused(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused())
        .is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some())
}

enum FindOutcome {
    None,
    SwitchToCommands,
    Open(Kind, String, String),
}

impl App {
    pub(super) fn find_shortcut(&mut self, ctx: &egui::Context) {
        // egui keeps a modal's focus boundary until the end of its last frame.
        // Restore the prior editor when it can accept keyboard events again.
        if !self.workspace_find.open {
            if let Some(previous) = self.workspace_find.previous_focus {
                if ctx.memory(|m| {
                    m.top_modal_layer()
                        .is_some_and(|l| l.id == egui::Id::new(OVERLAY))
                }) {
                    ctx.request_repaint();
                } else {
                    ctx.memory_mut(|m| m.request_focus(previous));
                    self.workspace_find.previous_focus = None;
                }
            }
        }
        // Let embedded document viewers (Files, Delivery Desk, File History) and blocking
        // overlays/dialogs own Ctrl+F instead of workspace-wide Find stealing it.
        let local_find_panel_active = self.file_history.is_open()
            || matches!(self.tool, Some(Tool::Artifacts | Tool::Delivery))
            || (matches!(self.tool, Some(Tool::Artifacts))
                && (self.viewer.find_is_open() || self.files.find_is_open()))
            || (matches!(self.tool, Some(Tool::Delivery)) && self.delivery_desk.find_is_open());
        let blocking_overlay_active = self.workspace_find.open
            || self.stage.palette.open
            || self.dialog.is_some()
            || self.command_bench.open
            || self.print_preview.is_some()
            || self.export_dialog.is_some()
            || self.intake.is_some()
            || self.finding_notice.is_some()
            || self.role_receipts.is_some()
            || self.rejection.is_some()
            || self.requested_activities.is_open()
            || egui::Popup::is_any_open(ctx)
            || ctx.memory(|m| m.top_modal_layer().is_some());
        let open_f = !local_find_panel_active
            && !blocking_overlay_active
            && !text_edit_focused(ctx)
            && ctx.input_mut(|input| input.consume_shortcut(&FIND_SHORTCUT));
        if open_f {
            self.open_workspace_find(ctx);
        }
    }

    pub(super) fn open_workspace_find(&mut self, ctx: &egui::Context) {
        self.stage.palette.open = false;
        let finder = &mut self.workspace_find;
        if !finder.open {
            finder.previous_focus = ctx.memory(|m| m.focused());
            finder.query.clear();
            finder.kind = None;
            finder.cursor = 0;
        }
        finder.open = true;
        finder.focus_input = true;
        ctx.memory_mut(|m| m.request_focus(egui::Id::new(QUERY)));
    }

    pub(super) fn workspace_find_window(&mut self, ctx: &egui::Context) {
        if !self.workspace_find.open {
            return;
        }
        let mut finder = std::mem::take(&mut self.workspace_find);
        let outcome = finder.show(ctx, self);
        self.workspace_find = finder;
        let (kind, reference, work) = match outcome {
            FindOutcome::None => return,
            FindOutcome::SwitchToCommands => {
                self.stage.palette.toggle();
                self.stage.palette.open = true;
                ctx.request_repaint();
                return;
            }
            FindOutcome::Open(kind, reference, work) => (kind, reference, work),
        };
        self.command_bench.open = false;
        self.file_history = Default::default();
        match kind {
            Kind::Person => {
                self.show_person(&reference);
                self.profile_view = people::ProfileView::Overview;
            }
            Kind::Activity => self.open_home_activity(&reference),
            Kind::Event => event::open(self, &reference, &work),
            Kind::TaskRole => self.open_task_board(&work),
            Kind::Delivery => self.open_home_delivery(&reference, &work),
            Kind::Request => {
                if let Some((id, _)) = reference
                    .strip_prefix("human_request:")
                    .and_then(|r| r.rsplit_once('@'))
                {
                    self.show_human_request(id);
                }
            }
            Kind::File => {
                if !work.is_empty() {
                    self.select_activity(&work);
                }
                self.open_resource(ctx, reference.clone());
                // A global result need not belong to the package visible behind Find.
                self.delivery_desk.set_return(&reference, None);
            }
        }
    }
}

impl Finder {
    fn release_memory(&mut self) {
        self.query.clear();
        self.query.shrink_to_fit();
        self.kind = None;
        self.index.clear_and_shrink();
        self.hits.clear();
        self.hits.shrink_to_fit();
        self.all_count = 0;
        self.kind_counts = [0; 6];
        self.cursor = 0;
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.focus_input = false;
        self.previous_focus = None;
        self.release_memory();
    }

    fn show(&mut self, ctx: &egui::Context, app: &App) -> FindOutcome {
        let field_id = egui::Id::new(QUERY);
        let opening = std::mem::take(&mut self.focus_input);
        let (up, down, page_up, page_down, enter, tab_next, tab_prev, switch_cmd_shortcut) =
            if !egui::Popup::is_any_open(ctx) {
                ctx.input_mut(|input| {
                    let shift_tab =
                        input.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab);
                    let plain_tab =
                        !shift_tab && input.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
                    let cmd_k = input.consume_shortcut(&stage::palette::SHORTCUT);
                    (
                        input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                        input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                        input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp),
                        input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown),
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                        plain_tab,
                        shift_tab,
                        cmd_k,
                    )
                })
            } else {
                (false, false, false, false, false, false, false, false)
            };
        if tab_next || tab_prev {
            ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
        let mut switch_to_commands = switch_cmd_shortcut;
        let size = ctx.content_rect().size();
        let tight = size.x < 340.0_f32 || size.y < 310.0_f32;
        let margin = if tight { 6 } else { 14 };
        let nav_moved = up || down || page_up || page_down;
        let mut chosen = None;
        let id = egui::Id::new(OVERLAY);
        let dark = ctx.style().visuals.dark_mode;
        let p = theme::Palette::new(dark);
        let elevated_scrim = if dark {
            Color32::from_rgba_unmultiplied(7, 8, 11, 188)
        } else {
            Color32::from_rgba_unmultiplied(24, 21, 18, 86)
        };
        let modal_shadow = egui::Shadow {
            offset: [0, 18],
            blur: 44,
            spread: 4,
            color: Color32::from_black_alpha(if dark { 180 } else { 54 }),
        };
        let area = egui::Modal::default_area(id).anchor(
            egui::Align2::CENTER_TOP,
            egui::vec2(
                0.0_f32,
                if tight {
                    4.0_f32
                } else {
                    (size.y * 0.145_f32).clamp(116.0_f32, 164.0_f32)
                },
            ),
        );
        let frame = egui::Frame::popup(&ctx.style())
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border_for(p.accent)))
            .corner_radius(11)
            .inner_margin(margin)
            .shadow(modal_shadow);
        let mut close_clicked = false;
        let response = egui::Modal::new(id)
            .area(area)
            .frame(frame)
            .backdrop_color(elevated_scrim)
            .show(ctx, |ui| {
                let modal_w = (size.x - 2.0_f32 * f32::from(margin) - 16.0_f32)
                    .clamp(1.0_f32, 616.0_f32);
                ui.set_width(modal_w);
                ui.spacing_mut().item_spacing.y = if tight { 4.0_f32 } else { 7.0_f32 };

                // Unified Studio Modal Header (OUTSIDE search TextEdit, matching Command & Jump 1:1)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    ui.label(
                        design::semibold(
                            if tight { "Find" } else { "Workspace Find" },
                            if tight { 14.5_f32 } else { 16.0_f32 },
                        )
                        .color(p.text),
                    );
                    if !tight {
                        if let Some(ws_leaf) = app
                            .root
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                        {
                            egui::Frame::new()
                                .fill(p.field)
                                .stroke(Stroke::new(0.75_f32, p.hairline))
                                .corner_radius(4)
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(stage::model::clip(ws_leaf, 22))
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    );
                                });
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let close_btn = egui::Button::new(
                            RichText::new("Esc")
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        )
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.border))
                        .corner_radius(5)
                        .small();
                        if ui
                            .add(close_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Close Workspace Find (Esc)")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                        if !tight {
                            let cmd_key = if cfg!(target_os = "macos") {
                                "⌘K"
                            } else {
                                "Ctrl+K"
                            };
                            let mut switch_job = egui::text::LayoutJob::default();
                            switch_job.append(
                                cmd_key,
                                0.0_f32,
                                egui::TextFormat::simple(
                                    FontId::monospace(10.0_f32),
                                    p.ink(p.accent),
                                ),
                            );
                            switch_job.append(
                                " Commands",
                                0.0_f32,
                                egui::TextFormat::simple(
                                    FontId::new(11.0_f32, theme::font_medium()),
                                    p.muted,
                                ),
                            );
                            let cmd_btn = egui::Button::new(switch_job)
                                .fill(p.field)
                                .stroke(Stroke::new(0.75_f32, p.border))
                                .corner_radius(5)
                                .small();
                            if ui
                                .add(cmd_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Switch to Command & Jump Palette ({cmd_key})"
                                ))
                                .clicked()
                            {
                                switch_to_commands = true;
                            }
                        }
                    });
                });

                // Framed Precision Search Plate containing ONLY `[🔍] [TextEdit] [×]`
                let has_query = !self.query.is_empty();
                let mut cleared_query = false;
                let input_has_focus = ctx.memory(|m| m.has_focus(field_id));
                let mut field_response: Option<egui::Response> = None;
                let input_font_sz = if tight { 13.5_f32 } else { 14.0_f32 };
                let bar_h = ui
                    .fonts_mut(|f| f.row_height(&FontId::proportional(input_font_sz)))
                    .max(ui.spacing().interact_size.y);
                let search_plate_resp = egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(
                        if input_has_focus { 1.25_f32 } else { 0.85_f32 },
                        if input_has_focus { p.accent } else { p.border },
                    ))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(9, 6))
                    .show(ui, |ui| {
                        let inner_w = ui.available_width().max(40.0_f32);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, bar_h),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if has_query {
                                    let (clear_rect, clear_resp) = ui.allocate_exact_size(
                                        egui::vec2(22.0_f32, 22.0_f32),
                                        egui::Sense::click(),
                                    );
                                    let clear_resp = clear_resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Clear search query");
                                    if clear_resp.hovered() || clear_resp.has_focus() {
                                        ui.painter().circle_filled(
                                            clear_rect.center(),
                                            10.0_f32,
                                            p.hover,
                                        );
                                    }
                                    theme::paint_icon(
                                        ui.painter(),
                                        clear_rect.shrink(5.5_f32),
                                        Icon::Close,
                                        if clear_resp.hovered() {
                                            p.text
                                        } else {
                                            p.muted
                                        },
                                    );
                                    if clear_resp.clicked() {
                                        cleared_query = true;
                                    }
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                        let (icon_r, _) = ui.allocate_exact_size(
                                            egui::vec2(14.0_f32, 14.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        theme::paint_icon(
                                            ui.painter(),
                                            icon_r,
                                            Icon::Search,
                                            if input_has_focus { p.accent } else { p.muted },
                                        );
                                        let edit_w = ui.available_width().max(40.0_f32);
                                        let resp = ui.add(
                                            egui::TextEdit::singleline(&mut self.query)
                                                .id(field_id)
                                                .frame(false)
                                                .lock_focus(true)
                                                .font(FontId::proportional(input_font_sz))
                                                .hint_text(if tight {
                                                    "Find in workspace…"
                                                } else {
                                                    "Find in workspace — name, file, format, or #event…"
                                                })
                                                .desired_width(edit_w),
                                        );
                                        field_response = Some(resp);
                                    },
                                );
                            },
                        );
                    })
                    .response;
                if input_has_focus {
                    ui.painter().rect_stroke(
                        search_plate_resp.rect.expand(1.5_f32),
                        8,
                        Stroke::new(
                            2.0_f32,
                            p.accent.gamma_multiply(if dark { 0.18_f32 } else { 0.13_f32 }),
                        ),
                        egui::StrokeKind::Outside,
                    );
                }
                if close_clicked {
                    ui.close();
                }
                let field = field_response.expect("search input rendered");
                if cleared_query {
                    self.query.clear();
                    if !field.has_focus() {
                        field.request_focus();
                    }
                }
                if opening && !field.has_focus() {
                    field.request_focus();
                }

                let query_changed = opening || field.changed() || cleared_query;

                // Direct #event or exact event handle navigation works regardless of active
                // category filter; parse BEFORE touching or scanning the catalogue index.
                if let Some(address) = event::Address::parse(&self.query) {
                    if query_changed {
                        self.all_count = 0;
                        self.kind_counts = [0; 6];
                        self.hits.clear();
                        self.cursor = 0;
                    }
                    if (tab_next || tab_prev) && !field.has_focus() {
                        field.request_focus();
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        design::pill_tag(ui, "DIRECT TIMELINE JUMP", p.accent, true, true);
                        ui.label(
                            RichText::new("Press Enter to jump directly to this recorded event.")
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                    });
                    ui.add_space(2.0_f32);
                    chosen = address.result(ui, app, enter);
                    return;
                }

                // Capture prior selected identity BEFORE refreshing `self.index.entries`
                // so live background updates preserve the highlighted row without shifting.
                let prev_selected = (!query_changed && self.index.may_refresh(app))
                    .then(|| self.selected_key())
                    .flatten();
                let refreshed = self.index.refresh(app);
                if query_changed || refreshed {
                    let (all, counts, hits) = self.index.search_and_counts(&self.query, self.kind);
                    self.all_count = all;
                    self.kind_counts = counts;
                    self.hits = hits;
                    let keep = (!query_changed).then_some(prev_selected).flatten();
                    self.cursor = keep
                        .and_then(|(kind, reference)| {
                            self.hits.iter().position(|i| {
                                let e = &self.index.entries[*i];
                                e.kind == kind && e.reference == reference
                            })
                        })
                        .unwrap_or(0);
                }

                let mut cycled_kind = false;
                if tab_next || tab_prev {
                    let len = Kind::FILTERS.len() + 1;
                    let pos = self
                        .kind
                        .and_then(Kind::filter_index)
                        .map_or(0, |idx| idx + 1);
                    let mut next = pos;
                    for _ in 0..len {
                        next = if tab_next {
                            (next + 1) % len
                        } else {
                            (next + len - 1) % len
                        };
                        let non_empty = next == 0 || self.kind_counts[next - 1] > 0;
                        if non_empty || next == pos {
                            break;
                        }
                    }
                    self.kind = if next == 0 {
                        None
                    } else {
                        Some(Kind::FILTERS[next - 1])
                    };
                    cycled_kind = true;
                }

                let changed_kind = self.kind_filters(ui) || cycled_kind;
                if changed_kind {
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    self.hits = self.index.search(&self.query, self.kind);
                    self.cursor = 0;
                }

                let (wide_row_h, narrow_row_h) = row_metrics(ui);
                let narrow = ui.available_width() < 260.0_f32;
                let row_h = if narrow { narrow_row_h } else { wide_row_h };
                let row_stride = row_h + 3.0_f32;

                let footer_reserve = if tight { 34.0_f32 } else { 42.0_f32 };
                let avail_below = (ctx.content_rect().bottom()
                    - ui.cursor().top()
                    - f32::from(margin)
                    - footer_reserve
                    - 10.0_f32)
                    .max(row_h);
                let list_max_h = avail_below.min((size.y * 0.60_f32).max(row_h * 7.0_f32));
                let page_step = (list_max_h / row_stride).floor().max(1.0_f32) as usize;

                if up {
                    self.cursor = self.cursor.saturating_sub(1);
                }
                if down {
                    self.cursor = (self.cursor + 1).min(self.hits.len().saturating_sub(1));
                }
                if page_up {
                    self.cursor = self.cursor.saturating_sub(page_step);
                }
                if page_down {
                    self.cursor = (self.cursor + page_step).min(self.hits.len().saturating_sub(1));
                }

                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(5.0_f32);

                if self.hits.is_empty() {
                    let mut reset_kind = false;
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(0.85_f32, p.hairline))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(14, 14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if app.snapshot.status.is_null() && app.error.is_none() {
                                    design::inline_calm_spinner(ui, 16.0_f32, p.accent);
                                } else {
                                    let (ic_r, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(24.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().rect_filled(ic_r, 6, p.plinth);
                                    ui.painter().rect_stroke(
                                        ic_r,
                                        6,
                                        Stroke::new(0.75_f32, p.border),
                                        egui::StrokeKind::Inside,
                                    );
                                    theme::paint_icon(
                                        ui.painter(),
                                        ic_r.shrink(5.5_f32),
                                        Icon::Search,
                                        p.muted,
                                    );
                                }
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                                    ui.label(
                                        design::semibold(
                                            if app.snapshot.status.is_null()
                                                && app.error.is_some()
                                            {
                                                "Workspace data is unavailable"
                                            } else if app.snapshot.status.is_null() {
                                                "Opening workspace…"
                                            } else if self.query.trim().is_empty() {
                                                "No items in this category"
                                            } else {
                                                "No matching items"
                                            },
                                            13.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new(if self.kind.is_some()
                                            && self.all_count > 0
                                        {
                                            format!(
                                                "{} available across all categories.",
                                                counted(
                                                    self.all_count as u64,
                                                    "match is",
                                                    "matches are"
                                                )
                                            )
                                        } else {
                                            "Tip: Type #123 to jump directly to a recorded timeline event.".to_owned()
                                        })
                                        .size(11.5_f32)
                                        .color(p.muted),
                                    );
                                });
                            });
                            if self.kind.is_some() && self.all_count > 0 {
                                ui.add_space(8.0_f32);
                                if ui
                                    .small_button(format!(
                                        "Show all {} matches",
                                        self.all_count
                                    ))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    reset_kind = true;
                                }
                            }
                        });
                    if reset_kind {
                        self.kind = None;
                        self.hits = self.index.search(&self.query, None);
                        self.cursor = 0;
                        field.request_focus();
                    }
                    return;
                }

                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt((OVERLAY, "results"))
                    .auto_shrink([false, true])
                    .max_height(list_max_h);
                if opening || query_changed || changed_kind {
                    scroll = scroll.vertical_scroll_offset(0.0_f32);
                }

                let query_folded = self.query.trim().to_lowercase();
                let query_tokens: Vec<&str> = query_folded.split_whitespace().collect();
                let query_exact = index::is_exact_reference(&query_folded, &query_tokens);
                if !narrow {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        scroll.show_rows(ui, wide_row_h, self.hits.len(), |ui, row_range| {
                            let mut active_scrolled = false;
                            let content_top =
                                ui.max_rect().top() - row_range.start as f32 * row_stride;
                            for position in row_range {
                                let entry_idx = self.hits[position];
                                let entry = &self.index.entries[entry_idx];
                                let active = position == self.cursor;
                                let matched_work_title = (!entry.work.is_empty())
                                    .then(|| {
                                        app.stage
                                            .model
                                            .work(&entry.work)
                                            .map(|w| w.title.as_str())
                                            .or_else(|| {
                                                app.home_index
                                                    .activity(&entry.work)
                                                    .map(|a| a.title.as_str())
                                            })
                                    })
                                    .flatten();
                                let row_resp = render_result_row(
                                    ui,
                                    app,
                                    entry.kind,
                                    &entry.reference,
                                    &entry.title,
                                    &entry.subtitle,
                                    &entry.actor,
                                    &entry.badge,
                                    &entry.members,
                                    &query_tokens,
                                    matched_work_title,
                                    active,
                                    false,
                                    wide_row_h,
                                    |id| self.index.is_persona(id),
                                    || {
                                        self.index.match_reason(
                                            entry_idx,
                                            &query_tokens,
                                            query_exact,
                                        )
                                    },
                                );
                                if active && nav_moved {
                                    row_resp.scroll_to_me(None);
                                    active_scrolled = true;
                                }
                                if row_resp.clicked() {
                                    chosen = Some((
                                        entry.kind,
                                        entry.reference.clone(),
                                        entry.work.clone(),
                                    ));
                                }
                            }
                            if nav_moved && !active_scrolled && self.cursor < self.hits.len() {
                                let target_top = content_top + self.cursor as f32 * row_stride;
                                let target_rect = egui::Rect::from_min_max(
                                    egui::pos2(ui.max_rect().left(), target_top),
                                    egui::pos2(ui.max_rect().right(), target_top + wide_row_h),
                                );
                                ui.scroll_to_rect(target_rect, None);
                            }
                        });
                    });
                } else {
                    scroll.show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                        for (position, &entry_idx) in self.hits.iter().enumerate() {
                            let entry = &self.index.entries[entry_idx];
                            let active = position == self.cursor;
                            let matched_work_title = (!entry.work.is_empty())
                                .then(|| {
                                    app.stage
                                        .model
                                        .work(&entry.work)
                                        .map(|w| w.title.as_str())
                                        .or_else(|| {
                                            app.home_index
                                                .activity(&entry.work)
                                                .map(|a| a.title.as_str())
                                        })
                                })
                                .flatten();
                            let row_resp = render_result_row(
                                ui,
                                app,
                                entry.kind,
                                &entry.reference,
                                &entry.title,
                                &entry.subtitle,
                                &entry.actor,
                                &entry.badge,
                                &entry.members,
                                &query_tokens,
                                matched_work_title,
                                active,
                                true,
                                narrow_row_h,
                                |id| self.index.is_persona(id),
                                || {
                                    self.index.match_reason(
                                        entry_idx,
                                        &query_tokens,
                                        query_exact,
                                    )
                                },
                            );
                            if active && nav_moved {
                                row_resp.scroll_to_me(None);
                            }
                            if row_resp.clicked() {
                                chosen = Some((
                                    entry.kind,
                                    entry.reference.clone(),
                                    entry.work.clone(),
                                ));
                            }
                        }
                    });
                }
                if chosen.is_none() && enter {
                    if let Some(&entry_idx) = self.hits.get(self.cursor) {
                        let entry = &self.index.entries[entry_idx];
                        chosen = Some((
                            entry.kind,
                            entry.reference.clone(),
                            entry.work.clone(),
                        ));
                    }
                }

                ui.add_space(5.0_f32);
                design::divider_h(ui);
                ui.add_space(5.0_f32);

                // Unified Modal Footer: `X of Y results` left,
                // `[↑ ↓] Move · [Tab] Filter · [↵] Open · [Esc] Close` right
                let hit_count = self.hits.len();
                let count_label = if hit_count == 0 {
                    "0 results".to_owned()
                } else if hit_count == 1 {
                    "1 of 1 result".to_owned()
                } else {
                    format!(
                        "{} of {}",
                        self.cursor + 1,
                        counted(hit_count as u64, "result", "results")
                    )
                };
                let wide_footer = !tight && ui.available_width() >= 420.0_f32;
                let dot_col = p.muted_subtle();
                if wide_footer {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(design::mono_bold(&count_label, 10.5_f32).color(p.muted));
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                keycap_hint(ui, "Esc", "Close");
                                ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                                keycap_hint(ui, "↵", "Open");
                                if ui.available_width() >= 210.0_f32 {
                                    ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                                    keycap_hint(ui, "Tab", "Filter");
                                }
                                ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                                keycap_hint(ui, "↑ ↓", "Move");
                            },
                        );
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(design::mono_bold(&count_label, 10.5_f32).color(p.muted));
                    });
                    if !tight {
                        ui.add_space(2.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            keycap_hint(ui, "↑ ↓", "Move");
                            ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                            keycap_hint(ui, "↵", "Open");
                            ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                            keycap_hint(ui, "Esc", "Close");
                        });
                    }
                }
            });
        let modal_rect = response.response.rect;
        let layer_painter = ctx.layer_painter(response.response.layer_id);
        layer_painter.rect_stroke(
            modal_rect.expand(2.5_f32),
            13,
            Stroke::new(
                2.0_f32,
                p.accent.gamma_multiply(if dark { 0.14_f32 } else { 0.09_f32 }),
            ),
            egui::StrokeKind::Outside,
        );
        layer_painter.rect_stroke(
            modal_rect.expand(0.5_f32),
            11,
            Stroke::new(
                1.0_f32,
                p.ink(p.accent).gamma_multiply(if dark { 0.34_f32 } else { 0.24_f32 }),
            ),
            egui::StrokeKind::Outside,
        );
        design::specimen_card_chrome(
            &layer_painter,
            modal_rect,
            11.0_f32,
            Some(p.accent),
            p,
            dark,
        );
        if switch_to_commands {
            self.close();
            ctx.memory_mut(|m| m.surrender_focus(field_id));
            ctx.request_repaint();
            return FindOutcome::SwitchToCommands;
        }
        let dismissed_cleanly = close_clicked
            || (response.should_close()
                && (!response.backdrop_response.clicked()
                    || ctx
                        .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                        .is_none_or(|pos| !modal_rect.contains(pos))));
        if chosen.is_some() || dismissed_cleanly {
            if chosen.is_some() {
                self.close();
            } else {
                self.open = false;
                self.focus_input = false;
                self.release_memory();
            }
            ctx.memory_mut(|m| m.surrender_focus(field_id));
            ctx.request_repaint();
        }
        match chosen {
            Some((kind, reference, work)) => FindOutcome::Open(kind, reference, work),
            None => FindOutcome::None,
        }
    }

    fn selected_key(&self) -> Option<(Kind, String)> {
        let entry = self.index.entries.get(*self.hits.get(self.cursor)?)?;
        Some((entry.kind, entry.reference.clone()))
    }

    fn kind_filters(&mut self, ui: &mut Ui) -> bool {
        let previous = self.kind;
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;

        if ui.available_width() < 360.0_f32 {
            let selected_label = match previous {
                None => format!("All ({})", self.all_count),
                Some(k) => {
                    let count = k.filter_index().map_or(0, |idx| self.kind_counts[idx]);
                    format!("{} ({count})", kind_filter_label(k))
                }
            };
            egui::ComboBox::from_id_salt("find-type")
                .selected_text(selected_label)
                .width(ui.available_width().min(190.0_f32))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.kind, None, format!("All ({})", self.all_count));
                    for (idx, &kind) in Kind::FILTERS.iter().enumerate() {
                        ui.selectable_value(
                            &mut self.kind,
                            Some(kind),
                            format!("{} ({})", kind_filter_label(kind), self.kind_counts[idx]),
                        );
                    }
                });
        } else {
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);
                ui.horizontal_wrapped(|ui| {
                    let render_tab = |ui: &mut Ui,
                                      label: &str,
                                      count: usize,
                                      active: bool,
                                      accent: Color32,
                                      tint_label: bool,
                                      tooltip: String|
                     -> bool {
                        let empty = count == 0 && !active;
                        let active_fill = p.panel.lerp_to_gamma(
                            accent,
                            if dark { 0.18_f32 } else { 0.12_f32 },
                        );
                        let label_text = if active {
                            design::semibold(label, 12.0_f32)
                        } else {
                            design::medium(label, 12.0_f32)
                        };
                        let label_g = egui::WidgetText::from(label_text).into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let count_g = egui::WidgetText::from(
                            RichText::new(count.to_string()).monospace().size(11.0_f32),
                        )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let pad_x = 8.0_f32;
                        let pad_y = 3.5_f32;
                        let gap = 5.0_f32;
                        let total_w =
                            (pad_x * 2.0_f32 + label_g.size().x + gap + count_g.size().x).ceil();
                        let total_h = (label_g.size().y.max(count_g.size().y) + pad_y * 2.0_f32)
                            .max(22.0_f32)
                            .ceil();
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(total_w, total_h),
                            egui::Sense::click(),
                        );
                        let hovered = resp.hovered();
                        let fill = if active {
                            active_fill
                        } else if hovered {
                            p.hover.gamma_multiply(0.65_f32)
                        } else {
                            Color32::TRANSPARENT
                        };
                        if fill != Color32::TRANSPARENT {
                            ui.painter().rect_filled(rect, 6.0_f32, fill);
                        }
                        if resp.has_focus() {
                            ui.painter().rect_stroke(
                                rect,
                                6.0_f32,
                                Stroke::new(1.1_f32, p.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                        let surface = if fill == Color32::TRANSPARENT {
                            p.panel
                        } else {
                            fill
                        };
                        let label_col = if active {
                            if tint_label {
                                p.ink_on(accent, active_fill)
                            } else {
                                p.ink_on(p.text, active_fill)
                            }
                        } else if hovered {
                            p.ink_on(p.text, surface)
                        } else if empty {
                            p.muted_subtle().gamma_multiply(0.62_f32)
                        } else {
                            p.muted
                        };
                        let count_col = if active {
                            p.ink_on(accent, active_fill)
                        } else if hovered {
                            p.ink_on(p.muted, surface)
                        } else if empty {
                            p.muted_subtle().gamma_multiply(0.54_f32)
                        } else {
                            p.muted_subtle()
                        };
                        let label_x = rect.left() + pad_x;
                        let label_w = label_g.size().x;
                        let label_h = label_g.size().y;
                        let count_h = count_g.size().y;
                        ui.painter().galley(
                            egui::pos2(label_x, rect.center().y - label_h * 0.5_f32),
                            label_g,
                            label_col,
                        );
                        ui.painter().galley(
                            egui::pos2(label_x + label_w + gap, rect.center().y - count_h * 0.5_f32),
                            count_g,
                            count_col,
                        );
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                active,
                                format!("{label} ({count})"),
                            )
                        });
                        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tooltip)
                            .clicked()
                    };

                    if render_tab(
                        ui,
                        "All",
                        self.all_count,
                        self.kind.is_none(),
                        p.accent,
                        false,
                        format!(
                            "Show all {} across every category",
                            counted(self.all_count as u64, "match", "matches")
                        ),
                    ) {
                        self.kind = None;
                    }

                    for (idx, &kind) in Kind::FILTERS.iter().enumerate() {
                        let count = self.kind_counts[idx];
                        let active = self.kind == Some(kind);
                        let lbl = kind_filter_label(kind);
                        let tip = if active {
                            format!("Showing {lbl} · Click to show all categories")
                        } else {
                            format!(
                                "Filter to {lbl} ({})",
                                counted(count as u64, "match", "matches")
                            )
                        };
                        if render_tab(ui, lbl, count, active, kind.accent(), true, tip) {
                            self.kind = if active { None } else { Some(kind) };
                        }
                    }
                });
            });
        }
        self.kind != previous
    }
}

fn kind_filter_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Activity => "Work",
        Kind::TaskRole => "Commitments",
        Kind::Delivery => "Deliverables",
        other => other.filter(),
    }
}

fn kind_short_badge(kind: Kind) -> &'static str {
    match kind {
        Kind::Activity => "WORK",
        Kind::TaskRole => "COMMITMENT",
        Kind::Delivery => "DELIVERABLE",
        other => other.short_badge(),
    }
}

fn match_reason_label(reason: MatchReason) -> &'static str {
    match reason {
        MatchReason::Member => "MATCHED FILE",
        MatchReason::Activity => "WORK",
        other => other.label(),
    }
}

fn normalize_find_subtitle(kind: Kind, detail: &str) -> std::borrow::Cow<'_, str> {
    match kind {
        Kind::Activity => {
            if let Some(rest) = detail.strip_prefix("Activity  ·  ") {
                return std::borrow::Cow::Owned(format!("Work  ·  {rest}"));
            }
            if let Some(rest) = detail.strip_prefix("Activity · ") {
                return std::borrow::Cow::Owned(format!("Work · {rest}"));
            }
        }
        Kind::Delivery => {
            if let Some(rest) = detail.strip_prefix("Delivery  ·  ") {
                return std::borrow::Cow::Owned(format!("Deliverable  ·  {rest}"));
            }
            if let Some(rest) = detail.strip_prefix("Delivery · ") {
                return std::borrow::Cow::Owned(format!("Deliverable · {rest}"));
            }
        }
        Kind::TaskRole => {
            if let Some(rest) = detail.strip_prefix("Human role  ·  ") {
                return std::borrow::Cow::Owned(format!("Commitment  ·  {rest}"));
            }
            if let Some(rest) = detail.strip_prefix("Human role · ") {
                return std::borrow::Cow::Owned(format!("Commitment · {rest}"));
            }
        }
        _ => {}
    }
    std::borrow::Cow::Borrowed(detail)
}

/// Match-centered middle elision for single-line titles: when a query hit sits past the
/// right truncation edge, middle-elide around the match so the highlighted substring is
/// guaranteed visible (e.g. `Write a concise markdown… notes/storage.md`).
fn elide_around_match<'a>(
    ui: &Ui,
    text: &'a str,
    tokens: &[&str],
    font_size: f32,
    max_width: f32,
) -> std::borrow::Cow<'a, str> {
    if tokens.is_empty() || text.len() < 16 {
        return std::borrow::Cow::Borrowed(text);
    }
    let spans = match_spans(text, tokens);
    let Some(&(m_start, m_end)) = spans.first() else {
        return std::borrow::Cow::Borrowed(text);
    };
    let font_id = FontId::proportional(font_size);
    let full_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id.clone(), Color32::PLACEHOLDER)
        .size()
        .x;
    if full_w <= max_width {
        return std::borrow::Cow::Borrowed(text);
    }
    let to_end_w = ui
        .painter()
        .layout_no_wrap(
            text[..m_end].to_owned(),
            font_id.clone(),
            Color32::PLACEHOLDER,
        )
        .size()
        .x;
    if to_end_w <= max_width - 14.0_f32 {
        return std::borrow::Cow::Borrowed(text);
    }

    // Build a clean middle-elided string keeping an opening anchor + `… ` + match neighborhood.
    let mut prefix_end = text
        .char_indices()
        .take(22)
        .last()
        .map_or(0, |(i, c)| i + c.len_utf8())
        .min(m_start);
    if let Some(ws) = text[..prefix_end].rfind(char::is_whitespace) {
        if ws >= 10 {
            prefix_end = ws;
        }
    }
    let mut tail_start = text[..m_start]
        .char_indices()
        .rev()
        .nth(14)
        .map_or(0, |(i, _)| i);
    if tail_start > 0 {
        if let Some(ws) = text[tail_start..m_start].find(char::is_whitespace) {
            let cand = tail_start + ws + 1;
            if cand <= m_start && text.is_char_boundary(cand) {
                tail_start = cand;
            }
        }
    }
    let tail_raw = &text[tail_start..];
    let tail_trimmed = tail_raw.trim_start();
    if tail_start <= prefix_end {
        return if tail_start > 0 {
            std::borrow::Cow::Owned(format!("…{tail_trimmed}"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
    }
    let prefix_trimmed = text[..prefix_end].trim_end();
    let trimmed_ws = tail_raw.len() - tail_trimmed.len();
    let candidate = format!("{prefix_trimmed}… {tail_trimmed}");
    let rel_match_end = m_end.saturating_sub(tail_start + trimmed_ws);
    let mut cand_match_end =
        (prefix_trimmed.len() + "… ".len() + rel_match_end).min(candidate.len());
    while cand_match_end < candidate.len() && !candidate.is_char_boundary(cand_match_end) {
        cand_match_end += 1;
    }
    let cand_w = ui
        .painter()
        .layout_no_wrap(
            candidate[..cand_match_end].to_owned(),
            font_id,
            Color32::PLACEHOLDER,
        )
        .size()
        .x;
    if cand_w <= max_width - 4.0_f32 {
        std::borrow::Cow::Owned(candidate)
    } else {
        std::borrow::Cow::Owned(format!("…{tail_trimmed}"))
    }
}

struct PillSpec {
    text: String,
    fg: Color32,
    bg: Color32,
    border: Color32,
}

fn row_metrics(ui: &Ui) -> (f32, f32) {
    let title_line_h = ui.fonts_mut(|f| f.row_height(&FontId::proportional(14.5_f32)));
    let sub_line_h = ui.fonts_mut(|f| f.row_height(&FontId::proportional(12.0_f32)));
    let wide_row_h = (title_line_h + sub_line_h + 14.0_f32).max(52.0_f32);
    let narrow_row_h = (title_line_h * 3.0_f32 + sub_line_h * 2.0_f32 + 14.0_f32).max(98.0_f32);
    (wide_row_h, narrow_row_h)
}

#[allow(clippy::too_many_arguments)]
fn result_row(
    ui: &mut Ui,
    app: &App,
    kind: Kind,
    reference: &str,
    heading: &str,
    detail: &str,
    meta: &RowMeta<'_>,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width().max(40.0_f32);
    let narrow = width < 260.0_f32;
    let (wide_row_h, narrow_row_h) = row_metrics(ui);
    let row_h = if narrow { narrow_row_h } else { wide_row_h };
    render_result_row(
        ui,
        app,
        kind,
        reference,
        heading,
        detail,
        meta.actor,
        meta.badge,
        meta.members,
        meta.tokens,
        None,
        selected,
        narrow,
        row_h,
        |id| app.is_persona(id),
        || meta.match_reason,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_result_row(
    ui: &mut Ui,
    app: &App,
    kind: Kind,
    reference: &str,
    heading: &str,
    detail: &str,
    actor: &str,
    badge: &str,
    members: &[String],
    tokens: &[&str],
    matched_work_title: Option<&str>,
    selected: bool,
    narrow: bool,
    row_h: f32,
    is_persona: impl Fn(&str) -> bool,
    match_reason: impl FnOnce() -> Option<MatchReason>,
) -> egui::Response {
    let width = ui.available_width().max(40.0_f32);

    // Allocate / check visibility BEFORE any match_reason, file_format_badge,
    // is_persona, layout_no_wrap, or highlighted_galley work.
    let preallocated = if !narrow {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, row_h), egui::Sense::click());
        if !ui.is_rect_visible(rect) {
            return response;
        }
        Some((rect, response))
    } else {
        let probe_rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, row_h));
        if !ui.is_rect_visible(probe_rect) {
            let (_rect, response) =
                ui.allocate_exact_size(egui::vec2(width, row_h), egui::Sense::click());
            return response;
        }
        None
    };

    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let is_persona_row = !narrow && kind == Kind::Person && is_persona(reference);
    let actor_is_persona = !narrow && !actor.is_empty() && is_persona(actor);
    let file_format =
        (kind == Kind::File && (!narrow || selected)).then(|| file_format_badge(heading));
    let row_bg = if selected {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.10_f32 })
    } else {
        p.panel
    };
    let is_superseded = kind == Kind::File && detail.contains("Earlier edition");
    let row_accent = file_format
        .as_ref()
        .map_or_else(|| kind.accent(), |(_, col, _)| *col);
    let row_accent_ink = p.ink_on(row_accent, row_bg);
    let quiet_pill = |text: String| -> PillSpec {
        let bg = p.field;
        PillSpec {
            text,
            fg: p.ink_on(p.muted, bg),
            bg,
            border: p.border.gamma_multiply(0.70_f32),
        }
    };
    let subtle_tinted_pill = |text: String, tone: Color32| -> PillSpec {
        let bg = row_bg.lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.09_f32 });
        let fg = p.ink_on(tone, bg);
        PillSpec {
            text,
            fg,
            bg,
            border: p.border_for(tone).gamma_multiply(0.75_f32),
        }
    };

    // Pre-compute calm right-aligned pills (strictly capped to <= 2) & persona attribution sigils.
    let resolved_reason = if !narrow { match_reason() } else { None };
    let mut pills: Vec<PillSpec> = Vec::new();
    let mut inline_sigils: Vec<&str> = Vec::new();
    if !narrow {
        if let Some(reason) = resolved_reason {
            let lbl = match_reason_label(reason).to_owned();
            if matches!(reason, MatchReason::Filename | MatchReason::Member) {
                pills.push(subtle_tinted_pill(lbl, reason.accent()));
            } else {
                pills.push(quiet_pill(lbl));
            }
        }
        match kind {
            Kind::File => {
                if let Some(rev) = reference
                    .rsplit_once('@')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
                {
                    if rev > 1 && !is_superseded {
                        pills.push(subtle_tinted_pill(format!("v{rev} · Current"), p.amber));
                    } else if is_superseded {
                        pills.push(quiet_pill(format!("v{rev} · Earlier")));
                    } else {
                        pills.push(quiet_pill(format!("v{rev}")));
                    }
                }
                if actor_is_persona {
                    inline_sigils.push(actor);
                }
            }
            Kind::Person => {
                if !badge.is_empty() {
                    pills.push(subtle_tinted_pill(badge.to_owned(), p.amber));
                }
                pills.push(quiet_pill(kind_short_badge(kind).to_owned()));
            }
            Kind::Activity => {
                for m in members.iter().take(3) {
                    inline_sigils.push(m.as_str());
                }
                let lbl = if badge.eq_ignore_ascii_case("CONVERSATION") {
                    "EVENING TEA"
                } else {
                    kind_short_badge(kind)
                };
                pills.push(quiet_pill(lbl.to_owned()));
            }
            Kind::Delivery => {
                // Strict icon grammar: Delivery icon on left, author persona orb on right.
                // Omit redundant `[1 file]` pill (subtitle already lists file count / matched file).
                if actor_is_persona {
                    inline_sigils.push(actor);
                }
                pills.push(quiet_pill(kind_short_badge(kind).to_owned()));
            }
            Kind::Request => {
                if actor_is_persona {
                    inline_sigils.push(actor);
                }
                let lbl = if badge.is_empty() {
                    kind_short_badge(kind)
                } else {
                    badge
                };
                pills.push(quiet_pill(lbl.to_owned()));
            }
            Kind::TaskRole => {
                pills.push(quiet_pill(kind_short_badge(kind).to_owned()));
            }
            Kind::Event => {
                if !badge.is_empty() {
                    pills.push(quiet_pill(badge.to_owned()));
                }
                pills.push(quiet_pill(kind_short_badge(kind).to_owned()));
            }
        }
        pills.truncate(2);
    }

    let measured_pills: Vec<(std::sync::Arc<egui::Galley>, Color32, Color32, Color32)> = pills
        .into_iter()
        .map(|spec| {
            let galley = ui
                .painter()
                .layout_no_wrap(spec.text, FontId::monospace(10.5_f32), spec.fg);
            (galley, spec.fg, spec.bg, spec.border)
        })
        .collect();

    let sigil_size = 18.0_f32;
    let sigil_gap = 3.0_f32;
    let sigils_w = if inline_sigils.is_empty() {
        0.0_f32
    } else {
        (inline_sigils.len() as f32) * (sigil_size + sigil_gap) + 3.0_f32
    };
    let enter_cue_w = if selected && !narrow { 18.0_f32 } else { 0.0_f32 };
    let pills_w: f32 = measured_pills
        .iter()
        .map(|(g, _, _, _)| g.size().x + 12.0_f32 + 4.0_f32)
        .sum();
    let right_reserve = if narrow {
        8.0_f32
    } else {
        (pills_w + sigils_w + enter_cue_w + 10.0_f32).min(width * 0.48_f32)
    };
    let left_inset = if narrow { 10.0_f32 } else { 52.0_f32 };
    let text_max_w = (width - left_inset - right_reserve).max(40.0_f32);

    // Unified warm-amber match highlight (identical across Ctrl+K and Ctrl+F titles & subtitles)
    let match_bg = if dark {
        Color32::from_rgba_unmultiplied(243, 187, 136, 22)
    } else {
        Color32::from_rgba_unmultiplied(238, 178, 88, 64)
    };
    let title_base = if is_superseded && !selected {
        p.ink_on(p.text, row_bg).gamma_multiply(0.74_f32)
    } else {
        p.ink_on(p.text, row_bg)
    };
    let sub_base = if is_superseded && !selected {
        p.ink_on(p.muted, row_bg).gamma_multiply(0.82_f32)
    } else {
        p.ink_on(p.muted, row_bg)
    };
    let match_fg = if dark {
        Color32::from_rgb(243, 187, 136)
    } else {
        p.ink_on(p.amber, row_bg.blend(match_bg))
    };
    let (raw_heading, owned_detail) = if kind == Kind::File {
        file_row_display(heading, detail)
    } else {
        (heading, None)
    };
    let norm_detail = normalize_find_subtitle(kind, owned_detail.as_deref().unwrap_or(detail));
    // For Delivery MEMBER matches, explicitly surface the matched member filename in the subtitle!
    let matched_delivery_file: Option<String> = if kind == Kind::Delivery && !tokens.is_empty() {
        app.stage.model.delivery(reference).and_then(|d| {
            d.artifacts.iter().find_map(|art| {
                let leaf = if !art.name.trim().is_empty() {
                    art.name.trim()
                } else {
                    art.path.rsplit('/').next().unwrap_or(art.path.as_str()).trim()
                };
                let folded_path = art.path.to_lowercase();
                let folded_name = leaf.to_lowercase();
                tokens
                    .iter()
                    .any(|t| !t.is_empty() && (folded_name.contains(t) || folded_path.contains(t)))
                    .then(|| leaf.to_owned())
            })
        })
    } else {
        None
    };
    let sub_max_w = (width - left_inset - 10.0_f32).max(40.0_f32);
    let base_detail: std::borrow::Cow<'_, str> = match matched_delivery_file {
        Some(ref fname) if !norm_detail.contains(fname.as_str()) => {
            std::borrow::Cow::Owned(format!("{norm_detail}  ·  File: {fname}"))
        }
        _ => norm_detail,
    };
    let display_detail: std::borrow::Cow<'_, str> =
        if resolved_reason == Some(MatchReason::Activity) && !tokens.is_empty() {
            if let Some(work_title) = matched_work_title.map(str::trim).filter(|s| !s.is_empty()) {
                let heading_folded = raw_heading.to_lowercase();
                let detail_folded = base_detail.to_lowercase();
                let visible_has_tokens = tokens.iter().all(|t| {
                    t.is_empty() || heading_folded.contains(t) || detail_folded.contains(t)
                });
                if !visible_has_tokens {
                    if base_detail.trim().is_empty() {
                        let prefix_w = ui
                            .painter()
                            .layout_no_wrap(
                                "Work: ".to_owned(),
                                FontId::proportional(12.0_f32),
                                Color32::PLACEHOLDER,
                            )
                            .size()
                            .x;
                        let elided_work_title = elide_around_match(
                            ui,
                            work_title,
                            tokens,
                            12.0_f32,
                            (sub_max_w - prefix_w - 8.0_f32).max(60.0_f32),
                        );
                        std::borrow::Cow::Owned(format!("Work: {elided_work_title}"))
                    } else {
                        let prefix = format!("{base_detail}  ·  Work: ");
                        let prefix_w = ui
                            .painter()
                            .layout_no_wrap(
                                prefix.clone(),
                                FontId::proportional(12.0_f32),
                                Color32::PLACEHOLDER,
                            )
                            .size()
                            .x;
                        let avail_for_work = sub_max_w - prefix_w - 8.0_f32;
                        if avail_for_work >= 120.0_f32 {
                            let elided_work_title = elide_around_match(
                                ui,
                                work_title,
                                tokens,
                                12.0_f32,
                                avail_for_work,
                            );
                            std::borrow::Cow::Owned(format!("{prefix}{elided_work_title}"))
                        } else {
                            let raw_combined = format!("{prefix}{work_title}");
                            let elided_combined = elide_around_match(
                                ui,
                                &raw_combined,
                                tokens,
                                12.0_f32,
                                (sub_max_w - 8.0_f32).max(40.0_f32),
                            );
                            std::borrow::Cow::Owned(elided_combined.into_owned())
                        }
                    }
                } else {
                    base_detail
                }
            } else {
                base_detail
            }
        } else {
            base_detail
        };
    let display_heading: std::borrow::Cow<'_, str> = if narrow {
        std::borrow::Cow::Borrowed(raw_heading)
    } else {
        elide_around_match(ui, raw_heading, tokens, 14.5_f32, text_max_w)
    };
    let title = highlighted_galley(
        ui,
        display_heading.as_ref(),
        tokens,
        14.5_f32,
        title_base,
        match_fg,
        match_bg,
        text_max_w,
        if narrow { 3 } else { 1 },
    );
    let subtitle = highlighted_galley(
        ui,
        display_detail.as_ref(),
        tokens,
        12.0_f32,
        sub_base,
        match_fg,
        match_bg,
        sub_max_w,
        if narrow { 2 } else { 1 },
    );
    let clipped = title.elided || subtitle.elided;
    let (rect, response) = match preallocated {
        Some(pair) => pair,
        None => {
            let height = (title.size().y + subtitle.size().y + 14.0_f32).max(52.0_f32);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
            if !ui.is_rect_visible(rect) {
                return response;
            }
            (rect, response)
        }
    };
    let hovered = response.hovered() || response.has_focus();

    {
        // Unified selection style: warm copper wash + hairline copper border + inset 2.5px
        // warm-copper pill bar (ZERO teal-stripe-inside-copper clash!).
        if selected {
            ui.painter().rect_filled(rect, 6, row_bg);
            ui.painter().rect_stroke(
                rect,
                6,
                Stroke::new(0.95_f32, p.accent.gamma_multiply(0.55_f32)),
                egui::StrokeKind::Inside,
            );
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 3.0_f32, rect.top() + 6.0_f32),
                egui::pos2(rect.left() + 5.5_f32, rect.bottom() - 6.0_f32),
            );
            ui.painter()
                .rect_filled(bar, 2, p.ink_on(p.accent, row_bg));
        } else if hovered {
            ui.painter().rect_filled(rect, 6, p.hover);
            ui.painter().rect_stroke(
                rect,
                6,
                Stroke::new(0.85_f32, p.border),
                egui::StrokeKind::Inside,
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect,
                6,
                Stroke::new(1.1_f32, p.accent),
                egui::StrokeKind::Inside,
            );
        }

        // Strict Left Emblem Contract: ALWAYS Entity Type (`MD`, Work, Delivery, Request,
        // Commitment, Event) — Persona Astrolabe sigil ONLY on `Kind::Person` rows!
        if !narrow {
            let emblem_rect = egui::Rect::from_center_size(
                rect.left_center() + egui::vec2(26.0_f32, 0.0_f32),
                egui::Vec2::splat(32.0_f32),
            );
            if is_persona_row {
                app.paint_persona_sigil(ui, emblem_rect, reference, None);
            } else if let Some((ext_code, fmt_col, _)) = &file_format {
                let alpha_scale = if is_superseded && !selected { 0.68_f32 } else { 1.0_f32 };
                let med_bg = p
                    .panel
                    .lerp_to_gamma(*fmt_col, if dark { 0.18_f32 } else { 0.12_f32 } * alpha_scale);
                let ink = p.ink_on(*fmt_col, med_bg).gamma_multiply(alpha_scale);
                ui.painter().rect_filled(emblem_rect, 6, med_bg);
                ui.painter().rect_stroke(
                    emblem_rect,
                    6,
                    Stroke::new(0.85_f32, ink.gamma_multiply(0.42_f32)),
                    egui::StrokeKind::Inside,
                );
                let g = ui.painter().layout_no_wrap(
                    ext_code.clone(),
                    FontId::new(11.0_f32, theme::font_mono_bold()),
                    ink,
                );
                ui.painter().galley(
                    egui::pos2(
                        emblem_rect.center().x - g.size().x * 0.5_f32,
                        emblem_rect.center().y - g.size().y * 0.5_f32,
                    ),
                    g,
                    ink,
                );
            } else {
                ui.painter().rect_filled(emblem_rect, 6, p.plinth);
                ui.painter().rect_stroke(
                    emblem_rect,
                    6,
                    Stroke::new(0.85_f32, row_accent_ink.gamma_multiply(0.38_f32)),
                    egui::StrokeKind::Inside,
                );
                theme::paint_icon(
                    ui.painter(),
                    emblem_rect.shrink(7.0_f32),
                    kind.icon(),
                    p.ink_on(row_accent, p.plinth),
                );
            }
        }

        // Paint title + subtitle galleys
        let title_top = rect.left_top() + egui::vec2(left_inset, 6.0_f32);
        let sub_top = title_top + egui::vec2(0.0_f32, title.size().y + 3.0_f32);
        let title_center_y = title_top.y + title.size().y * 0.5_f32;
        ui.painter().galley(title_top, title, title_base);
        ui.painter().galley(sub_top, subtitle, sub_base);

        // Paint right-aligned `↵` active cue, calm metadata pills, and persona attribution orbs
        if !narrow {
            let right_min_x = title_top.x + text_max_w + 4.0_f32;
            let mut cursor_x = rect.right() - 8.0_f32;
            if selected {
                let cue_g = ui.painter().layout_no_wrap(
                    "↵".to_owned(),
                    FontId::monospace(11.5_f32),
                    p.ink_on(p.accent, row_bg).gamma_multiply(0.85_f32),
                );
                let cue_w = cue_g.size().x;
                let cue_left = cursor_x - cue_w;
                if cue_left >= right_min_x {
                    ui.painter().galley(
                        egui::pos2(cue_left, title_center_y - cue_g.size().y * 0.5_f32),
                        cue_g,
                        p.ink_on(p.accent, row_bg).gamma_multiply(0.85_f32),
                    );
                    cursor_x = cue_left - 6.0_f32;
                }
            }
            for (galley, fg, bg, border) in &measured_pills {
                let pill_w = galley.size().x + 12.0_f32;
                let pill_h = (galley.size().y + 4.0_f32).max(18.0_f32);
                let pill_left = cursor_x - pill_w;
                if pill_left < right_min_x {
                    break;
                }
                let pill_rect = egui::Rect::from_min_size(
                    egui::pos2(pill_left, title_center_y - pill_h * 0.5_f32),
                    egui::vec2(pill_w, pill_h),
                );
                ui.painter().rect(
                    pill_rect,
                    4,
                    *bg,
                    Stroke::new(0.75_f32, *border),
                    egui::StrokeKind::Inside,
                );
                ui.painter().galley(
                    egui::pos2(
                        pill_rect.center().x - galley.size().x * 0.5_f32,
                        pill_rect.center().y - galley.size().y * 0.5_f32,
                    ),
                    galley.clone(),
                    *fg,
                );
                cursor_x = pill_left - 4.0_f32;
            }
            for &sigil_id in inline_sigils.iter().rev() {
                let sig_left = cursor_x - sigil_size;
                if sig_left < right_min_x {
                    break;
                }
                let sig_rect = egui::Rect::from_min_size(
                    egui::pos2(sig_left, title_center_y - sigil_size * 0.5_f32),
                    egui::Vec2::splat(sigil_size),
                );
                app.paint_persona_sigil(ui, sig_rect, sigil_id, None);
                cursor_x = sig_left - sigil_gap;
            }
        }
    }

    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            format!("{display_heading} · {display_detail}"),
        )
    });
    response.context_menu(|ui| {
        ui.small(reference);
        if ui.button("Copy reference").clicked() {
            ui.ctx().copy_text(reference.to_owned());
            ui.close();
        }
    });
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if clipped {
        response.on_hover_ui(|ui| {
            let viewport = ui.ctx().content_rect();
            let hover_w = (viewport.width() - 24.0_f32).clamp(1.0_f32, 460.0_f32);
            ui.set_max_width(hover_w);
            // Hover popups close on wheel input. Offer an honest bounded
            // preview rather than a scrollbar that cannot remain usable.
            let preview = |text: &str, font_size: f32, color: Color32, rows: usize| {
                let mut job = egui::text::LayoutJob::simple(
                    text.to_owned(),
                    FontId::proportional(font_size),
                    color,
                    hover_w,
                );
                job.wrap.max_rows = rows;
                job
            };
            let rows = ((viewport.height() * 0.35_f32) / 20.0_f32)
                .floor()
                .clamp(1.0_f32, 6.0_f32) as usize;
            ui.add(
                egui::Label::new(preview(heading, 15.0_f32, ui.visuals().text_color(), rows))
                    .wrap()
                    .show_tooltip_when_elided(false),
            );
            ui.add(
                egui::Label::new(preview(
                    display_detail.as_ref(),
                    12.5_f32,
                    ui.visuals().weak_text_color(),
                    2,
                ))
                .wrap()
                .show_tooltip_when_elided(false),
            );
            ui.weak("Open result for full details");
        })
    } else {
        response
    }
}

fn file_row_display<'a>(path: &'a str, detail: &str) -> (&'a str, Option<String>) {
    let Some((raw_dir, basename)) = path.rsplit_once(['/', '\\']) else {
        return (path, None);
    };
    let dir = raw_dir
        .trim_start_matches("./")
        .trim_end_matches(['/', '\\']);
    if dir.is_empty() || dir == "." || basename.is_empty() {
        return (path, None);
    }
    let rest = detail
        .strip_prefix("File  ·  ")
        .or_else(|| detail.strip_prefix("File · "))
        .unwrap_or(detail);
    let subtitle = if rest.is_empty() {
        format!("{dir}/")
    } else {
        format!("{dir}/  ·  {rest}")
    };
    (basename, Some(subtitle))
}

fn file_format_badge(path: &str) -> (String, Color32, &'static str) {
    let filename = path.rsplit('/').next().unwrap_or(path);
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_gerber = matches!(
        ext.as_str(),
        "gbr"
            | "ger"
            | "gerber"
            | "gbrjob"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "exc"
    ) || widgets::is_numbered_gerber_ext(&ext);
    if is_gerber {
        let code = if !ext.is_empty() && ext.len() <= 4 {
            ext.to_ascii_uppercase()
        } else {
            "GBR".to_owned()
        };
        return (code, GERBER_COLOR, "GERBER");
    }
    match ext.as_str() {
        "kicad_pcb" => ("PCB".to_owned(), EDA_COLOR, "EDA"),
        "kicad_sch" => ("SCH".to_owned(), EDA_COLOR, "EDA"),
        "kicad_pro" | "kicad_prl" => ("KPRO".to_owned(), EDA_COLOR, "EDA"),
        "kicad_sym" => ("SYM".to_owned(), EDA_COLOR, "EDA"),
        "kicad_mod" => ("MOD".to_owned(), EDA_COLOR, "EDA"),
        "markdown" => ("MD".to_owned(), TEAL, "MD"),
        "sqlite3" | "sqlite" => ("SQL".to_owned(), PURPLE, "DATA"),
        _ => {
            let (tag, col) = widgets::format_pill(path);
            let code = if !ext.is_empty() && ext.len() <= 4 {
                ext.to_ascii_uppercase()
            } else {
                tag.to_owned()
            };
            (code, col, tag)
        }
    }
}

fn match_spans(text: &str, tokens: &[&str]) -> Vec<(usize, usize)> {
    if tokens.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut folded = String::with_capacity(text.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let encoded = lc.encode_utf8(&mut buf);
            folded.push_str(encoded);
            for _ in 0..encoded.len() {
                byte_map.push((orig_start, orig_end));
            }
        }
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for &tok in tokens {
        if tok.is_empty() {
            continue;
        }
        let mut search_from = 0usize;
        while let Some(rel) = folded[search_from..].find(tok) {
            let f_start = search_from + rel;
            let f_end = f_start + tok.len();
            if let (Some(&(o_start, _)), Some(&(_, o_end))) =
                (byte_map.get(f_start), byte_map.get(f_end.saturating_sub(1)))
            {
                if o_start < o_end
                    && text.is_char_boundary(o_start)
                    && text.is_char_boundary(o_end)
                {
                    spans.push((o_start, o_end));
                }
            }
            search_from = f_end.max(search_from + 1);
            while search_from < folded.len() && !folded.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

#[allow(clippy::too_many_arguments)]
fn highlighted_galley(
    ui: &Ui,
    text: &str,
    tokens: &[&str],
    font_size: f32,
    base_color: Color32,
    match_fg: Color32,
    match_bg: Color32,
    max_width: f32,
    max_rows: usize,
) -> std::sync::Arc<egui::Galley> {
    let font_id = FontId::proportional(font_size);
    let match_font = FontId::new(font_size, theme::font_semibold());
    let spans = match_spans(text, tokens);
    let mut job = egui::text::LayoutJob::default();
    if spans.is_empty() {
        job.append(text, 0.0_f32, egui::TextFormat::simple(font_id, base_color));
    } else {
        let base_fmt = egui::TextFormat::simple(font_id, base_color);
        let mut match_fmt = egui::TextFormat::simple(match_font, match_fg);
        match_fmt.background = match_bg;
        let mut cursor = 0usize;
        for (start, end) in spans {
            if start > cursor {
                job.append(&text[cursor..start], 0.0_f32, base_fmt.clone());
            }
            if end > start {
                job.append(&text[start..end], 0.0_f32, match_fmt.clone());
            }
            cursor = end;
        }
        if cursor < text.len() {
            job.append(&text[cursor..], 0.0_f32, base_fmt);
        }
    }
    job.wrap.max_width = max_width.max(1.0_f32);
    job.wrap.max_rows = max_rows;
    job.wrap.break_anywhere = max_rows == 1;
    ui.painter().layout_job(job)
}

fn keycap_hint(ui: &mut Ui, key: &str, action: &str) {
    let p = theme::palette(ui);
    if ui.layout().main_dir() == egui::Direction::RightToLeft {
        ui.label(design::medium(action, 10.5_f32).color(p.muted));
        design::paint_keycap(ui, key, p);
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            design::paint_keycap(ui, key, p);
            ui.label(design::medium(action, 10.5_f32).color(p.muted));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finder_close_clears_and_shrinks_index_and_buffers() {
        let mut finder = Finder {
            open: true,
            focus_input: true,
            query: "searchable query text ".repeat(16),
            kind: Some(Kind::File),
            hits: (0..64).collect(),
            all_count: 64,
            kind_counts: [1, 2, 3, 4, 5, 49],
            cursor: 5,
            ..Default::default()
        };
        finder.index.seed_for_test(64);
        assert!(finder.index.entries.capacity() >= 64);
        assert!(finder.hits.capacity() >= 64);
        assert!(finder.query.capacity() > 0);
        assert!(finder.index.generation.is_some());

        finder.close();

        assert!(!finder.open);
        assert!(!finder.focus_input);
        assert!(finder.previous_focus.is_none());
        assert!(finder.kind.is_none());
        assert_eq!(finder.all_count, 0);
        assert_eq!(finder.kind_counts, [0; 6]);
        assert_eq!(finder.cursor, 0);
        assert!(finder.query.is_empty());
        assert_eq!(finder.query.capacity(), 0);
        assert!(finder.hits.is_empty());
        assert_eq!(finder.hits.capacity(), 0);
        assert!(finder.index.generation.is_none());
        assert!(finder.index.entries.is_empty());
        assert_eq!(finder.index.entries.capacity(), 0);
    }
}
