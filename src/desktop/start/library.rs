use super::*;
use eframe::egui::{Align2, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2};

impl App {
    pub(super) fn library(&mut self, ctx: &egui::Context) {
        let content_w = ctx.content_rect().width();
        let wide = content_w >= 920.0_f32;
        let wide_bar = content_w >= 1080.0_f32;
        let show_obs_pill = content_w >= 540.0_f32;
        let dark = self.library_dark;
        let p = theme::Palette::new(dark);
        let mut start_create_bar = false;
        let mut pick_folder_bar = false;
        let mut open_restore_bar = false;
        let mut toggle_theme_bar = false;
        let create_mode = self.create_mode;
        let busy = self.busy;

        let bar = egui::TopBottomPanel::top("library-header")
            .min_height(42.0_f32)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(egui::Margin::symmetric(14, 7)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(10.0_f32, 3.5_f32);
                let (back_to_workspaces, ()) = egui::Sides::new()
                    .shrink_left()
                    .height(28.0_f32)
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            paint_studio_monogram(ui, p);
                            let mut back = false;
                            if create_mode {
                                if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new(
                                            design::semibold("Persona Studio", 14.0_f32)
                                                .color(p.text),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Back to workspaces")
                                    .clicked()
                                {
                                    back = true;
                                }
                            } else {
                                ui.label(
                                    design::semibold("Persona Studio", 14.0_f32).color(p.text),
                                );
                            }
                            top_bar_divider(ui, p);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if create_mode {
                                        "New workspace"
                                    } else {
                                        "Workspaces"
                                    })
                                    .size(theme::BUTTON_TEXT)
                                    .color(p.muted),
                                )
                                .truncate(),
                            );
                            back
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                        let (theme_label, theme_hover) = if dark {
                            (
                                "Graphite",
                                "Current theme: Graphite dark — click to switch to Paper light",
                            )
                        } else {
                            (
                                "Paper",
                                "Current theme: Paper light — click to switch to Graphite dark",
                            )
                        };
                        let galley = egui::WidgetText::from(
                            RichText::new(theme_label).monospace().size(11.0_f32),
                        )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        // Keep pill width invariant across Graphite Dark & Paper Light so toggling
                        // themes never shifts the adjacent topbar buttons horizontally (0.0px delta).
                        let ref_w = egui::WidgetText::from(
                            RichText::new("Graphite").monospace().size(11.0_f32),
                        )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        )
                        .size()
                        .x;
                        let pill_w = (ref_w.max(galley.size().x) + 32.0_f32).ceil();
                        let (pill_rect, pill_resp) = ui.allocate_exact_size(
                            egui::vec2(pill_w, 26.0_f32),
                            Sense::click(),
                        );
                        pill_resp.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                ui.is_enabled(),
                                theme_label,
                            )
                        });
                        let pill_fill = if pill_resp.hovered() || pill_resp.has_focus() {
                            p.hover
                        } else {
                            p.field
                        };
                        let pill_border = if pill_resp.has_focus() {
                            Stroke::new(1.25_f32, p.accent)
                        } else if pill_resp.hovered() {
                            Stroke::new(1.0_f32, p.muted)
                        } else {
                            Stroke::new(
                                1.0_f32,
                                p.border
                                    .lerp_to_gamma(p.muted, if dark { 0.28_f32 } else { 0.55_f32 }),
                            )
                        };
                        ui.painter().rect(
                            pill_rect,
                            13.0_f32,
                            pill_fill,
                            pill_border,
                            egui::StrokeKind::Inside,
                        );
                        // Center the [icon (10px) + 6px gap + label] group inside the invariant pill
                        // so both "Graphite" and "Paper" sit optically balanced.
                        let content_w = 10.0_f32 + 6.0_f32 + galley.size().x;
                        let start_x = pill_rect.center().x - content_w * 0.5_f32;
                        // Paint crisp crescent moon (Graphite Dark) or 8-ray sun-compass (Paper Light).
                        let glyph_c = Pos2::new(start_x + 5.0_f32, pill_rect.center().y);
                        let glyph_col = p.ink_on(p.accent, pill_fill);
                        if dark {
                            ui.painter().circle_filled(glyph_c, 4.4_f32, glyph_col);
                            ui.painter().circle_filled(
                                Pos2::new(glyph_c.x + 2.1_f32, glyph_c.y - 1.5_f32),
                                3.7_f32,
                                pill_fill,
                            );
                        } else {
                            ui.painter().circle_filled(glyph_c, 2.5_f32, glyph_col);
                            for k in 0..8 {
                                let ang = (k as f32) * std::f32::consts::FRAC_PI_4;
                                let (sin_a, cos_a) = ang.sin_cos();
                                let inner = 3.6_f32;
                                let outer = if k % 2 == 0 { 5.4_f32 } else { 4.7_f32 };
                                ui.painter().line_segment(
                                    [
                                        Pos2::new(glyph_c.x + cos_a * inner, glyph_c.y + sin_a * inner),
                                        Pos2::new(glyph_c.x + cos_a * outer, glyph_c.y + sin_a * outer),
                                    ],
                                    Stroke::new(1.05_f32, glyph_col),
                                );
                            }
                        }
                        let fg = if pill_resp.hovered() {
                            p.text
                        } else {
                            p.ink_on(p.text, pill_fill)
                        };
                        let gh = galley.size().y;
                        ui.painter().galley(
                            Pos2::new(
                                start_x + 16.0_f32,
                                pill_rect.center().y - gh * 0.5_f32,
                            ),
                            galley,
                            fg,
                        );
                        if pill_resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(theme_hover)
                            .clicked()
                        {
                            toggle_theme_bar = true;
                        }

                        // Below 1080px, collapse utility actions into a quiet `⋯` menu.
                        if !wide_bar {
                            ui.scope(|ui| {
                                ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 2.0_f32);
                                let v = &mut ui.visuals_mut().widgets;
                                v.inactive.weak_bg_fill = Color32::TRANSPARENT;
                                v.inactive.bg_fill = Color32::TRANSPARENT;
                                v.inactive.bg_stroke = Stroke::NONE;
                                v.hovered.weak_bg_fill = p.hover;
                                v.hovered.bg_fill = p.hover;
                                v.hovered.bg_stroke = Stroke::new(1.0_f32, p.hairline);
                                v.open.weak_bg_fill = p.hover;
                                v.open.bg_fill = p.hover;
                                v.open.bg_stroke = Stroke::new(1.0_f32, p.border);
                                v.inactive.corner_radius = egui::CornerRadius::same(6);
                                v.hovered.corner_radius = egui::CornerRadius::same(6);
                                v.open.corner_radius = egui::CornerRadius::same(6);
                                ui.menu_button(
                                    design::semibold("⋯", 15.0_f32).color(p.muted),
                                    |ui| {
                                        ui.set_min_width(176.0_f32);
                                        if ui
                                            .add_enabled(!self.busy, egui::Button::new("Open folder…"))
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            pick_folder_bar = true;
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(!self.busy, egui::Button::new("Open by path…"))
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.open_path = true;
                                            self.open_path_focus = true;
                                            self.show_global_tracker = false;
                                            self.restore_desk = None;
                                            ui.close();
                                        }
                                        if ui
                                            .add_enabled(
                                                !self.busy,
                                                egui::Button::new("Restore archive…"),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            open_restore_bar = true;
                                            ui.close();
                                        }
                                        ui.separator();
                                        if !show_obs_pill
                                            && ui
                                                .button("LLM Observatory")
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                        {
                                            self.show_global_tracker = true;
                                            self.restore_desk = None;
                                            self.open_path = false;
                                            self.llm_tracker.force_refresh();
                                            ctx.request_repaint();
                                            ui.close();
                                        }
                                        if ui
                                            .button("File viewer")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(
                                                "Open File viewer — or drop files anywhere to inspect them",
                                            )
                                            .clicked()
                                        {
                                            file_desk::request(ctx, false);
                                            ui.close();
                                        }
                                    },
                                )
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Workspace actions");
                            });
                        }

                        if !self.create_mode
                            && ui
                                .add_enabled_ui(!self.busy, |ui| {
                                    ui.scope(|ui| {
                                        ui.spacing_mut().interact_size.y = 26.0_f32;
                                        ui.spacing_mut().button_padding = egui::vec2(11.0_f32, 3.0_f32);
                                        let v = &mut ui.visuals_mut().widgets;
                                        v.inactive.corner_radius = egui::CornerRadius::same(7);
                                        v.hovered.corner_radius = egui::CornerRadius::same(7);
                                        v.active.corner_radius = egui::CornerRadius::same(7);
                                        theme::primary_btn(ui, "+ New workspace")
                                    })
                                    .inner
                                })
                                .inner
                                .clicked()
                        {
                            start_create_bar = true;
                        }

                        // Fixed-width utility buttons anchor flush-right BEFORE the dynamic Observatory
                        // pill so telemetry hydration expands leftward with 0.0px shift on every button.
                        if wide_bar {
                            if ui
                                .add(top_bar_action("File viewer", p, dark))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Open File viewer — or drop files anywhere to inspect them",
                                )
                                .clicked()
                            {
                                file_desk::request(ctx, false);
                            }
                            if ui
                                .add_enabled(
                                    !self.busy,
                                    top_bar_action("Restore archive…", p, dark),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                open_restore_bar = true;
                            }
                            let open_resp = ui
                                .add_enabled(!self.busy, top_bar_action("Open folder…", p, dark))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Open a saved workspace folder (right-click to enter a path)");
                            if open_resp.clicked() {
                                pick_folder_bar = true;
                            }
                            open_resp.context_menu(|ui| {
                                if ui
                                    .add_enabled(!self.busy, egui::Button::new("Open by path…"))
                                    .clicked()
                                {
                                    self.open_path = true;
                                    self.open_path_focus = true;
                                    self.show_global_tracker = false;
                                    self.restore_desk = None;
                                    ui.close();
                                }
                            });
                            top_bar_divider(ui, p);
                            if crate::desktop::llm_tracker::ui::paint_topbar_pill(
                                ui,
                                &self.llm_tracker.global_summary,
                                true,
                                true,
                                p,
                                dark,
                            ) {
                                self.show_global_tracker = !self.show_global_tracker;
                                if self.show_global_tracker {
                                    self.restore_desk = None;
                                    self.open_path = false;
                                    self.llm_tracker.force_refresh();
                                }
                                ctx.request_repaint();
                            }
                        } else if show_obs_pill
                            && crate::desktop::llm_tracker::ui::paint_topbar_pill(
                                ui,
                                &self.llm_tracker.global_summary,
                                true,
                                true,
                                p,
                                dark,
                            )
                        {
                            self.show_global_tracker = !self.show_global_tracker;
                            if self.show_global_tracker {
                                self.restore_desk = None;
                                self.open_path = false;
                                self.llm_tracker.force_refresh();
                            }
                            ctx.request_repaint();
                        }
                        },
                    );
                if back_to_workspaces {
                    self.create_mode = false;
                }
            });
        let bar_rect = bar.response.rect;
        ctx.layer_painter(bar.response.layer_id).line_segment(
            [
                Pos2::new(bar_rect.left(), bar_rect.bottom() - 0.5_f32),
                Pos2::new(bar_rect.right(), bar_rect.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );
        if start_create_bar {
            self.begin_new_workspace(ctx);
        }
        if pick_folder_bar {
            self.choose_workspace(ctx);
        }
        if open_restore_bar {
            self.error = None;
            self.show_global_tracker = false;
            self.open_path = false;
            self.restore_desk = Some(restore::Form::default());
        }
        if self.create_mode {
            self.ensure_codex_probed(ctx);
            self.create_step_strip(ctx, wide);
            self.create_launch_bar(ctx, wide);
        }
        let pad = if wide { 22 } else { 14 };
        let central_frame = if self.create_mode {
            egui::Frame::new()
                .fill(theme::Palette::new(ctx.style().visuals.dark_mode).canvas)
                .inner_margin(egui::Margin::symmetric(pad, 12))
        } else {
            design::page_frame(ctx, pad)
        };
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("library-content", self.create_mode))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let avail_w = ui.available_width();
                        let width = avail_w.min(1180.0_f32);
                        let indent = ((avail_w - width) * 0.5_f32).max(0.0_f32);
                        let saved_spacing_x = ui.spacing().item_spacing.x;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            if indent > 0.5_f32 {
                                ui.add_space(indent);
                            }
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.x = saved_spacing_x;
                                ui.set_width(width);
                                if self.create_mode {
                                    self.connection_status(ui);
                                    ui.add_enabled_ui(!self.busy, |ui| self.setup(ui, ctx));
                                    ui.add_space(12.0_f32);
                                } else {
                                    if self.restore_desk.is_none() {
                                        self.connection_status(ui);
                                    }
                                    self.welcome(ui, ctx);
                                }
                            });
                        });
                    });
            });
        if self.restore_desk.is_some() {
            self.show_global_tracker = false;
            self.open_path = false;
            self.show_restore_desk(ctx);
        } else if self.show_global_tracker {
            self.open_path = false;
            let mut open = true;
            let mut open_ws: Option<PathBuf> = None;
            let popup_open_before = egui::Popup::is_any_open(ctx);
            let scrim_id = egui::Id::new("global-llm-tracker-scrim");
            let win_id = egui::Id::new("global-llm-tracker-win");
            let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
            ctx.set_sublayer(
                egui::LayerId::new(egui::Order::Foreground, scrim_id),
                egui::LayerId::new(egui::Order::Foreground, win_id),
            );
            let screen = ctx.content_rect();
            let viewport = if screen.width() > 26.0_f32 && screen.height() > 26.0_f32 {
                screen.shrink(12.0_f32)
            } else {
                screen
            };
            let modal_frame = egui::Frame::new()
                .fill(p.canvas)
                .stroke(Stroke::new(
                    1.0_f32,
                    p.border.lerp_to_gamma(p.muted, 0.25_f32),
                ))
                .corner_radius(egui::CornerRadius::same(12))
                .inner_margin(egui::Margin {
                    left: 16,
                    right: 16,
                    top: 12,
                    bottom: 18,
                })
                .shadow(p.elevated_shadow());
            let frame_chrome = modal_frame.total_margin().sum();
            let max_inner = (screen.size()
                - egui::vec2(24.0_f32, 24.0_f32)
                - frame_chrome
                - egui::vec2(2.0_f32, 2.0_f32))
            .max(egui::vec2(1.0_f32, 1.0_f32));
            let min_inner = egui::vec2(
                260.0_f32.min(max_inner.x),
                220.0_f32.min(max_inner.y),
            );
            let modal_w = (max_inner.x * 0.94_f32)
                .min((1300.0_f32 - frame_chrome.x).max(min_inner.x))
                .clamp(min_inner.x, max_inner.x);
            let modal_h = (max_inner.y * 0.92_f32)
                .min((920.0_f32 - frame_chrome.y).max(min_inner.y))
                .clamp(min_inner.y, max_inner.y);
            let prev_rect = ctx.memory(|m| m.area_rect(win_id));
            let win_resp = egui::Window::new("LLM Telemetry & Economics")
                .id(win_id)
                .order(egui::Order::Foreground)
                .title_bar(false)
                .collapsible(false)
                .resizable(true)
                .constrain_to(viewport)
                .min_size(min_inner)
                .max_size(max_inner)
                .default_size(egui::vec2(modal_w, modal_h))
                .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .frame(modal_frame)
                .show(ctx, |ui| {
                    let cur_max = ui.max_rect().size();
                    if cur_max.x > max_inner.x || cur_max.y > max_inner.y {
                        ui.set_max_size(cur_max.min(max_inner));
                    }
                    if design::sheet_header_bar(
                        ui,
                        "LLM Telemetry & Economics",
                        Some("Global · Across all local studios"),
                        true,
                    ) {
                        open = false;
                    }
                    ui.add_space(4.0_f32);
                    let (acts, _) = crate::desktop::llm_tracker::ui::show_console(
                        ui,
                        &mut self.llm_tracker,
                        false,
                        false,
                    );
                    for a in acts {
                        match a {
                            crate::desktop::llm_tracker::TrackerAction::OpenWorkspace(dir) => {
                                open_ws = Some(dir);
                            }
                            crate::desktop::llm_tracker::TrackerAction::OpenConnectionSettings => {}
                        }
                    }
                });
            let win_rect = win_resp.as_ref().map(|r| r.response.rect);
            if let Some(resp) = win_resp {
                let rect = resp.response.rect;
                if !viewport.contains_rect(rect) && prev_rect != Some(rect) {
                    ctx.request_repaint();
                }
                let chrome_rect = rect.intersect(viewport);
                let layer_painter = ctx.layer_painter(resp.response.layer_id);
                design::specimen_card_chrome(
                    &layer_painter,
                    chrome_rect,
                    12.0_f32,
                    Some(p.accent),
                    p,
                    dark,
                );
            }
            let scrim_dismiss = scrim_resp.clicked()
                && win_rect.is_none_or(|rect| {
                    ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                        .is_none_or(|pos| !rect.contains(pos))
                });
            if !popup_open_before
                && !egui::Popup::is_any_open(ctx)
                && ctx.memory(|m| m.top_modal_layer().is_none())
                && (scrim_dismiss
                    || (!ctx.wants_keyboard_input()
                        && ctx.input_mut(|i| {
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                        })))
            {
                open = false;
            }
            self.show_global_tracker = open;
            if let Some(ws) = open_ws {
                self.show_global_tracker = false;
                self.open(ctx, ws);
            }
        } else if self.open_path {
            let mut open = true;
            let mut submit_path = false;
            let popup_open_before = egui::Popup::is_any_open(ctx);
            let scrim_id = egui::Id::new("open-path-scrim");
            let win_id = egui::Id::new("open-workspace-by-path");
            let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
            ctx.set_sublayer(
                egui::LayerId::new(egui::Order::Foreground, scrim_id),
                egui::LayerId::new(egui::Order::Foreground, win_id),
            );
            let viewport = ctx.content_rect().shrink(14.0_f32);
            let modal_w = (viewport.width() - 32.0_f32).clamp(260.0_f32, 490.0_f32);
            let modal_frame = egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(
                    1.0_f32,
                    p.border.lerp_to_gamma(p.muted, 0.25_f32),
                ))
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::same(14))
                .shadow(p.elevated_shadow());
            let win_resp = egui::Window::new("Open workspace by path")
                .id(win_id)
                .order(egui::Order::Foreground)
                .title_bar(false)
                .frame(modal_frame)
                .collapsible(false)
                .resizable(false)
                .constrain_to(viewport)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .min_width(1.0_f32)
                .max_width(modal_w)
                .default_width(modal_w)
                .show(ctx, |ui| {
                    ui.set_width(modal_w);
                    let p = theme::palette(ui);
                    if design::sheet_header_bar(
                        ui,
                        "Open workspace by path",
                        Some("Enter the folder path of a saved persona workspace."),
                        true,
                    ) {
                        open = false;
                    }
                    let title = ui.label(
                        design::semibold("Workspace folder", 13.0_f32).color(p.text),
                    );
                    ui.add_space(4.0_f32);
                    let edit = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.existing_root)
                                .hint_text("/path/to/workspace…")
                                .desired_width(f32::INFINITY),
                        )
                        .labelled_by(title.id);
                    if std::mem::take(&mut self.open_path_focus) {
                        edit.request_focus();
                    }
                    let can_open = !self.busy && !self.existing_root.trim().is_empty();
                    if can_open
                        && edit.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        submit_path = true;
                    }
                    ui.add_space(10.0_f32);
                    design::divider_h(ui);
                    ui.add_space(8.0_f32);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                            if ui
                                .add_enabled_ui(can_open, |ui| {
                                    theme::primary_btn(ui, "Open workspace")
                                })
                                .inner
                                .clicked()
                            {
                                submit_path = true;
                            }
                            if theme::ghost_btn(ui, "Cancel").clicked() {
                                open = false;
                            }
                        });
                    });
                });
            let win_rect = win_resp.as_ref().map(|r| r.response.rect);
            if let Some(resp) = win_resp {
                let layer_painter = ctx.layer_painter(resp.response.layer_id);
                design::specimen_card_chrome(
                    &layer_painter,
                    resp.response.rect,
                    10.0_f32,
                    Some(p.accent),
                    p,
                    dark,
                );
            }
            if submit_path {
                self.open(
                    ctx,
                    helpers::expand(&PathBuf::from(self.existing_root.trim())),
                );
                self.open_path = false;
            } else {
                let scrim_dismiss = scrim_resp.clicked()
                    && win_rect.is_none_or(|rect| {
                        ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                            .is_none_or(|pos| !rect.contains(pos))
                    });
                if !popup_open_before
                    && !egui::Popup::is_any_open(ctx)
                    && ctx.memory(|m| m.top_modal_layer().is_none())
                    && (scrim_dismiss
                        || ctx.input_mut(|i| {
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                        }))
                {
                    open = false;
                }
                self.open_path &= open;
            }
        }
        if toggle_theme_bar {
            self.library_dark = !self.library_dark;
            save_theme_preference(self.library_dark);
            theme::apply(ctx, self.library_dark, ctx.zoom_factor());
            ctx.request_repaint();
        }
    }

    fn welcome(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let scanning_index = self.library_read.is_some() && self.saved.is_empty();

        // Serene centered loading / empty states (zero boxed tutorial cards, zero duplicate CTAs)
        if self.saved.is_empty() {
            let mut start_create = false;
            let mut pick_folder = false;
            let mut open_restore = false;
            let top_pad = ((ui.available_height() - 280.0_f32) * 0.28_f32).clamp(24.0_f32, 96.0_f32);
            ui.add_space(top_pad);
            ui.vertical_centered(|ui| {
                paint_empty_astrolabe_emblem(ui, p, dark);
                ui.add_space(16.0_f32);
                if scanning_index {
                    ui.label(
                        design::semibold("Reading your studios…", theme::DISPLAY_TEXT)
                            .color(p.text),
                    );
                    ui.add_space(8.0_f32);
                    ui.horizontal(|ui| {
                        let row_w = 290.0_f32.min(ui.available_width());
                        let pad = ((ui.available_width() - row_w) * 0.5_f32).max(0.0_f32);
                        ui.add_space(pad);
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.label(
                            RichText::new("Scanning local studio folders on this computer.")
                                .size(theme::BODY_TEXT)
                                .color(p.muted),
                        );
                    });
                } else {
                    ui.label(
                        design::semibold("Assemble your first studio", theme::DISPLAY_TEXT)
                            .color(p.text),
                    );
                    ui.add_space(6.0_f32);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width().min(480.0_f32), 0.0_f32),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Seed a continuing ensemble of AI personas, connect a model, and inspect deliveries locally.",
                                    )
                                    .size(theme::BODY_TEXT)
                                    .color(p.muted),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.add_space(18.0_f32);
                    ui.scope(|ui| {
                        ui.spacing_mut().button_padding = egui::vec2(14.0_f32, 6.0_f32);
                        if ui
                            .add_enabled_ui(!self.busy, |ui| {
                                theme::primary_btn(ui, "+ New workspace")
                            })
                            .inner
                            .clicked()
                        {
                            start_create = true;
                        }
                    });
                    ui.add_space(10.0_f32);
                    ui.scope(|ui| {
                        let v = &mut ui.visuals_mut().widgets;
                        v.inactive.weak_bg_fill = Color32::TRANSPARENT;
                        v.inactive.bg_fill = Color32::TRANSPARENT;
                        v.inactive.bg_stroke = Stroke::NONE;
                        v.hovered.weak_bg_fill = p.hover;
                        v.hovered.bg_fill = p.hover;
                        v.hovered.bg_stroke = Stroke::new(1.0_f32, p.hairline);
                        ui.add_enabled_ui(!self.busy, |ui| {
                            ui.menu_button(
                                RichText::new("Open folder or restore archive…")
                                    .size(12.5_f32)
                                    .color(p.muted),
                                |ui| {
                                    ui.set_min_width(180.0_f32);
                                    if ui
                                        .button("Open folder…")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        pick_folder = true;
                                        ui.close();
                                    }
                                    if ui
                                        .button("Open by path…")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.open_path = true;
                                        self.open_path_focus = true;
                                        self.show_global_tracker = false;
                                        self.restore_desk = None;
                                        ui.close();
                                    }
                                    if ui
                                        .button("Restore archive…")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        open_restore = true;
                                        ui.close();
                                    }
                                },
                            )
                            .response
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        });
                    });
                }
            });
            if start_create {
                self.begin_new_workspace(ctx);
            } else if pick_folder {
                self.choose_workspace(ctx);
            } else if open_restore {
                self.error = None;
                self.show_global_tracker = false;
                self.open_path = false;
                self.restore_desk = Some(restore::Form::default());
            }
            return;
        }

        let totals = self.library_totals;
        let total_studios = totals.total_studios;
        let total_personas = totals.total_personas;
        let total_works = totals.total_works;
        let total_deliveries = totals.total_deliveries;
        let needs_you_count = totals.needs_you_count;

        let spotlight_idx = self
            .library_hovered_studio
            .filter(|&i| i < self.saved.len())
            .unwrap_or(0);
        let wide_hero = ui.available_width() >= 760.0_f32;
        let ledger_fg = p.text.lerp_to_gamma(p.muted, 0.34_f32);
        let mut open_hero: Option<PathBuf> = None;
        let mut hover_latest = false;
        let busy = self.busy;

        // Framed Hero Atelier Plate with data-proportional top spectrum bar, Continue Latest pill,
        // and Live Interactive Studio Spotlight optical plinth.
        let hero_resp = {
            let spotlight = &self.saved[spotlight_idx];
            let latest = &self.saved[0];
            let latest_recency = format_relative_recency(latest.last_activity.or(latest.opened));
            let latest_hue = latest
                .people
                .first()
                .map(|person| neural::persona_color(&person.id))
                .unwrap_or(p.accent);
            let latest_title = latest.display_title.as_str();
            let latest_path = &latest.path;

            let hero_fill = if dark {
                p.panel.lerp_to_gamma(Color32::from_rgb(34, 30, 27), 0.42_f32)
            } else {
                p.panel
            };
            egui::Frame::new()
                .fill(hero_fill)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(11)
                .inner_margin(egui::Margin::symmetric(20, 14))
                .shadow(p.shadow())
                .show(ui, |ui| {
                    let avail_w = ui.available_width();
                    ui.set_min_width(avail_w);
                    let mut draw_folio_copy = |ui: &mut Ui, open_hero: &mut Option<PathBuf>| {
                        ui.label(design::caption(
                            if p.dark {
                                "Nocturnal Atelier · Studio Folio"
                            } else {
                                "Sunlit Atelier · Studio Folio"
                            },
                            p.ink_on(p.amber, hero_fill),
                        ));
                        ui.add_space(2.0_f32);
                        ui.label(
                            design::semibold("Your studios", theme::DISPLAY_TEXT).color(p.text),
                        );
                        ui.add_space(3.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Pick up a saved studio, inspect deliveries, or launch a new workspace.",
                                )
                                .size(theme::BODY_TEXT)
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                        ui.add_space(7.0_f32);
                        let items: [(String, Color32); 4] = [
                            (
                                format!(
                                    "{total_studios} {}",
                                    if total_studios == 1 {
                                        "STUDIO"
                                    } else {
                                        "STUDIOS"
                                    }
                                ),
                                p.ink_on(p.accent, hero_fill),
                            ),
                            (
                                format!(
                                    "{total_personas} {}",
                                    if total_personas == 1 {
                                        "PERSONA"
                                    } else {
                                        "PERSONAS"
                                    }
                                ),
                                p.ink_on(p.teal, hero_fill),
                            ),
                            (
                                format!(
                                    "{total_works} {}",
                                    if total_works == 1 { "WORK" } else { "WORKS" }
                                ),
                                p.ink_on(p.blue, hero_fill),
                            ),
                            (
                                format!(
                                    "{total_deliveries} {}",
                                    if total_deliveries == 1 {
                                        "DELIVERY"
                                    } else {
                                        "DELIVERIES"
                                    }
                                ),
                                p.ink_on(p.green, hero_fill),
                            ),
                        ];
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                            for (idx, (item, dot_col)) in items.iter().enumerate() {
                                paint_inline_micro_dot(
                                    ui,
                                    *dot_col,
                                    if idx == 0 { 2.6_f32 } else { 2.1_f32 },
                                );
                                ui.label(
                                    RichText::new(item.as_str())
                                        .monospace()
                                        .size(11.0_f32)
                                        .extra_letter_spacing(0.75_f32)
                                        .color(ledger_fg),
                                );
                            }
                        });
                        ui.add_space(9.0_f32);
                        ui.add_enabled_ui(!busy, |ui| {
                            let chip_fill = p.wash(latest_hue);
                            let chip_ink = p.ink_on(latest_hue, chip_fill);
                            let chip_muted = p.ink_on(p.muted, chip_fill);
                            let chip_title_col = p.ink_on(p.text, chip_fill);
                            let chip_border = p.border_for(latest_hue);
                            let max_w = ui.available_width().max(120.0_f32);
                            let prefix_g = egui::WidgetText::from(
                                design::mono_bold("CONTINUE LATEST", 10.5_f32)
                                    .extra_letter_spacing(0.45_f32)
                                    .color(chip_ink),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Body,
                            );
                            let sep_g = egui::WidgetText::from(
                                RichText::new("·").size(11.5_f32).color(chip_muted),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Body,
                            );
                            let meta_text = format!("· {latest_recency}  ↗");
                            let meta_g = egui::WidgetText::from(
                                RichText::new(&meta_text).size(11.5_f32),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Body,
                            );
                            // Exact horizontal padding: left 10 + three 6px gaps + right 10 = 38px.
                            let fixed_chrome_w =
                                prefix_g.size().x + sep_g.size().x + meta_g.size().x + 38.0_f32;
                            let title_max = (max_w - fixed_chrome_w).max(24.0_f32);
                            let title_g = fit_inline_slug_galley(
                                ui,
                                latest_title,
                                title_max,
                                12.5_f32,
                                chip_title_col,
                            );
                            let chip_w = (fixed_chrome_w + title_g.size().x).min(max_w);
                            let chip_h = 26.0_f32;
                            let (crect, cresp) = ui
                                .allocate_exact_size(egui::vec2(chip_w, chip_h), Sense::click());
                            let hovered = cresp.hovered() || cresp.has_focus();
                            if cresp.hovered() {
                                hover_latest = true;
                            }
                            let bg = if hovered {
                                chip_fill.lerp_to_gamma(p.hover, 0.35_f32)
                            } else {
                                chip_fill
                            };
                            let hover_ink = p.ink_on(latest_hue, bg);
                            ui.painter().rect(
                                crect,
                                7.0_f32,
                                bg,
                                Stroke::new(
                                    if hovered { 1.2_f32 } else { 0.9_f32 },
                                    if hovered { hover_ink } else { chip_border },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            let chip_clip = ui.painter().with_clip_rect(
                                ui.painter()
                                    .clip_rect()
                                    .intersect(crect.shrink2(egui::vec2(2.0_f32, 0.0_f32))),
                            );
                            let mut cx = crect.left() + 10.0_f32;
                            let cy = crect.center().y;
                            let pw = prefix_g.size().x;
                            let ph = prefix_g.size().y;
                            chip_clip.galley(
                                Pos2::new(cx, cy - ph * 0.5_f32),
                                prefix_g,
                                chip_ink,
                            );
                            cx += pw + 6.0_f32;
                            let sw = sep_g.size().x;
                            let sh = sep_g.size().y;
                            chip_clip.galley(
                                Pos2::new(cx, cy - sh * 0.5_f32),
                                sep_g,
                                chip_muted,
                            );
                            cx += sw + 6.0_f32;
                            let tw = title_g.size().x;
                            let th = title_g.size().y;
                            chip_clip.galley(
                                Pos2::new(cx, cy - th * 0.5_f32),
                                title_g,
                                chip_title_col,
                            );
                            cx += tw + 6.0_f32;
                            let mh = meta_g.size().y;
                            chip_clip.galley(
                                Pos2::new(cx, cy - mh * 0.5_f32),
                                meta_g,
                                if hovered { hover_ink } else { chip_muted },
                            );
                            cresp.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    format!("Continue latest studio {latest_title}"),
                                )
                            });
                            if cresp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("Resume {latest_title}"))
                                .clicked()
                            {
                                *open_hero = Some(latest_path.clone());
                            }
                        });
                    };

                    if wide_hero {
                        let gap = 18.0_f32;
                        let max_art_w = (avail_w * 0.42_f32).floor().min(480.0_f32);
                        let art_w = max_art_w
                            .min((avail_w - 280.0_f32 - gap).max(200.0_f32))
                            .max(200.0_f32.min(max_art_w));
                        let left_w = (avail_w - art_w - gap).max(240.0_f32);
                        let art_h = 148.0_f32;
                        let prev_sp = ui.spacing().item_spacing.x;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.x = prev_sp;
                                ui.set_width(left_w);
                                draw_folio_copy(ui, &mut open_hero);
                            });
                            ui.add_space(gap);
                            if paint_studio_spotlight(
                                ui,
                                egui::vec2(art_w, art_h),
                                spotlight,
                                spotlight_idx,
                                busy,
                                p,
                                dark,
                            ) {
                                open_hero = Some(spotlight.path.clone());
                            }
                        });
                    } else {
                        draw_folio_copy(ui, &mut open_hero);
                        ui.add_space(10.0_f32);
                        if paint_studio_spotlight(
                            ui,
                            egui::vec2(avail_w.max(120.0_f32), 116.0_f32),
                            spotlight,
                            spotlight_idx,
                            busy,
                            p,
                            dark,
                        ) {
                            open_hero = Some(spotlight.path.clone());
                        }
                    }
                })
                .response
        };

        if hover_latest {
            self.library_hovered_studio = Some(0);
        }

        // Equal-width peer spectrum bar in stable alphabetical roster order.
        let hr = hero_resp.rect;
        if hr.width() > 36.0_f32 {
            let spotlight = &self.saved[spotlight_idx];
            let hero_segments: Vec<(Color32, u64)> = spotlight
                .people
                .iter()
                .take(5)
                .map(|person| (neural::persona_color(&person.id), person.accepted_turns))
                .collect();
            let hero_fallback = hero_segments
                .first()
                .map(|&(c, _)| c)
                .unwrap_or(p.accent);
            let spec_rect = Rect::from_min_max(
                Pos2::new(hr.left() + 11.0_f32, hr.top() + 1.0_f32),
                Pos2::new(hr.right() - 11.0_f32, hr.top() + 3.5_f32),
            );
            paint_spectrum_bar(
                ui.painter(),
                spec_rect,
                &hero_segments,
                hero_fallback,
                p,
                dark,
                false,
            );
            ui.painter().line_segment(
                [
                    Pos2::new(hr.left() + 11.0_f32, hr.top() + 4.0_f32),
                    Pos2::new(hr.right() - 11.0_f32, hr.top() + 4.0_f32),
                ],
                Stroke::new(1.0_f32, p.specular),
            );
        }

        ui.add_space(12.0_f32);

        let library_keys_allowed = !self.open_path
            && !self.show_global_tracker
            && self.restore_desk.is_none()
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none());
        if library_keys_allowed
            && !ctx.wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Slash))
        {
            self.library_search_focus = true;
        }

        self.refresh_library_filter_cache();
        let has_active_filter = !self.library_filter.trim().is_empty() || self.library_needs_you;
        let count_detail = if !has_active_filter {
            format!(
                "{} {}",
                self.saved.len(),
                if self.saved.len() == 1 {
                    "studio"
                } else {
                    "studios"
                }
            )
        } else {
            format!(
                "{} of {} studios",
                self.library_filter_cache.indices.len(),
                self.saved.len()
            )
        };

        let mut filter_changed = false;
        let search_focus_req = std::mem::take(&mut self.library_search_focus);
        let show_needs_you_chip = |ui: &mut Ui, active: &mut bool| -> bool {
            let label = format!("Needs you ({needs_you_count})");
            let emphasized = *active || needs_you_count > 0;
            let fill = if *active {
                p.wash(p.amber)
            } else if needs_you_count > 0 {
                p.panel
                    .lerp_to_gamma(p.amber, if dark { 0.10_f32 } else { 0.06_f32 })
            } else {
                p.field
            };
            let ink = if emphasized {
                p.ink_on(p.amber, fill)
            } else {
                p.muted
            };
            let stroke = if *active {
                Stroke::new(1.1_f32, p.ink_on(p.amber, fill))
            } else if needs_you_count > 0 {
                Stroke::new(0.9_f32, p.border_for(p.amber))
            } else {
                Stroke::new(1.0_f32, ui.visuals().widgets.inactive.bg_stroke.color)
            };
            let text = if emphasized {
                design::semibold(&label, 12.0_f32).color(ink)
            } else {
                RichText::new(&label).size(12.0_f32).color(ink)
            };
            let resp = ui
                .add(
                    egui::Button::new(text)
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(7)
                        .min_size(egui::vec2(0.0_f32, 28.0_f32))
                        .wrap_mode(egui::TextWrapMode::Extend),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(
                    "Filter to studios with open human requests awaiting your reply",
                );
            if resp.clicked() {
                *active = !*active;
                true
            } else {
                false
            }
        };
        let show_sort_control = |ui: &mut Ui, sort: &mut LibrarySort, salt: &str| -> bool {
            let mut changed = false;
            egui::ComboBox::from_id_salt(salt)
                .selected_text(
                    RichText::new(format!("Sort: {}", sort.label()))
                        .size(12.0_f32)
                        .color(p.text),
                )
                .width(136.0_f32)
                .show_ui(ui, |ui| {
                    for choice in [
                        LibrarySort::Recent,
                        LibrarySort::NeedsYou,
                        LibrarySort::Deliveries,
                        LibrarySort::Alpha,
                    ] {
                        if ui
                            .selectable_value(
                                sort,
                                choice,
                                RichText::new(choice.label()).size(12.0_f32),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    }
                });
            changed
        };
        let show_search = |ui: &mut Ui, library_filter: &mut String, desired_w: f32| -> bool {
            let edit_id = ui.id().with(("studio-search-field", "library-search"));
            if search_focus_req {
                ui.memory_mut(|m| m.request_focus(edit_id));
            }
            let focused = ui.memory(|m| m.has_focus(edit_id));
            let has_text = !library_filter.is_empty();
            let mut changed = false;
            let stroke = if focused {
                Stroke::new(1.2_f32, p.accent)
            } else {
                Stroke::new(1.0_f32, ui.visuals().widgets.inactive.bg_stroke.color)
            };
            let height = 28.0_f32;
            let (box_rect, _) = ui.allocate_exact_size(
                egui::vec2(desired_w.max(120.0_f32), height),
                Sense::hover(),
            );
            ui.painter().rect(
                box_rect,
                6,
                p.field,
                stroke,
                egui::StrokeKind::Inside,
            );
            let inner_rect = box_rect.shrink2(egui::vec2(8.0_f32, 0.0_f32));
            let mut inner = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(inner_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            inner.spacing_mut().item_spacing.x = 6.0_f32;
            let (icon_rect, icon_resp) = inner.allocate_exact_size(
                egui::vec2(13.0_f32, 13.0_f32),
                Sense::click(),
            );
            if icon_resp
                .on_hover_cursor(egui::CursorIcon::Text)
                .clicked()
            {
                inner.memory_mut(|m| m.request_focus(edit_id));
            }
            theme::paint_icon(
                inner.painter(),
                icon_rect,
                theme::Icon::Search,
                if focused { p.accent } else { p.muted },
            );
            let clear_reserve = if has_text { 24.0_f32 } else { 0.0_f32 };
            let edit_w = (inner.available_width() - clear_reserve).max(40.0_f32);
            let resp = inner.add(
                egui::TextEdit::singleline(library_filter)
                    .id(edit_id)
                    .frame(false)
                    .margin(egui::Margin::ZERO)
                    .font(FontId::proportional(theme::BODY_TEXT))
                    .vertical_align(egui::Align::Center)
                    .min_size(egui::vec2(edit_w, height - 2.0_f32))
                    .desired_width(edit_w)
                    .hint_text("Find studio or persona… (/)"),
            );
            if resp.changed() {
                changed = true;
            }
            if has_text {
                let (clear_rect, clear_resp) = inner.allocate_exact_size(
                    egui::vec2(18.0_f32, 18.0_f32),
                    Sense::click(),
                );
                let clear_resp = clear_resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Clear search");
                if clear_resp.hovered() || clear_resp.has_focus() {
                    inner.painter().rect_filled(clear_rect, 4.0_f32, p.hover);
                }
                theme::paint_icon(
                    inner.painter(),
                    clear_rect.shrink(4.0_f32),
                    theme::Icon::Close,
                    if clear_resp.hovered() { p.text } else { p.muted },
                );
                if clear_resp.clicked() {
                    library_filter.clear();
                    changed = true;
                    inner.memory_mut(|m| m.request_focus(edit_id));
                }
            }
            changed
        };

        // Clean single-row triage + sort + search bar using Sides::shrink_left so controls never clip.
        if ui.available_width() >= 680.0_f32 {
            let search_w = if ui.available_width() >= 860.0_f32 {
                248.0_f32
            } else {
                200.0_f32
            };
            let (left_changed, right_changed) = egui::Sides::new()
                .shrink_left()
                .height(28.0_f32)
                .spacing(8.0_f32)
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        let changed = show_needs_you_chip(ui, &mut self.library_needs_you);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&count_detail)
                                    .size(12.0_f32)
                                    .color(p.muted),
                            )
                            .truncate(),
                        );
                        changed
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        let sort_changed =
                            show_sort_control(ui, &mut self.library_sort, "library-sort-wide");
                        let search_changed = show_search(ui, &mut self.library_filter, search_w);
                        sort_changed || search_changed
                    },
                );
            if left_changed || right_changed {
                filter_changed = true;
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 6.0_f32);
                if show_needs_you_chip(ui, &mut self.library_needs_you) {
                    filter_changed = true;
                }
                if show_sort_control(ui, &mut self.library_sort, "library-sort-compact") {
                    filter_changed = true;
                }
                ui.label(
                    RichText::new(&count_detail)
                        .size(12.0_f32)
                        .color(p.muted),
                );
            });
            ui.add_space(6.0_f32);
            let compact_w = ui.available_width();
            if show_search(ui, &mut self.library_filter, compact_w) {
                filter_changed = true;
            }
        }

        if filter_changed {
            self.refresh_library_filter_cache();
            self.library_cursor = (!self.library_filter.trim().is_empty()
                && !self.library_filter_cache.indices.is_empty())
            .then_some(0);
        }

        let mut selected: Option<PathBuf> = open_hero;
        let mut clone_from: Option<PathBuf> = None;
        let mut cursor_moved_by_key = false;

        let match_len = self.library_filter_cache.indices.len();
        if match_len == 0 {
            self.library_cursor = None;
        } else {
            if let Some(cur) = self.library_cursor {
                if cur >= match_len {
                    self.library_cursor = Some(match_len - 1);
                }
            }
            if library_keys_allowed {
                let down =
                    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
                let up =
                    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
                if down {
                    self.library_cursor = Some(match self.library_cursor {
                        None => 0,
                        Some(idx) => (idx + 1).min(match_len - 1),
                    });
                    cursor_moved_by_key = true;
                } else if up {
                    self.library_cursor = Some(match self.library_cursor {
                        None => match_len - 1,
                        Some(idx) => idx.saturating_sub(1),
                    });
                    cursor_moved_by_key = true;
                }
                if cursor_moved_by_key {
                    if let Some(cur) = self.library_cursor {
                        if let Some(&saved_idx) = self.library_filter_cache.indices.get(cur) {
                            self.library_hovered_studio = Some(saved_idx);
                        }
                    }
                }
                if !self.busy
                    && selected.is_none()
                    && (self.library_cursor.is_some() || ctx.wants_keyboard_input())
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                {
                    let pick = self.library_cursor.unwrap_or(0).min(match_len - 1);
                    let saved_idx = self.library_filter_cache.indices[pick];
                    selected = Some(self.saved[saved_idx].path.clone());
                }
            }
        }

        ui.add_space(10.0_f32);
        let mut clear_filter = false;
        let mut hovered_card: Option<usize> = None;
        if match_len == 0 {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No matching studios",
                "Try another folder name, persona name, brief keyword, or reset filters.",
                |ui| {
                    if ui
                        .button("Clear filter")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        clear_filter = true;
                    }
                },
            );
        } else {
            const TILE_H: f32 = 186.0_f32;
            const ROW_GAP: f32 = 10.0_f32;
            let row_stride = TILE_H + ROW_GAP;
            let columns = if ui.available_width() >= 980.0_f32 && match_len != 4 {
                3
            } else if ui.available_width() >= 600.0_f32 {
                2
            } else {
                1
            };
            let total_rows = match_len.div_ceil(columns);
            let gap = ui.spacing().item_spacing.x;
            let grid_origin = ui.cursor().min;
            let avail_w = ui.available_width();
            if cursor_moved_by_key {
                if let Some(cur) = self.library_cursor {
                    let row = cur / columns;
                    let target_rect = Rect::from_min_size(
                        Pos2::new(grid_origin.x, grid_origin.y + row as f32 * row_stride),
                        egui::vec2(avail_w, TILE_H),
                    );
                    ui.scroll_to_rect(target_rect, None);
                }
            }
            let clip = ui.clip_rect();
            let overscan = 1usize;
            let rel_top = (clip.top() - grid_origin.y).max(0.0_f32);
            let rel_bottom = (clip.bottom() - grid_origin.y).max(0.0_f32);
            let first_row = ((rel_top / row_stride).floor() as usize)
                .saturating_sub(overscan)
                .min(total_rows);
            let last_row =
                (((rel_bottom / row_stride).ceil() as usize) + overscan).min(total_rows);

            let match_indices = &self.library_filter_cache.indices;
            let saved = &self.saved;
            let cursor = self.library_cursor;
            let is_busy = self.busy;

            // Clip-rect virtualized grid: offscreen rows allocate ZERO `ui.columns` and ZERO widgets.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                if first_row >= last_row {
                    let total_h =
                        total_rows as f32 * TILE_H + total_rows.saturating_sub(1) as f32 * ROW_GAP;
                    ui.allocate_space(egui::vec2(0.0_f32, total_h));
                } else {
                    if first_row > 0 {
                        ui.allocate_space(egui::vec2(0.0_f32, first_row as f32 * row_stride));
                    }
                    for row_idx in first_row..last_row {
                        let start = row_idx * columns;
                        let end = (start + columns).min(match_indices.len());
                        let group = &match_indices[start..end];
                        ui.push_id(row_idx, |ui| {
                            ui.spacing_mut().item_spacing.x = 12.0_f32;
                            ui.columns(columns, |cells| {
                                for (col_idx, (cell, &saved_idx)) in
                                    cells.iter_mut().zip(group).enumerate()
                                {
                                    let match_pos = start + col_idx;
                                    let is_cursor = cursor == Some(match_pos);
                                    let entry = &saved[saved_idx];
                                    cell.spacing_mut().item_spacing.x = gap;
                                    cell.add_enabled_ui(!is_busy, |ui| {
                                        let action = workspace_tile(
                                            ui,
                                            entry,
                                            saved_idx,
                                            TILE_H,
                                            is_cursor,
                                        );
                                        if action.hovered {
                                            hovered_card = Some(saved_idx);
                                        }
                                        if action.open {
                                            selected = Some(entry.path.clone());
                                        } else if action.clone_ensemble {
                                            clone_from = Some(entry.path.clone());
                                        }
                                    });
                                }
                            });
                        });
                        if row_idx + 1 < total_rows {
                            ui.allocate_space(egui::vec2(0.0_f32, ROW_GAP));
                        }
                    }
                    let remaining_rows = total_rows.saturating_sub(last_row);
                    if remaining_rows > 0 {
                        let trailing_h = remaining_rows as f32 * TILE_H
                            + remaining_rows.saturating_sub(1) as f32 * ROW_GAP;
                        ui.allocate_space(egui::vec2(0.0_f32, trailing_h));
                    }
                }
            });
        }

        if let Some(idx) = hovered_card {
            self.library_hovered_studio = Some(idx);
        }
        if clear_filter {
            self.library_filter.clear();
            self.library_needs_you = false;
        }
        ui.add_space(10.0_f32);
        if let Some(root) = clone_from {
            self.clone_ensemble(ctx, root);
        } else if let Some(root) = selected {
            self.open(ctx, root);
        }
    }

    fn refresh_library_filter_cache(&mut self) {
        let cache = &mut self.library_filter_cache;
        let dirty = cache.generation != self.library_gen
            || cache.needs_you != self.library_needs_you
            || cache.sort != Some(self.library_sort)
            || cache.filter != self.library_filter;
        if !dirty {
            return;
        }
        cache.filter.clear();
        cache.filter.push_str(&self.library_filter);
        cache.needs_you = self.library_needs_you;
        cache.sort = Some(self.library_sort);
        cache.generation = self.library_gen;

        let query = self.library_filter.trim().to_lowercase();
        cache.indices.clear();
        for (idx, entry) in self.saved.iter().enumerate() {
            if self.library_needs_you && entry.open_human_requests == 0 {
                continue;
            }
            if !query.is_empty() && !entry.search_haystack.contains(&query) {
                continue;
            }
            cache.indices.push(idx);
        }

        let saved = &self.saved;
        match self.library_sort {
            LibrarySort::Recent => {}
            LibrarySort::NeedsYou => {
                cache.indices.sort_by(|&a, &b| {
                    let ea = &saved[a];
                    let eb = &saved[b];
                    (eb.open_human_requests > 0)
                        .cmp(&(ea.open_human_requests > 0))
                        .then_with(|| eb.open_human_requests.cmp(&ea.open_human_requests))
                        .then_with(|| {
                            (eb.canceled_controls + eb.paused_controls)
                                .cmp(&(ea.canceled_controls + ea.paused_controls))
                        })
                        .then_with(|| eb.canceled_controls.cmp(&ea.canceled_controls))
                        .then_with(|| a.cmp(&b))
                });
            }
            LibrarySort::Deliveries => {
                cache.indices.sort_by(|&a, &b| {
                    let ea = &saved[a];
                    let eb = &saved[b];
                    eb.deliveries
                        .cmp(&ea.deliveries)
                        .then_with(|| eb.open_works.cmp(&ea.open_works))
                        .then_with(|| a.cmp(&b))
                });
            }
            LibrarySort::Alpha => {
                cache.indices.sort_by(|&a, &b| {
                    cmp_ignore_ascii_case(&saved[a].display_title, &saved[b].display_title)
                        .then_with(|| a.cmp(&b))
                });
            }
        }
    }

    fn choose_workspace(&mut self, ctx: &egui::Context) {
        if self.file_picker.is_none() {
            self.file_picker = Some((
                PathFieldTarget::OpenWorkspace,
                spawn_file_picker(ctx, "Open a workspace".to_owned(), true),
            ));
        }
    }

    pub(super) fn restore(&mut self, ctx: &egui::Context, archive: PathBuf, root: PathBuf, working_directory: Option<PathBuf>) {
        if archive.as_os_str().is_empty() {
            self.error = Some("Choose a workspace archive file to restore.".into());
            return;
        }
        if root.as_os_str().is_empty() {
            self.error = Some("Enter a workspace state folder path.".into());
            return;
        }
        if root.is_file() {
            self.error = Some("Workspace state path is an existing file. Choose an empty folder.".into());
            return;
        }
        if let Some(wd) = &working_directory {
            if wd.as_os_str().is_empty() {
                self.error = Some("Enter a working folder path or leave it blank.".into());
                return;
            }
            if wd.is_file() {
                self.error = Some("Working folder path is an existing file. Choose a folder.".into());
                return;
            }
            let norm_root = normalize_path_for_compare(&root);
            let norm_wd = normalize_path_for_compare(wd);
            if norm_root == norm_wd {
                self.error = Some(
                    "Workspace state folder and working folder must be different folders.".into(),
                );
                return;
            }
            if norm_root.starts_with(&norm_wd) || norm_wd.starts_with(&norm_root) {
                self.error = Some(
                    "Workspace state folder and working folder cannot be nested inside each other."
                        .into(),
                );
                return;
            }
        }
        let op_id = self.begin_op(false);
        self.error = None;
        let operator = self.operator.clone();
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Workspace restore");
        std::thread::spawn(move || {
            let result = (|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?
                    .block_on(cli::execute(
                        &root,
                        &operator,
                        cli::Command::Restore {
                            archive,
                            sha256: None,
                            working_directory,
                        },
                    ))
                    .map_err(|e| e.to_string())?;
                ai_personas::platform::canonicalize(&root).map_err(|e| e.to_string())
            })();
            guard.finish(Update::Opened { op_id, result });
        });
    }
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn is_folder_slug(name: &str) -> bool {
    !name.contains(' ') && (name.contains('-') || name.contains('_') || name.len() >= 18)
}

