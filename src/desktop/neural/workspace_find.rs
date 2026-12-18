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
        // Let embedded document viewers (Files / Delivery Desk) handle Ctrl+F for in-document find.
        let canvas_viewer_active = matches!(self.tool, Some(Tool::Artifacts | Tool::Delivery))
            && self.dialog.is_none()
            && !self.workspace_find.open;
        let open_f = !canvas_viewer_active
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
    pub(super) fn close(&mut self) {
        self.open = false;
        self.focus_input = false;
        self.previous_focus = None;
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
        let mut switch_to_commands = switch_cmd_shortcut;
        let size = ctx.content_rect().size();
        let tight = size.x < 340.0_f32 || size.y < 310.0_f32;
        let margin = if tight { 6 } else { 14 };
        let nav_moved = up || down || page_up || page_down;
        let mut chosen = None;
        let id = egui::Id::new(OVERLAY);
        let dark = ctx.style().visuals.dark_mode;
        let p = theme::Palette::new(dark);
        let area = egui::Modal::default_area(id).anchor(
            egui::Align2::CENTER_TOP,
            egui::vec2(
                0.0_f32,
                if tight {
                    4.0_f32
                } else {
                    (size.y * 0.09_f32).clamp(8.0_f32, 84.0_f32)
                },
            ),
        );
        let frame = egui::Frame::popup(&ctx.style())
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(10)
            .inner_margin(margin)
            .shadow(p.elevated_shadow());
        let response = egui::Modal::new(id)
            .area(area)
            .frame(frame)
            .backdrop_color(p.backdrop_scrim())
            .show(ctx, |ui| {
                let modal_w = (size.x - 2.0_f32 * f32::from(margin) - 16.0_f32)
                    .clamp(1.0_f32, 650.0_f32);
                ui.set_width(modal_w);
                ui.spacing_mut().item_spacing.y = if tight { 4.0_f32 } else { 7.0_f32 };

                // Spotlight-style top bar: single search plate with ⌘K Commands trigger and single Esc button
                let has_query = !self.query.is_empty();
                let mut cleared_query = false;
                let mut close_clicked = false;
                let input_has_focus = ctx.memory(|m| m.has_focus(field_id));
                let mut field_response: Option<egui::Response> = None;
                let input_font_sz = if tight { 13.5_f32 } else { 15.0_f32 };
                let bar_h = ui
                    .fonts_mut(|f| f.row_height(&FontId::proportional(input_font_sz)))
                    .max(ui.spacing().interact_size.y);
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(
                        if input_has_focus { 1.25_f32 } else { 0.85_f32 },
                        if input_has_focus { p.accent } else { p.border },
                    ))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        let inner_w = ui.available_width().max(40.0_f32);
                        ui.allocate_ui_with_layout(
                            egui::vec2(inner_w, bar_h),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                let close_btn = egui::Button::new(
                                    RichText::new("Esc")
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.muted),
                                )
                                .fill(p.panel)
                                .stroke(Stroke::new(0.75_f32, p.border))
                                .corner_radius(4)
                                .small();
                                if ui
                                    .add(close_btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Close search palette (Esc)")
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
                                    let clicked = ui
                                        .scope(|ui| {
                                            let w = &mut ui.visuals_mut().widgets;
                                            w.inactive.fg_stroke = Stroke::new(1.0_f32, p.muted);
                                            w.hovered.weak_bg_fill = p.hover;
                                            w.hovered.bg_fill = p.hover;
                                            w.hovered.bg_stroke = Stroke::NONE;
                                            w.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
                                            w.active.weak_bg_fill = p.selection;
                                            w.active.bg_fill = p.selection;
                                            w.active.bg_stroke = Stroke::NONE;
                                            w.active.fg_stroke = Stroke::new(1.0_f32, p.text);
                                            ui.add(
                                                egui::Button::new(
                                                    RichText::new(format!("{cmd_key} Commands"))
                                                        .size(11.0_f32),
                                                )
                                                .frame_when_inactive(false)
                                                .corner_radius(4)
                                                .small()
                                                .wrap_mode(egui::TextWrapMode::Extend),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "Switch to Command & Jump Palette ({cmd_key})"
                                            ))
                                            .clicked()
                                        })
                                        .inner;
                                    if clicked {
                                        switch_to_commands = true;
                                    }
                                }
                                if has_query {
                                    let (clear_rect, clear_resp) = ui.allocate_exact_size(
                                        egui::vec2(18.0_f32, 18.0_f32),
                                        egui::Sense::click(),
                                    );
                                    let clear_resp = clear_resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Clear search query");
                                    if clear_resp.hovered() || clear_resp.has_focus() {
                                        ui.painter().rect_filled(clear_rect, 4.0_f32, p.hover);
                                    }
                                    theme::paint_icon(
                                        ui.painter(),
                                        clear_rect.shrink(4.0_f32),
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
                                            egui::vec2(15.0_f32, 15.0_f32),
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
                    });
                if close_clicked {
                    ui.close();
                }
                let field = field_response.expect("search input rendered");
                if cleared_query {
                    self.query.clear();
                    field.request_focus();
                }
                if opening {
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
                    let next = if tab_next {
                        (pos + 1) % len
                    } else {
                        (pos + len - 1) % len
                    };
                    self.kind = if next == 0 {
                        None
                    } else {
                        Some(Kind::FILTERS[next - 1])
                    };
                    cycled_kind = true;
                }

                let changed_kind = self.kind_filters(ui) || cycled_kind;
                if changed_kind {
                    field.request_focus();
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

                // Footer: result readout on left, precision keycap hints on right
                let hit_count = self.hits.len();
                let count_label = if hit_count > 1 {
                    format!("{} of {}", self.cursor + 1, counted(hit_count as u64, "result", "results"))
                } else {
                    counted(hit_count as u64, "result", "results")
                };
                let wide_footer = !tight && ui.available_width() >= 420.0_f32;
                if wide_footer {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new(&count_label)
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                keycap_hint(ui, "Enter", "Open");
                                if ui.available_width() >= 180.0_f32 {
                                    keycap_hint(ui, "Tab", "Filter");
                                }
                                keycap_hint(ui, "↑ ↓", "Select");
                            },
                        );
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new(&count_label)
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                    });
                    if !tight {
                        ui.add_space(2.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            keycap_hint(ui, "↑ ↓", "Select");
                            keycap_hint(ui, "Enter", "Open");
                        });
                    }
                }
            });
        let layer_painter = ctx.layer_painter(response.response.layer_id);
        design::specimen_card_chrome(
            &layer_painter,
            response.response.rect,
            10.0_f32,
            Some(p.accent),
            p,
            dark,
        );
        if switch_to_commands {
            self.open = false;
            self.previous_focus = None;
            ctx.memory_mut(|m| m.surrender_focus(field_id));
            ctx.request_repaint();
            return FindOutcome::SwitchToCommands;
        }
        if chosen.is_some() || response.should_close() {
            self.open = false;
            ctx.memory_mut(|m| m.surrender_focus(field_id));
            if chosen.is_some() {
                self.previous_focus = None;
            }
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
                    format!("{} ({count})", k.filter())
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
                            format!("{} ({})", kind.filter(), self.kind_counts[idx]),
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
                            p.muted_subtle()
                        } else {
                            p.muted
                        };
                        let count_col = if active {
                            p.ink_on(accent, active_fill)
                        } else if hovered {
                            p.ink_on(p.muted, surface)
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
                        let tip = if active {
                            format!("Showing {} · Click to show all categories", kind.filter())
                        } else {
                            format!(
                                "Filter to {} ({})",
                                kind.filter(),
                                counted(count as u64, "match", "matches")
                            )
                        };
                        if render_tab(ui, kind.filter(), count, active, kind.accent(), true, tip) {
                            self.kind = if active { None } else { Some(kind) };
                        }
                    }
                });
            });
        }
        self.kind != previous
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
            .lerp_to_gamma(p.accent, if dark { 0.16_f32 } else { 0.12_f32 })
    } else {
        p.panel
    };
    let row_accent = file_format
        .as_ref()
        .map_or_else(|| kind.accent(), |(_, col, _)| *col);
    let row_accent_ink = p.ink_on(row_accent, row_bg);
    let tinted_pill = |text: String, tone: Color32| -> PillSpec {
        let bg = row_bg.lerp_to_gamma(tone, if dark { 0.20_f32 } else { 0.12_f32 });
        let fg = p.ink_on(tone, bg);
        PillSpec {
            text,
            fg,
            bg,
            border: p.border_for(tone),
        }
    };
    let quiet_pill = |text: String| -> PillSpec {
        let bg = p.field;
        PillSpec {
            text,
            fg: p.ink_on(p.muted, bg),
            bg,
            border: p.border.gamma_multiply(0.70_f32),
        }
    };

    // Pre-compute right-aligned pills (capped to max 2) & optional mini Astrolabe sigils
    let mut pills: Vec<PillSpec> = Vec::new();
    let mut inline_sigils: Vec<&str> = Vec::new();
    if !narrow {
        if let Some(reason) = match_reason() {
            pills.push(tinted_pill(reason.label().to_owned(), reason.accent()));
        }
        match kind {
            Kind::File => {
                // Left medallion already renders the format; avoid a redundant format pill.
                if let Some(rev) = reference
                    .rsplit_once('@')
                    .and_then(|(_, n)| n.parse::<u64>().ok())
                {
                    if rev > 1 {
                        pills.push(tinted_pill(format!("v{rev}"), p.amber));
                    } else {
                        pills.push(quiet_pill(format!("v{rev}")));
                    }
                }
                if !badge.is_empty() {
                    pills.push(quiet_pill(badge.to_owned()));
                }
                if actor_is_persona {
                    inline_sigils.push(actor);
                }
            }
            Kind::Person => {
                if !badge.is_empty() {
                    pills.push(tinted_pill(badge.to_owned(), p.amber));
                }
                pills.push(tinted_pill(kind.short_badge().to_owned(), row_accent));
            }
            Kind::Activity => {
                for m in members.iter().take(3) {
                    inline_sigils.push(m.as_str());
                }
                let label = if badge.is_empty() {
                    kind.short_badge()
                } else {
                    badge
                };
                pills.push(tinted_pill(label.to_owned(), row_accent));
            }
            Kind::Delivery => {
                if !badge.is_empty() {
                    pills.push(quiet_pill(badge.to_owned()));
                }
                pills.push(tinted_pill(kind.short_badge().to_owned(), row_accent));
            }
            Kind::Request => {
                let label = if badge.is_empty() {
                    kind.short_badge()
                } else {
                    badge
                };
                pills.push(tinted_pill(label.to_owned(), row_accent));
            }
            Kind::TaskRole => {
                pills.push(tinted_pill(kind.short_badge().to_owned(), row_accent));
            }
            Kind::Event => {
                if !badge.is_empty() {
                    let bg = p.field;
                    pills.push(PillSpec {
                        text: badge.to_owned(),
                        fg: p.ink_on(p.text, bg),
                        bg,
                        border: p.border,
                    });
                }
                pills.push(tinted_pill(kind.short_badge().to_owned(), row_accent));
            }
        }
        pills.truncate(2);
    }

    let measured_pills: Vec<(std::sync::Arc<egui::Galley>, Color32, Color32, Color32)> = pills
        .into_iter()
        .map(|spec| {
            let galley = ui
                .painter()
                .layout_no_wrap(spec.text, FontId::monospace(11.0_f32), spec.fg);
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
    let pills_w: f32 = measured_pills
        .iter()
        .map(|(g, _, _, _)| g.size().x + 12.0_f32 + 4.0_f32)
        .sum();
    let right_reserve = if narrow {
        8.0_f32
    } else {
        (pills_w + sigils_w + 10.0_f32).min(width * 0.45_f32)
    };
    let left_inset = if narrow { 10.0_f32 } else { 50.0_f32 };
    let text_max_w = (width - left_inset - right_reserve).max(40.0_f32);

    let match_bg = if dark {
        p.accent.gamma_multiply(0.25_f32)
    } else {
        Color32::from_rgb(245, 206, 118)
    };
    let title_base = p.ink_on(p.text, row_bg);
    let sub_base = p.ink_on(p.muted, row_bg);
    let match_fg = p.ink_on(
        if dark {
            Color32::from_rgb(255, 249, 238)
        } else {
            p.text
        },
        row_bg.blend(match_bg),
    );
    let (display_heading, owned_detail) = if kind == Kind::File {
        file_row_display(heading, detail)
    } else {
        (heading, None)
    };
    let display_detail = owned_detail.as_deref().unwrap_or(detail);
    let title = highlighted_galley(
        ui,
        display_heading,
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
        display_detail,
        tokens,
        12.0_f32,
        sub_base,
        match_fg,
        match_bg,
        (width - left_inset - 10.0_f32).max(40.0_f32),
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
        // Row plate surface + active left accent bar (unselected rows stay calm with no permanent border)
        if selected {
            ui.painter().rect_filled(rect, 6, row_bg);
            ui.painter().rect_stroke(
                rect,
                6,
                Stroke::new(1.0_f32, p.accent.gamma_multiply(0.65_f32)),
                egui::StrokeKind::Inside,
            );
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 1.5_f32, rect.top() + 5.0_f32),
                egui::pos2(rect.left() + 4.5_f32, rect.bottom() - 5.0_f32),
            );
            ui.painter().rect_filled(bar, 2, row_accent_ink);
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

        // Left Emblem: Optical Astrolabe sigil / Format Medallion / Category Icon Crest
        if !narrow {
            let emblem_rect = egui::Rect::from_center_size(
                rect.left_center() + egui::vec2(24.0_f32, 0.0_f32),
                egui::Vec2::splat(32.0_f32),
            );
            if is_persona_row {
                app.paint_persona_sigil(ui, emblem_rect, reference, None);
            } else if let Some((ext_code, fmt_col, _)) = &file_format {
                let med_bg = p
                    .panel
                    .lerp_to_gamma(*fmt_col, if dark { 0.22_f32 } else { 0.14_f32 });
                let ink = p.ink_on(*fmt_col, med_bg);
                ui.painter().rect_filled(emblem_rect, 6, med_bg);
                ui.painter().rect_stroke(
                    emblem_rect,
                    6,
                    Stroke::new(0.85_f32, ink.gamma_multiply(0.48_f32)),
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
            } else if actor_is_persona {
                app.paint_persona_sigil(ui, emblem_rect, actor, None);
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

        // Paint right-aligned pills + inline mini Astrolabe sigils on the title baseline
        if !narrow {
            let right_min_x = title_top.x + text_max_w + 4.0_f32;
            let mut cursor_x = rect.right() - 8.0_f32;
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
                    display_detail,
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
    let spans = match_spans(text, tokens);
    let mut job = egui::text::LayoutJob::default();
    if spans.is_empty() {
        job.append(text, 0.0_f32, egui::TextFormat::simple(font_id, base_color));
    } else {
        let base_fmt = egui::TextFormat::simple(font_id.clone(), base_color);
        let mut match_fmt = egui::TextFormat::simple(font_id, match_fg);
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
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0_f32;
        design::paint_keycap(ui, key, p);
        ui.label(RichText::new(action).size(11.0_f32).color(p.muted));
    });
}