/// Middle-elides a string to keep `total_kept` characters (`head + "…" + tail`),
/// preserving ~35% on the tail (and snapping to a `-`/`_` boundary when nearby)
/// so duplicate-prefix folder slugs like `build-and-verify-…-pyt-2` stay distinct.
fn middle_elide_chars(chars: &[char], total_kept: usize) -> String {
    let n = chars.len();
    if total_kept >= n {
        return chars.iter().collect();
    }
    let tail_target = ((total_kept * 35) / 100)
        .clamp(5, 11)
        .min(total_kept.saturating_sub(2));
    let mut tail_len = tail_target;
    let ideal_start = n - tail_len;
    // Snap tail start to a nearby `-` or `_` so suffixes like `-pyt-2` break cleanly.
    for delta in [0isize, 1, -1, 2, -2] {
        let cand = ideal_start as isize + delta;
        if cand >= 2 && (cand as usize) < n {
            let idx = cand as usize;
            let cand_tail = n - idx;
            if cand_tail >= 4
                && cand_tail <= total_kept.saturating_sub(2)
                && matches!(chars[idx], '-' | '_')
            {
                tail_len = cand_tail;
                break;
            }
        }
    }
    let head_len = total_kept.saturating_sub(tail_len).max(1);
    let mut out = String::with_capacity(total_kept + 4);
    for &c in &chars[..head_len] {
        out.push(c);
    }
    out.push('…');
    for &c in &chars[n - tail_len..] {
        out.push(c);
    }
    out
}

fn fit_slug_galley(
    ui: &Ui,
    name: &str,
    max_width: f32,
    build_rich: impl Fn(&str) -> RichText,
) -> std::sync::Arc<egui::Galley> {
    let cap_w = max_width.max(1.0_f32);
    let full = egui::WidgetText::from(build_rich(name)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    if full.size().x <= cap_w {
        return full;
    }
    if !is_folder_slug(name) {
        return egui::WidgetText::from(build_rich(name)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            cap_w,
            egui::TextStyle::Body,
        );
    }
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= 8 {
        return egui::WidgetText::from(build_rich(name)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            cap_w,
            egui::TextStyle::Body,
        );
    }
    let mut lo = 6usize;
    let mut hi = chars.len() - 1;
    let mut best: Option<std::sync::Arc<egui::Galley>> = None;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let cand = middle_elide_chars(&chars, mid);
        let g = egui::WidgetText::from(build_rich(&cand)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        );
        if g.size().x <= cap_w {
            best = Some(g);
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    best.unwrap_or_else(|| {
        let fallback = middle_elide_chars(&chars, 6);
        egui::WidgetText::from(build_rich(&fallback)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            cap_w,
            egui::TextStyle::Body,
        )
    })
}

fn fit_title_label(
    ui: &Ui,
    name: &str,
    max_width: f32,
    size: f32,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    fit_slug_galley(ui, name, max_width, |s| design::semibold(s, size).color(color))
}

fn fit_inline_slug_galley(
    ui: &Ui,
    name: &str,
    max_width: f32,
    size: f32,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    fit_slug_galley(ui, name, max_width, |s| design::semibold(s, size).color(color))
}

fn format_relative_recency(time: Option<std::time::SystemTime>) -> String {
    let Some(secs) = time.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()) else {
        return "Saved studio".to_owned();
    };
    if secs < 60 {
        "Just now".to_owned()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 172_800 {
        "Yesterday".to_owned()
    } else if secs < 86_400 * 30 {
        format!("{}d ago", secs / 86_400)
    } else if secs < 86_400 * 365 {
        format!("{}mo ago", (secs / (86_400 * 30)).max(1))
    } else {
        format!("{}y ago", (secs / (86_400 * 365)).max(1))
    }
}

fn abbreviate_home(path: &std::path::Path) -> String {
    if let Some(home) = ai_personas::platform::home_dir() {
        if let Ok(rel) = path.strip_prefix(&home) {
            return if rel.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                let sep = std::path::MAIN_SEPARATOR;
                format!("~{sep}{}", rel.display())
            };
        }
    }
    path.display().to_string()
}

fn abbreviated_parent(path: &std::path::Path) -> String {
    path.parent().map(abbreviate_home).unwrap_or_default()
}

fn fit_path_label(
    ui: &Ui,
    path: &str,
    max_width: f32,
    font_size: f32,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    let measure_truncated = |text: &str| {
        egui::WidgetText::from(RichText::new(text).monospace().size(font_size).color(color))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                max_width.max(1.0_f32),
                egui::TextStyle::Body,
            )
    };
    let full = egui::WidgetText::from(RichText::new(path).monospace().size(font_size).color(color))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        );
    if full.size().x <= max_width {
        return full;
    }
    let sep = if path.contains('\\') && !path.contains('/') {
        "\\"
    } else {
        "/"
    };
    let mut prefix = String::new();
    let mut normals: Vec<String> = Vec::new();
    for comp in std::path::Path::new(path).components() {
        match comp {
            std::path::Component::Prefix(p) => {
                prefix.push_str(&p.as_os_str().to_string_lossy());
            }
            std::path::Component::RootDir => {
                if !prefix.ends_with(sep) {
                    prefix.push_str(sep);
                }
            }
            std::path::Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if !s.is_empty() {
                    normals.push(s.into_owned());
                }
            }
            std::path::Component::ParentDir => normals.push("..".to_owned()),
            std::path::Component::CurDir => {}
        }
    }
    if normals.len() >= 3 {
        let head = if prefix.is_empty() {
            normals[0].clone()
        } else if prefix.ends_with(sep) {
            format!("{prefix}{}", normals[0])
        } else {
            format!("{prefix}{sep}{}", normals[0])
        };
        for tail_count in (1..normals.len().saturating_sub(1)).rev() {
            let tail = normals[normals.len() - tail_count..].join(sep);
            let candidate = format!("{head}{sep}…{sep}{tail}");
            let galley = egui::WidgetText::from(
                RichText::new(candidate.as_str())
                    .monospace()
                    .size(font_size)
                    .color(color),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            );
            if galley.size().x <= max_width {
                return galley;
            }
        }
        let tail_only = format!("…{sep}{}", normals[normals.len() - 1]);
        return measure_truncated(&tail_only);
    }
    measure_truncated(path)
}

fn paint_inline_micro_dot(ui: &mut Ui, color: Color32, radius: f32) {
    let row_h = ui.text_style_height(&egui::TextStyle::Small).max(14.0_f32);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2((radius * 2.0_f32 + 2.0_f32).max(6.0_f32), row_h),
        Sense::hover(),
    );
    ui.painter().circle_filled(rect.center(), radius, color);
}

/// Calm centered Optical Astrolabe emblem for the empty / scanning folio canvas.
fn paint_empty_astrolabe_emblem(ui: &mut Ui, p: theme::Palette, dark: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(78.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let c = rect.center();
    let r_outer = 34.0_f32;
    let r_mid = 23.0_f32;
    let r_inner = 13.0_f32;
    let ring_col = p
        .border
        .lerp_to_gamma(p.muted, if dark { 0.16_f32 } else { 0.28_f32 });

    painter.circle_filled(
        c,
        r_outer,
        p.accent.gamma_multiply(if dark { 0.055_f32 } else { 0.04_f32 }),
    );
    painter.circle_stroke(c, r_outer, Stroke::new(0.8_f32, ring_col.gamma_multiply(0.55_f32)));
    painter.circle_stroke(c, r_mid, Stroke::new(0.9_f32, ring_col.gamma_multiply(0.75_f32)));
    painter.circle_stroke(c, r_inner, Stroke::new(0.8_f32, p.hairline));

    // 12 delicate calibration ticks on mid ring
    let tick_col = p.muted.gamma_multiply(if dark { 0.45_f32 } else { 0.50_f32 });
    for k in 0..12 {
        let a = (k as f32) * std::f32::consts::TAU / 12.0_f32 - std::f32::consts::FRAC_PI_2;
        let len = if k % 3 == 0 { 4.5_f32 } else { 2.2_f32 };
        let q0 = c + egui::vec2(a.cos() * (r_mid - len), a.sin() * (r_mid - len));
        let q1 = c + egui::vec2(a.cos() * (r_mid + 1.0_f32), a.sin() * (r_mid + 1.0_f32));
        painter.line_segment([q0, q1], Stroke::new(0.8_f32, tick_col));
    }

    // Sweeping honey-amber orbital arc
    let arc_steps = 20usize;
    let mut arc_pts = Vec::with_capacity(arc_steps + 1);
    for i in 0..=arc_steps {
        let t = (i as f32) / (arc_steps as f32);
        let a = -2.15_f32 + t * 1.90_f32;
        arc_pts.push(c + egui::vec2(a.cos() * r_mid, a.sin() * r_mid));
    }
    painter.add(egui::Shape::line(
        arc_pts,
        Stroke::new(1.4_f32, p.ink(p.amber).gamma_multiply(0.82_f32)),
    ));

    // Centered warm compass-crystal star
    let star_r = 9.0_f32;
    let star_w = 2.8_f32;
    let star_col = p.ink(p.amber);
    let vert = vec![
        Pos2::new(c.x, c.y - star_r),
        Pos2::new(c.x + star_w, c.y),
        Pos2::new(c.x, c.y + star_r),
        Pos2::new(c.x - star_w, c.y),
    ];
    let horiz = vec![
        Pos2::new(c.x + star_r, c.y),
        Pos2::new(c.x, c.y + star_w),
        Pos2::new(c.x - star_r, c.y),
        Pos2::new(c.x, c.y - star_w),
    ];
    painter.add(egui::Shape::convex_polygon(vert, star_col, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(horiz, star_col, Stroke::NONE));
    painter.circle_filled(c, 1.8_f32, p.canvas);
}

fn paint_spectrum_bar(
    painter: &egui::Painter,
    rect: Rect,
    segments: &[(Color32, u64)],
    fallback: Color32,
    p: theme::Palette,
    dark: bool,
    active: bool,
) {
    if rect.width() <= 4.0_f32 || rect.height() <= 0.0_f32 {
        return;
    }
    let has_activity = segments.iter().any(|&(_, turns)| turns > 0);
    let shown_segs: Vec<Color32> = segments
        .iter()
        .take(5)
        .map(|&(hue, _)| hue)
        .collect();

    // For 0-turn studios, paint a single calm hairline instead of bright bands.
    if !has_activity || shown_segs.is_empty() {
        let calm_h = 1.5_f32.min(rect.height());
        let calm_rect = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.right(), rect.top() + calm_h),
        );
        let calm_col = if active {
            p.border.lerp_to_gamma(p.ink(fallback), 0.42_f32)
        } else if dark {
            p.hairline.lerp_to_gamma(p.border, 0.55_f32)
        } else {
            p.border.lerp_to_gamma(p.muted, 0.18_f32)
        };
        painter.rect_filled(calm_rect, 1.0_f32, calm_col);
        return;
    }

    let tone = |hue: Color32| {
        let ink = p.ink(hue);
        if active {
            ink
        } else if dark {
            hue.lerp_to_gamma(p.panel, 0.20_f32)
        } else {
            ink.lerp_to_gamma(hue, 0.35_f32)
        }
    };

    let count = shown_segs.len();
    if count == 1 {
        painter.rect_filled(
            rect,
            egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 2,
                se: 2,
            },
            tone(shown_segs[0]),
        );
        return;
    }

    // Equal-width bands for all shown studio peers in stable alphabetical roster order.
    let gap = if rect.width() > 90.0_f32 {
        2.0_f32
    } else {
        1.0_f32
    };
    let usable_w = (rect.width() - gap * (count - 1) as f32).max(1.0_f32);
    let seg_w = usable_w / count as f32;
    let mut cursor_x = rect.left();
    for (idx, &hue) in shown_segs.iter().enumerate() {
        let left = cursor_x;
        let right = if idx + 1 == count {
            rect.right()
        } else {
            (left + seg_w).min(rect.right())
        };
        if right > left {
            let seg_rect =
                Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom()));
            let corners = egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: if idx == 0 { 2 } else { 1 },
                se: if idx + 1 == count { 2 } else { 1 },
            };
            painter.rect_filled(seg_rect, corners, tone(hue));
        }
        cursor_x = right + gap;
    }
}

/// Live Interactive Studio Spotlight inside the framed Hero Optical Plinth.
/// Renders ONLY the spotlighted studio's real personas at uniform visual scale in stable
/// alphabetical roster order, real persona names + epoch (`E2` when > 1), subtle connecting arcs
/// ONLY when real inter-persona interaction edges exist, hoverable crystals, and click-to-open plinth.
fn paint_studio_spotlight(
    ui: &mut Ui,
    size: Vec2,
    studio: &SavedWorkspace,
    studio_idx: usize,
    busy: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (rect, plinth_resp) = ui.allocate_exact_size(
        size,
        if busy { Sense::hover() } else { Sense::click() },
    );
    if rect.width() < 40.0_f32 || rect.height() < 40.0_f32 || !ui.is_rect_visible(rect) {
        return false;
    }

    let shown = studio.people.len().min(5);
    let extra_people = studio.people.len().saturating_sub(shown);
    let total_turns: u64 = studio.people.iter().map(|person| person.accepted_turns).sum();

    // Compute clean orbital node positions & Portrait-tier crystal diameters (`>= 46px`).
    let top_bar_h = 24.0_f32;
    let label_band_h = 22.0_f32;
    let single_two_col = shown == 1 && rect.width() >= 270.0_f32;
    let extra_reserve = if extra_people > 0 { 38.0_f32 } else { 0.0_f32 };
    let usable_w = (rect.width() - 20.0_f32 - extra_reserve).max(40.0_f32);
    let slot_w = if shown > 0 {
        usable_w / shown as f32
    } else {
        usable_w
    };
    let body_h = (rect.height() - top_bar_h - if single_two_col { 8.0_f32 } else { label_band_h })
        .max(36.0_f32);
    let h_scale = (body_h / 86.0_f32).clamp(0.76_f32, 1.15_f32);
    let crystal_mid_y = rect.top() + top_bar_h + body_h * 0.50_f32;

    struct SpotlightNode<'a> {
        pos: Pos2,
        diameter: f32,
        slot_rect: Rect,
        person: &'a SavedPersona,
        color: Color32,
    }

    let mut nodes: Vec<SpotlightNode<'_>> = Vec::with_capacity(shown);
    if single_two_col {
        let person = &studio.people[0];
        let diameter = (body_h - 14.0_f32).clamp(62.0_f32, 74.0_f32);
        let cx = rect.left() + 18.0_f32 + diameter * 0.5_f32;
        let cy = crystal_mid_y;
        let slot_rect = Rect::from_min_max(
            Pos2::new(rect.left() + 6.0_f32, rect.top() + top_bar_h),
            Pos2::new(cx + diameter * 0.58_f32, rect.bottom() - 4.0_f32),
        );
        nodes.push(SpotlightNode {
            pos: Pos2::new(cx, cy),
            diameter,
            slot_rect,
            person,
            color: neural::persona_color(&person.id),
        });
    } else {
        for (i, person) in studio.people.iter().take(shown).enumerate() {
            let cx = rect.left() + 10.0_f32 + slot_w * (i as f32 + 0.5_f32);
            let lift = if shown >= 3 {
                let u = (i as f32 / (shown - 1) as f32) * 2.0_f32 - 1.0_f32;
                -3.5_f32 * (1.0_f32 - u * u)
            } else {
                0.0_f32
            };
            let cy = crystal_mid_y + lift;
            let raw_d = if shown == 1 {
                64.0_f32
            } else if shown <= 3 {
                50.0_f32
            } else {
                46.0_f32
            };
            let max_slot_d = (slot_w - 8.0_f32).min(body_h - 6.0_f32).clamp(24.0_f32, 68.0_f32);
            let diameter = (raw_d * h_scale.min(1.0_f32)).clamp(24.0_f32, max_slot_d);
            let slot_rect = Rect::from_min_max(
                Pos2::new(
                    (cx - slot_w * 0.48_f32).max(rect.left() + 4.0_f32),
                    rect.top() + top_bar_h,
                ),
                Pos2::new(
                    (cx + slot_w * 0.48_f32).min(rect.right() - 4.0_f32),
                    rect.bottom() - 4.0_f32,
                ),
            );
            nodes.push(SpotlightNode {
                pos: Pos2::new(cx, cy),
                diameter,
                slot_rect,
                person,
                color: neural::persona_color(&person.id),
            });
        }
    }

    // Register interactive crystal hit-targets so each crystal has its own tooltip & click opens the studio.
    let mut hovered_node: Option<usize> = None;
    let mut clicked_any = !busy && plinth_resp.clicked();
    let studio_title = studio.display_title.as_str();

    for (i, node) in nodes.iter().enumerate() {
        let cresp = ui.interact(
            node.slot_rect,
            ui.id().with(("spotlight-crystal", studio_idx, i)),
            if busy { Sense::hover() } else { Sense::click() },
        );
        if cresp.hovered() {
            hovered_node = Some(i);
        }
        if !busy && cresp.clicked() {
            clicked_any = true;
        }

        let p_name = node.person.label.clone();
        let p_turns = node.person.accepted_turns;
        let p_epoch = node.person.epoch;
        let p_col = node.color;
        let partner_summary: Vec<String> = studio
            .interaction_edges
            .iter()
            .filter_map(|&(a, b, count)| {
                let other = if a == i {
                    Some(b)
                } else if b == i {
                    Some(a)
                } else {
                    None
                }?;
                let other_name = studio.people.get(other).map(|o| o.label.as_str())?;
                Some(format!("{other_name} ({count})"))
            })
            .take(4)
            .collect();
        let open_hint = format!("Click to open {studio_title}");

        let cresp = if busy {
            cresp
        } else {
            cresp.on_hover_cursor(egui::CursorIcon::PointingHand)
        };
        cresp.on_hover_ui(move |ui| {
            let tp = theme::palette(ui);
            ui.set_max_width(290.0_f32);
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            ui.horizontal(|ui| {
                ui.label(design::semibold(&p_name, 13.0_f32).color(tp.ink(p_col)));
                if p_epoch > 1 {
                    ui.label(
                        design::mono_bold(format!("E{p_epoch}"), 11.0_f32).color(tp.muted),
                    );
                }
            });
            let turns_line = if p_turns > 0 {
                format!(
                    "{p_turns} accepted {}",
                    if p_turns == 1 { "turn" } else { "turns" }
                )
            } else {
                "0 accepted turns".to_owned()
            };
            ui.label(RichText::new(turns_line).size(12.0_f32).color(tp.text));
            let epoch_line = if p_epoch > 0 {
                format!("Epoch {p_epoch}")
            } else {
                "Epoch 0 · initial seed".to_owned()
            };
            ui.label(RichText::new(epoch_line).size(11.5_f32).color(tp.muted));
            if !partner_summary.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Messages: {}", partner_summary.join(" · ")))
                            .size(11.5_f32)
                            .color(tp.muted),
                    )
                    .wrap(),
                );
            }
            ui.label(RichText::new(&open_hint).size(11.0_f32).color(tp.muted));
        });
    }

    let plinth_hovered = !busy && (plinth_resp.hovered() || hovered_node.is_some());
    plinth_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            !busy,
            format!("Open spotlighted studio {studio_title}"),
        )
    });
    if !busy {
        let _ = plinth_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Click to open {studio_title}"));
    }

    let clip = ui.painter().clip_rect().intersect(rect);
    if clip.width() <= 0.0_f32 || clip.height() <= 0.0_f32 {
        return clicked_any;
    }
    let painter = ui.painter().with_clip_rect(clip);
    let corner = egui::CornerRadius::same(8);

    // 1. Warm espresso-obsidian optical plinth + soft concentric halos centered strictly on each crystal.
    let well_bg = if dark {
        p.plinth
            .lerp_to_gamma(Color32::from_rgb(20, 18, 16), 0.52_f32)
    } else {
        p.canvas
            .lerp_to_gamma(Color32::from_rgb(232, 226, 213), 0.72_f32)
    };
    painter.rect_filled(rect, corner, well_bg);

    let glow_tint = |hue: Color32| if dark { hue } else { p.ink(hue) };
    for node in &nodes {
        let tint = glow_tint(node.color);
        for (factor, alpha_dark, alpha_light) in [
            (1.38_f32, 0.016_f32, 0.012_f32),
            (1.12_f32, 0.024_f32, 0.018_f32),
            (0.90_f32, 0.036_f32, 0.026_f32),
            (0.72_f32, 0.048_f32, 0.034_f32),
        ] {
            let a = if dark { alpha_dark } else { alpha_light };
            painter.circle_filled(node.pos, node.diameter * factor, tint.gamma_multiply(a));
        }
    }

    // 2. Ultra-fine cached drafting micro-dot matrix (zero crosshairs, zero fake rings/arcs/brackets).
    design::paint_cached_dot_grid(&painter, rect, p, 20.0_f32, true);

    // 3. Crisp top spotlight caption showing which studio is live-spotlighted + hover `Open ↗`.
    let lead_col = nodes.first().map(|n| n.color).unwrap_or(p.accent);
    let well_text = p.ink_on(p.text, well_bg);
    let well_muted = p.ink_on(p.muted, well_bg);
    let right_caption_text = if plinth_hovered {
        "Open ↗".to_owned()
    } else if total_turns > 0 && !single_two_col {
        format!(
            "{total_turns} {}",
            if total_turns == 1 { "turn" } else { "turns" }
        )
    } else {
        format_relative_recency(studio.last_activity.or(studio.opened))
    };
    let right_caption_col = if plinth_hovered {
        p.ink_on(lead_col, well_bg)
    } else {
        well_muted
    };
    let right_g = egui::WidgetText::from(if plinth_hovered {
        design::semibold(right_caption_text.as_str(), 11.0_f32).color(right_caption_col)
    } else {
        RichText::new(right_caption_text.as_str())
            .monospace()
            .size(10.5_f32)
            .color(right_caption_col)
    })
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let right_w = right_g.size().x;
    let header_cy = rect.top() + 13.0_f32;
    painter.galley(
        Pos2::new(
            rect.right() - 10.0_f32 - right_w,
            header_cy - right_g.size().y * 0.5_f32,
        ),
        right_g,
        right_caption_col,
    );

    let title_right_limit = (rect.right() - 10.0_f32 - right_w - 8.0_f32).max(rect.left() + 14.0_f32);
    let title_max_w = (title_right_limit - (rect.left() + 10.0_f32)).max(24.0_f32);
    let title_g = fit_inline_slug_galley(ui, studio_title, title_max_w, 12.0_f32, well_text);
    let title_clip = painter.with_clip_rect(clip.intersect(Rect::from_min_max(
        Pos2::new(rect.left() + 10.0_f32, rect.top()),
        Pos2::new(title_right_limit, rect.top() + top_bar_h),
    )));
    title_clip.galley(
        Pos2::new(rect.left() + 10.0_f32, header_cy - title_g.size().y * 0.5_f32),
        title_g,
        well_text,
    );

    // 4. Real persona crystals + subtle connecting arcs ONLY for real inter-persona edges.
    if nodes.is_empty() {
        let empty_g = painter.layout_no_wrap(
            "No personas seeded yet".to_owned(),
            FontId::proportional(12.0_f32),
            well_muted,
        );
        let ts = empty_g.size();
        painter.galley(
            Pos2::new(rect.center().x - ts.x * 0.5_f32, crystal_mid_y - ts.y * 0.5_f32),
            empty_g,
            well_muted,
        );
    } else {
        // Draw subtle connecting arcs ONLY when real inter-persona interaction edges exist.
        let real_edges: Vec<(usize, usize, u64)> = studio
            .interaction_edges
            .iter()
            .copied()
            .filter(|&(ia, ib, count)| ia < shown && ib < shown && ia != ib && count > 0)
            .collect();
        if !real_edges.is_empty() {
            let max_edge = real_edges
                .iter()
                .map(|&(_, _, c)| c)
                .max()
                .unwrap_or(1) as f32;
            for (ia, ib, count) in real_edges {
                let a = &nodes[ia];
                let b = &nodes[ib];
                let span = ia.abs_diff(ib) as f32;
                let bend = -(8.0_f32 + (span - 1.0_f32) * 8.5_f32);
                let ctrl = Pos2::new(
                    (a.pos.x + b.pos.x) * 0.5_f32,
                    ((a.pos.y + b.pos.y) * 0.5_f32 + bend).max(rect.top() + top_bar_h + 2.0_f32),
                );
                let weight = (count as f32 / max_edge).clamp(0.0_f32, 1.0_f32);
                let edge_lit = hovered_node == Some(ia) || hovered_node == Some(ib);
                let base_alpha = if edge_lit {
                    if dark { 0.72_f32 } else { 0.84_f32 }
                } else if dark {
                    0.26_f32 + 0.24_f32 * weight
                } else {
                    0.34_f32 + 0.30_f32 * weight
                };
                let chord_col = p
                    .ink(a.color.lerp_to_gamma(b.color, 0.5_f32))
                    .gamma_multiply(base_alpha);
                let width = if edge_lit {
                    1.35_f32 + 0.75_f32 * weight.sqrt()
                } else {
                    0.85_f32 + 0.80_f32 * weight.sqrt()
                };
                let steps = 16usize;
                let mut pts = Vec::with_capacity(steps + 1);
                for s in 0..=steps {
                    let t = s as f32 / steps as f32;
                    let omt = 1.0_f32 - t;
                    let x = omt * omt * a.pos.x + 2.0_f32 * omt * t * ctrl.x + t * t * b.pos.x;
                    let y = omt * omt * a.pos.y + 2.0_f32 * omt * t * ctrl.y + t * t * b.pos.y;
                    pts.push(Pos2::new(x, y));
                }
                painter.add(egui::Shape::line(pts, Stroke::new(width, chord_col)));
            }
        }

        // Render each real persona crystal inside a crisp circular aperture housing.
        for (i, node) in nodes.iter().enumerate() {
            let is_hov = hovered_node == Some(i);
            let aperture_r = node.diameter * 0.56_f32;
            painter.circle_filled(
                node.pos,
                aperture_r,
                well_bg.lerp_to_gamma(p.panel, if dark { 0.30_f32 } else { 0.58_f32 }),
            );
            let ring_col = if dark {
                node.color
            } else {
                p.ink_on(node.color, well_bg)
            };
            painter.circle_stroke(
                node.pos,
                aperture_r,
                Stroke::new(
                    if is_hov { 1.15_f32 } else { 0.85_f32 },
                    ring_col.gamma_multiply(match (is_hov, dark) {
                        (true, true) => 0.62_f32,
                        (true, false) => 0.86_f32,
                        (false, true) => 0.24_f32,
                        (false, false) => 0.72_f32,
                    }),
                ),
            );
            let sigil_rect =
                Rect::from_center_size(node.pos, Vec2::splat(aperture_r * 1.92_f32));
            let mut spec = design::PersonaSigilSpec::seeded(&node.person.id).into_medallion();
            spec.epoch = node.person.epoch;
            spec.inclinations = node.person.inclinations;
            spec.vad = node.person.vad;
            spec.contextual = node.person.vad.is_some();
            design::persona_sigil(ui, sigil_rect, &node.person.label, node.color, &spec);

            if single_two_col {
                // Two-column Portrait Spotlight readout: persona name, epoch/turns, brief, and top compass axes.
                let info_x = node.pos.x + aperture_r + 16.0_f32;
                let info_w = (rect.right() - 12.0_f32 - info_x).max(60.0_f32);
                let mut cur_y = rect.top() + top_bar_h + 10.0_f32;

                let mut head_job = egui::text::LayoutJob {
                    wrap: egui::text::TextWrapping::truncate_at_width(info_w),
                    ..Default::default()
                };
                let name_col = if is_hov {
                    p.ink_on(node.color, well_bg)
                } else {
                    well_text
                };
                head_job.append(
                    node.person.label.as_str(),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(14.5_f32, theme::font_semibold()),
                        color: name_col,
                        ..Default::default()
                    },
                );
                let epoch_tag = if node.person.epoch > 0 {
                    format!("   Epoch {}", node.person.epoch)
                } else {
                    "   Epoch 0 · seed".to_owned()
                };
                head_job.append(
                    &epoch_tag,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(11.0_f32),
                        color: p.ink_on(p.amber, well_bg),
                        ..Default::default()
                    },
                );
                if node.person.accepted_turns > 0 {
                    head_job.append(
                        &format!(
                            " · {} {}",
                            node.person.accepted_turns,
                            if node.person.accepted_turns == 1 {
                                "turn"
                            } else {
                                "turns"
                            }
                        ),
                        0.0_f32,
                        egui::TextFormat {
                            font_id: FontId::monospace(11.0_f32),
                            color: well_muted,
                            ..Default::default()
                        },
                    );
                }
                let hg = painter.layout_job(head_job);
                let hh = hg.size().y;
                painter.galley(Pos2::new(info_x, cur_y), hg, name_col);
                cur_y += hh + 5.0_f32;

                let brief_line = if let Some(brief) = studio.active_brief.as_deref() {
                    if studio.active_brief_is_social {
                        format!("Evening Tea · {brief}")
                    } else {
                        brief.to_owned()
                    }
                } else if studio.active_brief_is_social {
                    "Evening Tea · open fellowship".to_owned()
                } else {
                    format!(
                        "{} {} · {} {}",
                        studio.open_works.max(studio.tasks),
                        if studio.open_works > 0 { "open" } else { "works" },
                        studio.deliveries,
                        if studio.deliveries == 1 {
                            "delivery"
                        } else {
                            "deliveries"
                        }
                    )
                };
                let mut brief_job = egui::text::LayoutJob {
                    wrap: egui::text::TextWrapping {
                        max_width: info_w,
                        max_rows: 2,
                        break_anywhere: false,
                        overflow_character: Some('…'),
                    },
                    ..Default::default()
                };
                brief_job.append(
                    &brief_line,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::proportional(12.0_f32),
                        color: well_muted,
                        ..Default::default()
                    },
                );
                let bg = painter.layout_job(brief_job);
                let bh = bg.size().y;
                painter.galley(Pos2::new(info_x, cur_y), bg, well_muted);
                cur_y += bh + 6.0_f32;

                if let Some(axes) = node.person.inclinations.as_ref() {
                    let top_axes = top_inclination_readout(axes);
                    if !top_axes.is_empty() && cur_y + 13.0_f32 <= rect.bottom() - 6.0_f32 {
                        let mut ax_job = egui::text::LayoutJob {
                            wrap: egui::text::TextWrapping::truncate_at_width(info_w),
                            ..Default::default()
                        };
                        let ax_col = p.ink_on(node.color, well_bg);
                        ax_job.append(
                            &top_axes,
                            0.0_f32,
                            egui::TextFormat {
                                font_id: FontId::monospace(10.5_f32),
                                color: ax_col,
                                ..Default::default()
                            },
                        );
                        let ag = painter.layout_job(ax_job);
                        painter.galley(Pos2::new(info_x, cur_y), ag, ax_col);
                    }
                }
            } else {
                let label_max_w = (slot_w - 6.0_f32).max(28.0_f32);
                let mut label_job = egui::text::LayoutJob {
                    wrap: egui::text::TextWrapping::truncate_at_width(label_max_w),
                    ..Default::default()
                };
                let name_col = if is_hov {
                    p.ink_on(node.color, well_bg)
                } else {
                    well_text
                };
                label_job.append(
                    node.person.label.as_str(),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(
                            11.5_f32,
                            if is_hov {
                                theme::font_semibold()
                            } else {
                                theme::font_medium()
                            },
                        ),
                        color: name_col,
                        ..Default::default()
                    },
                );
                if node.person.epoch > 1 {
                    label_job.append(
                        &format!(" E{}", node.person.epoch),
                        0.0_f32,
                        egui::TextFormat {
                            font_id: FontId::monospace(10.0_f32),
                            color: if is_hov {
                                p.ink_on(node.color, well_bg)
                            } else {
                                p.ink_on(p.amber, well_bg)
                            },
                            ..Default::default()
                        },
                    );
                }
                let lg = painter.layout_job(label_job);
                let lw = lg.size().x;
                let lh = lg.size().y;
                let label_y = (node.pos.y + node.diameter * 0.5_f32 + 4.0_f32)
                    .min(rect.bottom() - lh - 4.0_f32);
                let min_lx = rect.left() + 6.0_f32;
                let max_lx = (rect.right() - extra_reserve - lw - 6.0_f32).max(min_lx);
                let label_x = (node.pos.x - lw * 0.5_f32).clamp(min_lx, max_lx);
                painter.galley(Pos2::new(label_x, label_y), lg, name_col);
            }
        }

        if extra_people > 0 {
            let more_col = p.ink_on(p.muted, p.header);
            let more_g = painter.layout_no_wrap(
                format!("+{extra_people}"),
                FontId::monospace(10.5_f32),
                more_col,
            );
            let ms = more_g.size();
            let badge_w = (ms.x + 10.0_f32).max(24.0_f32);
            let badge_h = 20.0_f32;
            let badge_rect = Rect::from_center_size(
                Pos2::new(rect.right() - 8.0_f32 - badge_w * 0.5_f32, crystal_mid_y),
                egui::vec2(badge_w, badge_h),
            );
            let more_border = if p.dark {
                p.border
            } else {
                p.border_for(p.muted)
            };
            painter.rect(
                badge_rect,
                10.0_f32,
                p.header,
                Stroke::new(0.8_f32, more_border),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                Pos2::new(
                    badge_rect.center().x - ms.x * 0.5_f32,
                    badge_rect.center().y - ms.y * 0.5_f32,
                ),
                more_g,
                more_col,
            );
        }
    }

    // 5. Crisp 1px top inner specular glass catchlight + clean plinth frame.
    painter.line_segment(
        [
            Pos2::new(rect.left() + 8.0_f32, rect.top() + 1.0_f32),
            Pos2::new(rect.right() - 8.0_f32, rect.top() + 1.0_f32),
        ],
        Stroke::new(1.0_f32, p.specular),
    );
    let frame_col = if plinth_hovered {
        p.border.lerp_to_gamma(p.ink(lead_col), 0.52_f32)
    } else if dark {
        p.border.lerp_to_gamma(p.hairline, 0.5_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.55_f32)
    };
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(if plinth_hovered { 1.15_f32 } else { 1.0_f32 }, frame_col),
        egui::StrokeKind::Inside,
    );

    clicked_any
}

fn top_inclination_readout(inclinations: &[f32; 12]) -> String {
    let mut pairs: Vec<(&'static str, f32)> = design::CANONICAL_AXES
        .iter()
        .zip(inclinations.iter())
        .map(|(&axis, &val)| (axis, val))
        .filter(|(_, v)| v.is_finite() && v.abs() >= 0.12_f32)
        .collect();
    pairs.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
    pairs
        .into_iter()
        .take(3)
        .map(|(axis, val)| {
            let mut chars = axis.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            };
            format!("{title} {:+.2}", val)
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

impl WorkspacePauseDetail {
    fn canceled_pill_text(&self) -> Option<String> {
        if self.resolved_from_db {
            if self.canceled_personas > 0 {
                Some(format!("{} canceled", self.canceled_personas))
            } else if self.workspace_canceled || self.canceled_works > 0 {
                Some("Canceled".to_owned())
            } else {
                None
            }
        } else if self.canceled_controls > 0 {
            Some("Canceled".to_owned())
        } else {
            None
        }
    }

    fn paused_pill_text(&self) -> Option<String> {
        if self.resolved_from_db {
            if self.paused_personas > 0 {
                Some(format!("{} paused", self.paused_personas))
            } else if self.workspace_paused || self.paused_works > 0 {
                Some("Paused".to_owned())
            } else {
                None
            }
        } else if self.paused_controls > 0 {
            Some("Paused".to_owned())
        } else {
            None
        }
    }

    fn paused_tooltip(&self) -> (String, String) {
        if !self.resolved_from_db {
            return (
                "Studio paused".to_owned(),
                "Scheduling is paused — open this studio to resume when ready.".to_owned(),
            );
        }
        let p_word = |n: usize| if n == 1 { "persona" } else { "personas" };
        let w_word = |n: usize| if n == 1 { "work" } else { "works" };
        let title = if self.paused_personas > 0
            && self.active_personas > 0
            && self.paused_personas == self.active_personas
        {
            if self.global_state.as_deref() == Some("paused") {
                format!(
                    "All {} {} paused · Workspace paused",
                    self.paused_personas,
                    p_word(self.paused_personas)
                )
            } else if self.admission_state.as_deref() == Some("paused") {
                format!(
                    "All {} {} paused · Draining",
                    self.paused_personas,
                    p_word(self.paused_personas)
                )
            } else {
                format!(
                    "All {} {} paused",
                    self.paused_personas,
                    p_word(self.paused_personas)
                )
            }
        } else if self.paused_personas > 0 {
            if !self.paused_names.is_empty() && self.paused_names.len() <= 2 {
                format!(
                    "{} of {} {} paused ({})",
                    self.paused_personas,
                    self.active_personas,
                    p_word(self.active_personas),
                    self.paused_names.join(", ")
                )
            } else if self.paused_works > 0
                && self.global_state.is_none()
                && self.admission_state.is_none()
            {
                format!(
                    "{} of {} {} paused ({} {} paused)",
                    self.paused_personas,
                    self.active_personas,
                    p_word(self.active_personas),
                    self.paused_works,
                    w_word(self.paused_works)
                )
            } else {
                format!(
                    "{} of {} {} paused",
                    self.paused_personas,
                    self.active_personas,
                    p_word(self.active_personas)
                )
            }
        } else if self.admission_state.as_deref() == Some("paused") {
            "Draining · New calls paused".to_owned()
        } else {
            "Workspace paused".to_owned()
        };
        let detail = if let Some(reason) = self.primary_paused_reason.as_deref() {
            format!(
                "{}\nOpen this studio to resume when ready.",
                clip_reason(reason, 140)
            )
        } else {
            "Scheduling is paused — open this studio to resume when ready.".to_owned()
        };
        (title, detail)
    }

    fn canceled_tooltip(&self) -> (String, String) {
        if !self.resolved_from_db {
            return (
                "Studio canceled".to_owned(),
                "Run was canceled — open this studio to inspect or resume when ready.".to_owned(),
            );
        }
        let p_word = |n: usize| if n == 1 { "persona" } else { "personas" };
        let w_word = |n: usize| if n == 1 { "work" } else { "works" };
        let title = if self.canceled_personas > 0
            && self.active_personas > 0
            && self.canceled_personas == self.active_personas
        {
            if self.global_state.as_deref() == Some("canceled") {
                format!(
                    "All {} {} canceled · Workspace canceled",
                    self.canceled_personas,
                    p_word(self.canceled_personas)
                )
            } else {
                format!(
                    "All {} {} canceled",
                    self.canceled_personas,
                    p_word(self.canceled_personas)
                )
            }
        } else if self.canceled_personas > 0 {
            if !self.canceled_names.is_empty() && self.canceled_names.len() <= 2 {
                format!(
                    "{} of {} {} canceled ({})",
                    self.canceled_personas,
                    self.active_personas,
                    p_word(self.active_personas),
                    self.canceled_names.join(", ")
                )
            } else if self.canceled_works > 0
                && self.global_state.is_none()
                && self.admission_state.is_none()
            {
                format!(
                    "{} of {} {} canceled ({} {} canceled)",
                    self.canceled_personas,
                    self.active_personas,
                    p_word(self.active_personas),
                    self.canceled_works,
                    w_word(self.canceled_works)
                )
            } else {
                format!(
                    "{} of {} {} canceled",
                    self.canceled_personas,
                    self.active_personas,
                    p_word(self.active_personas)
                )
            }
        } else {
            "Workspace canceled".to_owned()
        };
        let detail = if let Some(reason) = self.primary_canceled_reason.as_deref() {
            format!(
                "{}\nOpen this studio to inspect or resume when ready.",
                clip_reason(reason, 140)
            )
        } else {
            "Run was canceled — open this studio to inspect or resume when ready.".to_owned()
        };
        (title, detail)
    }
}

fn clip_reason(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[derive(Default)]
struct TileAction {
    open: bool,
    clone_ensemble: bool,
    hovered: bool,
}

fn workspace_tile(
    ui: &mut Ui,
    entry: &SavedWorkspace,
    saved_idx: usize,
    tile_h: f32,
    is_cursor: bool,
) -> TileAction {
    let root = &entry.path;
    let name = entry.display_title.as_str();
    let (r, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), tile_h), Sense::click());
    let enabled = ui.is_enabled();
    if !ui.is_rect_visible(r) {
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                enabled,
                format!("Open {name}"),
            )
        });
        return TileAction::default();
    }
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let ui_ref: &Ui = ui;
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            enabled,
            format!("Open {name}"),
        )
    });

    // Equal-width peer spectrum segments in stable alphabetical roster order.
    let persona_segments: Vec<(Color32, u64)> = entry
        .people
        .iter()
        .take(5)
        .map(|person| (neural::persona_color(&person.id), person.accepted_turns))
        .collect();

    // First alphabetical studio peer hue anchors the subtle card accent when personas exist.
    let accent = if let Some(&(peer_hue, _)) = persona_segments.first() {
        peer_hue
    } else {
        let fallback_accents = [p.accent, p.green, p.blue, p.purple];
        let hash = name
            .bytes()
            .fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
        fallback_accents[hash % fallback_accents.len()]
    };
    let accent_ink = p.ink(accent);
    let surface_hue = if dark { accent } else { accent_ink };
    let pointer_on_card = response.hovered() || response.contains_pointer();
    let active = pointer_on_card || response.has_focus() || is_cursor;
    let pressed = response.is_pointer_button_down_on();
    let painter = ui_ref.painter();

    // Subtle warm espresso-obsidian elevation shadow in Graphite Dark & warm lift in Paper Light.
    let shadow = if active && !pressed {
        egui::Shadow {
            offset: [0, 4],
            blur: if dark { 16 } else { 14 },
            spread: 0,
            color: if dark {
                Color32::from_rgba_unmultiplied(12, 10, 8, 102)
            } else {
                Color32::from_rgba_unmultiplied(28, 25, 22, 24)
            },
        }
    } else if dark {
        egui::Shadow {
            offset: [0, 2],
            blur: 10,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(12, 10, 8, 62),
        }
    } else {
        p.shadow()
    };
    painter.add(egui::Shape::from(
        shadow.as_shape(r, egui::CornerRadius::same(10)),
    ));

    let base_glass = if dark {
        p.panel.lerp_to_gamma(Color32::from_rgb(35, 31, 28), 0.38_f32)
    } else {
        p.panel
    };
    let fill = if pressed {
        base_glass
            .lerp_to_gamma(surface_hue, if dark { 0.11_f32 } else { 0.06_f32 })
    } else if active {
        if dark {
            base_glass
                .lerp_to_gamma(p.hover, 0.45_f32)
                .lerp_to_gamma(accent, 0.055_f32)
        } else {
            base_glass.lerp_to_gamma(accent_ink, 0.032_f32)
        }
    } else {
        base_glass
    };

    let focus_border = response.has_focus() || is_cursor;
    let border_stroke = if active {
        Stroke::new(
            1.35_f32,
            accent_ink.lerp_to_gamma(accent, if dark { 0.25_f32 } else { 0.15_f32 }),
        )
    } else {
        Stroke::new(1.0_f32, p.border)
    };
    painter.rect_filled(r, 10, fill);

    // Subtle atmospheric top wash scaled by activity (calm for 0-turn studios).
    let has_turns = persona_segments.iter().any(|&(_, t)| t > 0);
    if r.width() > 24.0_f32 && r.height() > 30.0_f32 && (has_turns || active) {
        let wash_bands: [(f32, f32, f32); 3] = [
            (26.0_f32, 0.028_f32, 0.015_f32),
            (17.0_f32, 0.056_f32, 0.032_f32),
            (9.0_f32, 0.085_f32, 0.050_f32),
        ];
        let boost = if active { 1.24_f32 } else { 0.90_f32 };
        for (h, dark_t, light_t) in wash_bands {
            let band_rect = Rect::from_min_max(
                Pos2::new(r.left() + 1.0_f32, r.top() + 1.0_f32),
                Pos2::new(r.right() - 1.0_f32, r.top() + 1.0_f32 + h),
            );
            let tint =
                fill.lerp_to_gamma(surface_hue, (if dark { dark_t } else { light_t }) * boost);
            painter.rect_filled(
                band_rect,
                egui::CornerRadius {
                    nw: 9,
                    ne: 9,
                    sw: 0,
                    se: 0,
                },
                tint,
            );
        }
    }

    // Data-proportional top spectrum bar inset 2.5px from outer border so focus/hover strokes
    // never collide visually with a persona's lavender/violet spectrum hairline.
    if r.width() > 28.0_f32 {
        let hairline_h = if active { 2.8_f32 } else { 2.4_f32 };
        let hairline_y = r.top() + 2.5_f32;
        let hairline_rect = Rect::from_min_max(
            Pos2::new(r.left() + 12.0_f32, hairline_y),
            Pos2::new(r.right() - 12.0_f32, hairline_y + hairline_h),
        );
        paint_spectrum_bar(
            painter,
            hairline_rect,
            &persona_segments,
            accent,
            p,
            dark,
            active,
        );
        painter.line_segment(
            [
                Pos2::new(r.left() + 10.0_f32, hairline_y + hairline_h + 1.2_f32),
                Pos2::new(r.right() - 10.0_f32, hairline_y + hairline_h + 1.2_f32),
            ],
            Stroke::new(1.0_f32, p.specular),
        );
    }

    painter.rect_stroke(r, 10, border_stroke, egui::StrokeKind::Inside);
    if focus_border {
        painter.rect_stroke(
            r.expand(1.5_f32),
            11.5_f32,
            Stroke::new(1.25_f32, accent_ink.gamma_multiply(0.85_f32)),
            egui::StrokeKind::Outside,
        );
    }

    let pad_x = 16.0_f32;
    let inner_left = r.left() + pad_x;
    let inner_right = r.right() - pad_x;
    let inner_w = (inner_right - inner_left).max(1.0_f32);

    let galley = |text: RichText, width: f32| {
        egui::WidgetText::from(text).into_galley(
            ui_ref,
            Some(egui::TextWrapMode::Truncate),
            width.max(1.0_f32),
            egui::TextStyle::Body,
        )
    };

    // Row 1: Quiet recency/route, split status pills, and a FIXED-SLOT `Open ↗` affordance
    // so hovering a card NEVER shifts or evicts status pills.
    let row1_cy = r.top() + 22.0_f32;
    let compact_open_slot = inner_w < 330.0_f32;
    let open_fill = p
        .panel
        .lerp_to_gamma(surface_hue, if dark { 0.22_f32 } else { 0.11_f32 });
    let open_ink = p.ink_on(accent, open_fill);
    let open_label = if compact_open_slot { "↗" } else { "Open ↗" };
    let open_g = egui::WidgetText::from(
        design::semibold(open_label, if compact_open_slot { 11.5_f32 } else { 11.0_f32 })
            .color(open_ink),
    )
    .into_galley(
        ui_ref,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let open_slot_w = if compact_open_slot {
        24.0_f32
    } else {
        (open_g.size().x + 14.0_f32).ceil()
    };
    let open_rect = Rect::from_center_size(
        Pos2::new(inner_right - open_slot_w * 0.5_f32, row1_cy),
        egui::vec2(open_slot_w, 20.0_f32),
    );
    if active {
        let open_stroke = if dark {
            accent.gamma_multiply(0.45_f32)
        } else {
            open_ink.gamma_multiply(0.42_f32)
        };
        painter.rect(
            open_rect,
            6,
            open_fill,
            Stroke::new(1.0_f32, open_stroke),
            egui::StrokeKind::Inside,
        );
        let ow = open_g.size().x;
        let oh = open_g.size().y;
        painter.galley(
            Pos2::new(
                open_rect.center().x - ow * 0.5_f32,
                open_rect.center().y - oh * 0.5_f32,
            ),
            open_g,
            open_ink,
        );
    } else {
        let rest_col = p.muted.gamma_multiply(if dark { 0.48_f32 } else { 0.68_f32 });
        let rest_g = egui::WidgetText::from(design::medium("↗", 11.5_f32).color(rest_col))
            .into_galley(
                ui_ref,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            );
        let rw = rest_g.size().x;
        let rh = rest_g.size().y;
        let rest_x = if compact_open_slot {
            open_rect.center().x - rw * 0.5_f32
        } else {
            open_rect.right() - rw - 4.0_f32
        };
        painter.galley(
            Pos2::new(rest_x, open_rect.center().y - rh * 0.5_f32),
            rest_g,
            rest_col,
        );
    }
    let mut right_edge = open_rect.left() - 6.0_f32;

    // Pre-resolved on the background scanner thread (zero UI-thread SQLite).
    let pause_detail = &entry.pause_detail;
    let canceled_text = pause_detail.canceled_pill_text();
    let paused_text = pause_detail.paused_pill_text();

    // Track pill rects so each badge gets a crisp dedicated hover tooltip without blocking clicks.
    let mut canceled_pill_rect: Option<Rect> = None;
    let mut paused_pill_rect: Option<Rect> = None;
    let mut awaiting_pill_rect: Option<Rect> = None;

    // Place highest-priority `• N awaiting you` first (right-to-left) so hover `Open ↗` or
    // paused badges never crowd out open human requests.
    if entry.open_human_requests > 0 && right_edge > inner_left + 64.0_f32 {
        let attn_text = format!("{} awaiting you", entry.open_human_requests);
        let attn_fill = p.wash(p.amber);
        let attn_ink = p.ink_on(p.amber, attn_fill);
        let attn_g = egui::WidgetText::from(
            design::mono_bold(&attn_text, 10.5_f32).color(attn_ink),
        )
        .into_galley(
            ui_ref,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        );
        let pill_w = (attn_g.size().x + 21.0_f32).ceil();
        if right_edge - pill_w > inner_left + 50.0_f32 {
            let pill_rect = Rect::from_center_size(
                Pos2::new(right_edge - pill_w * 0.5_f32, row1_cy),
                egui::vec2(pill_w, 19.0_f32),
            );
            painter.rect(
                pill_rect,
                9.5_f32,
                attn_fill,
                Stroke::new(0.85_f32, p.border_for(p.amber)),
                egui::StrokeKind::Inside,
            );
            let dot_c = Pos2::new(pill_rect.left() + 8.0_f32, pill_rect.center().y);
            painter.circle_filled(dot_c, 3.4_f32, attn_ink.gamma_multiply(0.24_f32));
            painter.circle_filled(dot_c, 2.1_f32, attn_ink);
            let gh = attn_g.size().y;
            painter.galley(
                Pos2::new(pill_rect.left() + 13.5_f32, pill_rect.center().y - gh * 0.5_f32),
                attn_g,
                attn_ink,
            );
            awaiting_pill_rect = Some(pill_rect);
            right_edge = pill_rect.left() - 6.0_f32;
        }
    }

    // Distinct coral `• N canceled` / `• Canceled` pill matching affected personas.
    if let Some(ref label) = canceled_text {
        if right_edge > inner_left + 72.0_f32 {
            let canceled_fill = p.wash(p.coral);
            let canceled_ink = p.ink_on(p.coral, canceled_fill);
            let canceled_g = egui::WidgetText::from(
                RichText::new(label.as_str())
                    .monospace()
                    .size(10.5_f32)
                    .color(canceled_ink),
            )
            .into_galley(
                ui_ref,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            );
            let pill_w = (canceled_g.size().x + 21.0_f32).ceil();
            if right_edge - pill_w > inner_left + 54.0_f32 {
                let pill_rect = Rect::from_center_size(
                    Pos2::new(right_edge - pill_w * 0.5_f32, row1_cy),
                    egui::vec2(pill_w, 19.0_f32),
                );
                painter.rect(
                    pill_rect,
                    9.5_f32,
                    canceled_fill,
                    Stroke::new(0.85_f32, p.border_for(p.coral)),
                    egui::StrokeKind::Inside,
                );
                let dot_c = Pos2::new(pill_rect.left() + 8.0_f32, pill_rect.center().y);
                painter.circle_filled(dot_c, 2.1_f32, canceled_ink);
                let gh = canceled_g.size().y;
                painter.galley(
                    Pos2::new(pill_rect.left() + 13.5_f32, pill_rect.center().y - gh * 0.5_f32),
                    canceled_g,
                    canceled_ink,
                );
                canceled_pill_rect = Some(pill_rect);
                right_edge = pill_rect.left() - 6.0_f32;
            }
        }
    }

    // Muted `• N paused` / `• Paused` pill matching affected personas (consistent with Stage & Pulse).
    if let Some(ref label) = paused_text {
        if right_edge > inner_left + 72.0_f32 {
            let paused_fill = p.header;
            let paused_ink = p.ink_on(p.muted, paused_fill);
            let paused_border = if p.dark {
                p.border.lerp_to_gamma(p.muted, 0.16_f32)
            } else {
                p.border_for(p.muted)
            };
            let paused_g = egui::WidgetText::from(
                RichText::new(label.as_str())
                    .monospace()
                    .size(10.5_f32)
                    .color(paused_ink),
            )
            .into_galley(
                ui_ref,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            );
            let pill_w = (paused_g.size().x + 21.0_f32).ceil();
            if right_edge - pill_w > inner_left + 54.0_f32 {
                let pill_rect = Rect::from_center_size(
                    Pos2::new(right_edge - pill_w * 0.5_f32, row1_cy),
                    egui::vec2(pill_w, 19.0_f32),
                );
                painter.rect(
                    pill_rect,
                    9.5_f32,
                    paused_fill,
                    Stroke::new(0.85_f32, paused_border),
                    egui::StrokeKind::Inside,
                );
                let dot_c = Pos2::new(pill_rect.left() + 8.0_f32, pill_rect.center().y);
                painter.circle_filled(dot_c, 2.1_f32, paused_ink);
                let gh = paused_g.size().y;
                painter.galley(
                    Pos2::new(pill_rect.left() + 13.5_f32, pill_rect.center().y - gh * 0.5_f32),
                    paused_g,
                    paused_ink,
                );
                paused_pill_rect = Some(pill_rect);
                right_edge = pill_rect.left() - 6.0_f32;
            }
        }
    }

    let recent = format_relative_recency(entry.last_activity.or(entry.opened));
    let recency_line = if let Some(tag) = entry.route_tag.as_deref() {
        format!("{recent} · {tag}")
    } else {
        recent
    };
    let meta_x = inner_left;

    let meta_w = (right_edge - meta_x).max(1.0_f32);
    let recency_g = galley(
        RichText::new(recency_line.as_str()).size(11.5_f32).color(p.muted),
        meta_w,
    );
    let row1_clip = painter.with_clip_rect(painter.clip_rect().intersect(Rect::from_min_max(
        Pos2::new(meta_x, r.top() + 4.0_f32),
        Pos2::new(right_edge.max(meta_x), r.top() + 36.0_f32),
    )));
    row1_clip.galley(
        Pos2::new(meta_x, row1_cy - recency_g.size().y * 0.5_f32),
        recency_g,
        p.muted,
    );

    let divider_y = r.bottom() - 44.0_f32;

    // Row 2: Workspace title in crisp Inter SemiBold (`theme::SUBHEADING_TEXT`) with middle-elision for long slugs.
    let title_y = r.top() + 38.0_f32;
    let title_galley = fit_title_label(ui_ref, name, inner_w, theme::SUBHEADING_TEXT, p.text);
    let title_h = title_galley.size().y;
    let body_clip = painter.with_clip_rect(painter.clip_rect().intersect(Rect::from_min_max(
        Pos2::new(inner_left, r.top() + 34.0_f32),
        Pos2::new(inner_right, divider_y),
    )));
    body_clip.galley(Pos2::new(inner_left, title_y), title_galley, p.text);
    let mut content_bottom = title_y + title_h;

    // Row 3: Suppress path when parent is the default `editable-workspaces` folder; show custom paths only.
    if !entry.is_default_parent {
        let path_y = content_bottom + 2.0_f32;
        let path_hint = if entry.promoted_from_state {
            abbreviate_home(root)
        } else {
            abbreviated_parent(root)
        };
        if !path_hint.is_empty() {
            let path_galley = fit_path_label(ui_ref, &path_hint, inner_w, 11.5_f32, p.muted);
            content_bottom = path_y + path_galley.size().y;
            body_clip.galley(Pos2::new(inner_left, path_y), path_galley, p.muted);
        }
    }

    // Optional Row 3b: Crisp upright 1-line active brief preview (distinguishing Evening Tea).
    if let Some(brief) = entry.active_brief.as_deref() {
        let brief_y = content_bottom + 4.0_f32;
        if brief_y + 16.0_f32 < divider_y - 22.0_f32 {
            let brief_galley = if entry.active_brief_is_social {
                let mut job = egui::text::LayoutJob {
                    wrap: egui::text::TextWrapping::truncate_at_width(inner_w),
                    ..Default::default()
                };
                job.append(
                    "Evening Tea · ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(11.5_f32, theme::font_semibold()),
                        color: p.ink_on(p.teal, fill),
                        ..Default::default()
                    },
                );
                job.append(
                    brief,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::proportional(12.5_f32),
                        color: p.muted,
                        ..Default::default()
                    },
                );
                painter.layout_job(job)
            } else {
                galley(
                    RichText::new(brief).size(12.5_f32).color(p.muted),
                    inner_w,
                )
            };
            content_bottom = brief_y + brief_galley.size().y;
            body_clip.galley(Pos2::new(inner_left, brief_y), brief_galley, p.muted);
        }
    }

    // Row 4: Compact single-LayoutJob telemetry strip (`theme::CAPTION_TEXT` mono) that wraps
    // cleanly at metric boundaries so values like `"0 deliveries"` never clip mid-word.
    let mut row4_job = egui::text::LayoutJob {
        wrap: egui::text::TextWrapping {
            max_width: inner_w,
            max_rows: 2,
            break_anywhere: false,
            overflow_character: Some('…'),
        },
        ..Default::default()
    };
    let append_metric =
        |job: &mut egui::text::LayoutJob, idx: usize, label: &str, hue: Color32, is_active: bool| {
            if idx > 0 {
                job.append(
                    "  ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::proportional(theme::CAPTION_TEXT),
                        color: p.muted,
                        ..Default::default()
                    },
                );
            }
            let dot_col = if is_active { p.ink(hue) } else { p.muted };
            let text_col = if is_active {
                p.text.lerp_to_gamma(p.muted, 0.22_f32)
            } else {
                p.muted
            };
            job.append(
                "•\u{00A0}",
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::proportional(theme::CAPTION_TEXT),
                    color: dot_col,
                    ..Default::default()
                },
            );
            job.append(
                label,
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::monospace(theme::CAPTION_TEXT),
                    color: text_col,
                    ..Default::default()
                },
            );
        };
    let p_n = entry.people.len();
    let p_lbl = format!(
        "{p_n}\u{00A0}{}",
        if p_n == 1 { "persona" } else { "personas" }
    );
    append_metric(&mut row4_job, 0, &p_lbl, accent, p_n > 0);
    let w_lbl = if entry.open_works > 0 {
        format!("{}\u{00A0}open", entry.open_works)
    } else {
        let w_n = entry.tasks;
        format!("{w_n}\u{00A0}{}", if w_n == 1 { "work" } else { "works" })
    };
    append_metric(
        &mut row4_job,
        1,
        &w_lbl,
        p.blue,
        entry.open_works > 0 || entry.tasks > 0,
    );
    let d_n = entry.deliveries;
    let d_lbl = format!(
        "{d_n}\u{00A0}{}",
        if d_n == 1 { "delivery" } else { "deliveries" }
    );
    append_metric(&mut row4_job, 2, &d_lbl, p.green, d_n > 0);
    let row4_galley = painter.layout_job(row4_job);
    let row4_h = row4_galley.size().y;
    let telemetry_cy = (content_bottom + divider_y) * 0.5_f32;
    let telemetry_y = (telemetry_cy - row4_h * 0.5_f32)
        .max(content_bottom + 4.0_f32)
        .min((divider_y - row4_h - 4.0_f32).max(content_bottom + 2.0_f32));
    body_clip.galley(Pos2::new(inner_left, telemetry_y), row4_galley, p.muted);

    // Crisp hairline divider above the color-tinted persona identity footer.
    if r.width() > pad_x * 2.0_f32 {
        painter.hline(
            r.shrink2(egui::vec2(pad_x, 0.0_f32)).x_range(),
            divider_y,
            Stroke::new(1.0_f32, p.hairline),
        );
    }

    // Row 5: Color-tinted bordered persona medallion pills (23px Compact-LOD crystal + warm amber `E{epoch}`).
    let chip_cy = r.bottom() - 22.0_f32;
    let chip_h = 28.0_f32;
    let crystal_d = 23.0_f32;
    if entry.people.is_empty() {
        let empty_galley = galley(
            RichText::new("Ready for personas").size(12.0_f32).color(p.muted),
            inner_w,
        );
        painter.galley(
            Pos2::new(inner_left, chip_cy - empty_galley.size().y * 0.5_f32),
            empty_galley,
            p.muted,
        );
    } else {
        let mut x = inner_left;
        let max_right = inner_right;
        let total = entry.people.len();
        let mut shown = 0usize;
        for (idx, person) in entry.people.iter().enumerate() {
            let remaining_after = total.saturating_sub(idx + 1);
            let overflow_reserve = if remaining_after > 0 {
                42.0_f32
            } else {
                0.0_f32
            };
            let avail_for_chip = max_right - x - overflow_reserve;
            if shown > 0 && avail_for_chip < 72.0_f32 {
                break;
            }
            let color = neural::persona_color(&person.id);
            let chip_tint = if dark { color } else { p.ink(color) };
            let chip_fill = p
                .panel
                .lerp_to_gamma(chip_tint, if dark { 0.17_f32 } else { 0.085_f32 });
            let chip_ink = p.ink_on(color, chip_fill);
            let max_text_w = if remaining_after == 0 {
                (avail_for_chip - 40.0_f32).max(1.0_f32)
            } else if shown == 0 {
                let fair_cap = ((inner_w - 48.0_f32) * 0.52_f32).clamp(92.0_f32, 168.0_f32);
                (avail_for_chip - 40.0_f32).clamp(1.0_f32, fair_cap)
            } else {
                let fair_cap = ((inner_w - 48.0_f32) * 0.44_f32).clamp(82.0_f32, 140.0_f32);
                (avail_for_chip - 40.0_f32).clamp(1.0_f32, fair_cap)
            };
            let mut label_job = egui::text::LayoutJob {
                wrap: egui::text::TextWrapping::truncate_at_width(max_text_w),
                ..Default::default()
            };
            label_job.append(
                person.label.as_str(),
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::new(12.0_f32, theme::font_medium()),
                    color: chip_ink,
                    ..Default::default()
                },
            );
            if person.epoch > 1 {
                label_job.append(
                    &format!(" E{}", person.epoch),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(10.0_f32),
                        color: p.ink_on(p.amber, chip_fill),
                        ..Default::default()
                    },
                );
            }
            let label_galley = painter.layout_job(label_job);
            let chip_w = (40.0_f32 + label_galley.size().x).min((max_right - x).max(1.0_f32));
            if shown > 0 && x + chip_w + overflow_reserve > max_right {
                break;
            }
            let chip_rect = Rect::from_min_size(
                Pos2::new(x, chip_cy - chip_h * 0.5_f32),
                egui::vec2(chip_w, chip_h),
            );
            let chip_border = if dark {
                color.gamma_multiply(0.38_f32)
            } else {
                chip_ink.gamma_multiply(0.74_f32)
            };
            painter.rect(
                chip_rect,
                8,
                chip_fill,
                Stroke::new(1.0_f32, chip_border),
                egui::StrokeKind::Inside,
            );
            let mark = Rect::from_center_size(
                Pos2::new(chip_rect.left() + 14.5_f32, chip_cy),
                Vec2::splat(crystal_d),
            );
            let medallion_bg = if dark {
                p.plinth
                    .lerp_to_gamma(Color32::from_rgb(20, 18, 16), 0.45_f32)
            } else {
                p.panel
            };
            painter.circle_filled(mark.center(), crystal_d * 0.50_f32, medallion_bg);
            painter.circle_stroke(
                mark.center(),
                crystal_d * 0.50_f32,
                Stroke::new(
                    0.85_f32,
                    if dark {
                        color.gamma_multiply(0.38_f32)
                    } else {
                        chip_ink.gamma_multiply(0.74_f32)
                    },
                ),
            );
            let mut spec = design::PersonaSigilSpec::seeded(&person.id).into_medallion();
            spec.epoch = person.epoch;
            spec.inclinations = person.inclinations;
            spec.vad = person.vad;
            spec.contextual = person.vad.is_some();
            design::persona_sigil(ui_ref, mark, &person.label, color, &spec);
            let label_h = label_galley.size().y;
            let chip_clip = painter.with_clip_rect(
                painter
                    .clip_rect()
                    .intersect(chip_rect.shrink2(egui::vec2(2.0_f32, 0.0_f32))),
            );
            chip_clip.galley(
                Pos2::new(chip_rect.left() + 30.0_f32, chip_cy - label_h * 0.5_f32),
                label_galley,
                chip_ink,
            );
            x = chip_rect.right() + 6.0_f32;
            shown += 1;
        }
        let hidden = total.saturating_sub(shown);
        if hidden > 0 && max_right - x >= 26.0_f32 {
            let more_text = format!("+{hidden}");
            let more_ink = p.ink_on(p.muted, p.header);
            let more_galley = galley(
                design::mono_bold(more_text.as_str(), 11.5_f32).color(more_ink),
                (max_right - x - 10.0_f32).max(1.0_f32),
            );
            let more_w = (more_galley.size().x + 14.0_f32).min(max_right - x);
            let more_rect = Rect::from_min_size(
                Pos2::new(x, chip_cy - chip_h * 0.5_f32),
                egui::vec2(more_w, chip_h),
            );
            let more_border = if p.dark {
                p.border
            } else {
                p.border_for(p.muted)
            };
            painter.rect(
                more_rect,
                7,
                p.header,
                Stroke::new(1.0_f32, more_border),
                egui::StrokeKind::Inside,
            );
            let mw = more_galley.size().x;
            let mh = more_galley.size().y;
            painter.galley(
                Pos2::new(
                    more_rect.center().x - mw * 0.5_f32,
                    more_rect.center().y - mh * 0.5_f32,
                ),
                more_galley,
                more_ink,
            );
        }
    }

    let mut action = TileAction {
        open: false,
        clone_ensemble: false,
        hovered: pointer_on_card,
    };

    // Dedicated crisp hover tooltips for `• N awaiting you`, `• N canceled`, and `• N paused` badges.
    if let Some(pill_rect) = awaiting_pill_rect {
        let count = entry.open_human_requests;
        let badge_resp = ui
            .interact(
                pill_rect,
                ui.id().with(("tile-awaiting-badge", saved_idx)),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(move |ui| {
                let tp = theme::palette(ui);
                ui.set_max_width(280.0_f32);
                ui.label(
                    design::semibold(
                        format!(
                            "{count} open human {} awaiting you",
                            if count == 1 { "request" } else { "requests" }
                        ),
                        12.5_f32,
                    )
                    .color(tp.ink(tp.amber)),
                );
                ui.label(
                    RichText::new("Open this studio to answer and unblock personas.")
                        .size(11.5_f32)
                        .color(tp.muted),
                );
            });
        if badge_resp.hovered() {
            action.hovered = true;
        }
        if badge_resp.clicked() {
            action.open = true;
        }
    }
    if let Some(pill_rect) = canceled_pill_rect {
        let (tip_title, tip_body) = pause_detail.canceled_tooltip();
        let badge_resp = ui
            .interact(
                pill_rect,
                ui.id().with(("tile-canceled-badge", saved_idx)),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(move |ui| {
                let tp = theme::palette(ui);
                ui.set_max_width(290.0_f32);
                ui.label(design::semibold(&tip_title, 12.5_f32).color(tp.ink(tp.coral)));
                ui.add(
                    egui::Label::new(RichText::new(&tip_body).size(11.5_f32).color(tp.muted))
                        .wrap(),
                );
            });
        if badge_resp.hovered() {
            action.hovered = true;
        }
        if badge_resp.clicked() {
            action.open = true;
        }
    }
    if let Some(pill_rect) = paused_pill_rect {
        let (tip_title, tip_body) = pause_detail.paused_tooltip();
        let badge_resp = ui
            .interact(
                pill_rect,
                ui.id().with(("tile-paused-badge", saved_idx)),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_ui(move |ui| {
                let tp = theme::palette(ui);
                ui.set_max_width(290.0_f32);
                ui.label(design::semibold(&tip_title, 12.5_f32).color(tp.text));
                ui.add(
                    egui::Label::new(RichText::new(&tip_body).size(11.5_f32).color(tp.muted))
                        .wrap(),
                );
            });
        if badge_resp.hovered() {
            action.hovered = true;
        }
        if badge_resp.clicked() {
            action.open = true;
        }
    }

    let response = response
        .on_hover_ui(|ui| {
            let tip_p = theme::palette(ui);
            ui.set_max_width(390.0_f32);
            ui.spacing_mut().item_spacing.y = 5.0_f32;
            ui.horizontal_wrapped(|ui| {
                ui.label(design::semibold(name, 14.5_f32).color(tip_p.text));
                ui.label(
                    RichText::new("·  Studio")
                        .size(12.0_f32)
                        .color(tip_p.muted),
                );
                if let Some(tag) = entry.route_tag.as_deref() {
                    let tag_tone = match tag {
                        "Colab" => tip_p.teal,
                        "Local" => tip_p.green,
                        _ => tip_p.accent,
                    };
                    design::pill_tag(ui, tag, tag_tone, true, false);
                }
            });
            if let Some(brief) = entry.active_brief.as_deref() {
                ui.add(
                    egui::Label::new(RichText::new(brief).size(12.5_f32).color(tip_p.text)).wrap(),
                );
            }
            egui::Frame::new()
                .fill(tip_p.field)
                .stroke(Stroke::new(1.0_f32, tip_p.border))
                .corner_radius(5)
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(root.display().to_string())
                                .monospace()
                                .size(11.5_f32)
                                .color(tip_p.text),
                        )
                        .wrap(),
                    );
                });
            let mut status_parts = Vec::new();
            if entry.open_human_requests > 0 {
                status_parts.push(format!("{} awaiting you", entry.open_human_requests));
            }
            if let Some(ref label) = canceled_text {
                status_parts.push(label.clone());
            }
            if let Some(ref label) = paused_text {
                status_parts.push(label.clone());
            }
            let status_suffix = if status_parts.is_empty() {
                String::new()
            } else {
                format!("  ·  {}", status_parts.join("  ·  "))
            };
            ui.label(
                RichText::new(format!(
                    "{} {}  ·  {} {}  ·  {} {}{status_suffix}",
                    entry.people.len(),
                    if entry.people.len() == 1 {
                        "persona"
                    } else {
                        "personas"
                    },
                    entry.tasks,
                    if entry.tasks == 1 {
                        "work"
                    } else {
                        "works"
                    },
                    entry.deliveries,
                    if entry.deliveries == 1 {
                        "delivery"
                    } else {
                        "deliveries"
                    },
                ))
                .size(12.0_f32)
                .color(tip_p.muted),
            );
            if !entry.people.is_empty() {
                let roster = entry
                    .people
                    .iter()
                    .map(|person| {
                        let mut s = person.label.clone();
                        if person.epoch > 1 && person.accepted_turns > 0 {
                            s.push_str(&format!(
                                "\u{00A0}(E{},\u{00A0}{}t)",
                                person.epoch, person.accepted_turns
                            ));
                        } else if person.epoch > 1 {
                            s.push_str(&format!("\u{00A0}(E{})", person.epoch));
                        } else if person.accepted_turns > 0 {
                            s.push_str(&format!("\u{00A0}({}t)", person.accepted_turns));
                        }
                        s
                    })
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{} ({}): {roster}",
                            if entry.people.len() == 1 {
                                "Persona"
                            } else {
                                "Personas"
                            },
                            entry.people.len()
                        ))
                        .size(12.5_f32)
                        .color(tip_p.text),
                    )
                    .wrap(),
                );
            }
            ui.label(
                RichText::new(format!("{recency_line}  ·  Right-click for actions"))
                    .size(11.5_f32)
                    .color(tip_p.muted),
            );
        })
        .on_hover_cursor(egui::CursorIcon::PointingHand);

    if response.clicked() {
        action.open = true;
    }
    response.context_menu(|ui| {
        if ui.button("Open workspace").clicked() {
            action.open = true;
            ui.close();
        }
        if !entry.people.is_empty()
            && ui.button("Clone ensemble into new workspace…").clicked()
        {
            action.clone_ensemble = true;
            ui.close();
        }
        ui.separator();
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(root.display().to_string());
            ui.close();
        }
    });
    action
}

/// Stylized 16px Persona Studio amber compass-star/diamond monogram matching Stage.
fn paint_studio_monogram(ui: &mut Ui, p: theme::Palette) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(16.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let c = rect.center();
    let r = 7.2_f32;
    let w = 2.4_f32;
    let star_fill = p.amber;
    let halo_pts = vec![
        Pos2::new(c.x, c.y - r),
        Pos2::new(c.x + r, c.y),
        Pos2::new(c.x, c.y + r),
        Pos2::new(c.x - r, c.y),
    ];
    painter.add(egui::Shape::closed_line(
        halo_pts,
        Stroke::new(0.8_f32, star_fill.gamma_multiply(0.32_f32)),
    ));
    let vert = vec![
        Pos2::new(c.x, c.y - r),
        Pos2::new(c.x + w, c.y),
        Pos2::new(c.x, c.y + r),
        Pos2::new(c.x - w, c.y),
    ];
    let horiz = vec![
        Pos2::new(c.x + r, c.y),
        Pos2::new(c.x, c.y + w),
        Pos2::new(c.x - r, c.y),
        Pos2::new(c.x, c.y - w),
    ];
    painter.add(egui::Shape::convex_polygon(vert, star_fill, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(horiz, star_fill, Stroke::NONE));
    painter.circle_filled(c, 1.4_f32, p.panel);
}

fn top_bar_divider(ui: &mut Ui, p: theme::Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(6.0_f32, 18.0_f32), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.center().x, rect.top()),
            Pos2::new(rect.center().x, rect.bottom()),
        ],
        Stroke::new(1.0_f32, p.hairline),
    );
}

fn top_bar_button_stroke(p: theme::Palette, dark: bool) -> Stroke {
    if dark {
        Stroke::new(0.8_f32, p.border)
    } else {
        Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.55_f32))
    }
}

fn top_bar_action(label: &str, p: theme::Palette, dark: bool) -> egui::Button<'_> {
    egui::Button::new(design::medium(label, 12.5_f32).color(p.text))
        .fill(p.field)
        .stroke(top_bar_button_stroke(p, dark))
        .corner_radius(7)
        .min_size(egui::vec2(0.0_f32, 26.0_f32))
        .wrap_mode(egui::TextWrapMode::Extend)
}
