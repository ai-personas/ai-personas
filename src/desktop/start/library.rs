use super::*;
use eframe::egui::{Align2, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use theme::Icon;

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

        let bar = egui::TopBottomPanel::top("library-header")
            .min_height(42.0_f32)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(egui::Margin::symmetric(14, 7)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    ui.spacing_mut().button_padding = egui::vec2(10.0_f32, 3.5_f32);
                    paint_studio_monogram(ui, p);
                    if self.create_mode {
                        if ui
                            .add_enabled(
                                !self.busy,
                                egui::Button::new(
                                    design::semibold("Persona Studio", 14.0_f32).color(p.text),
                                )
                                .frame(false),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Back to workspaces")
                            .clicked()
                        {
                            self.create_mode = false;
                        }
                    } else {
                        ui.label(design::semibold("Persona Studio", 14.0_f32).color(p.text));
                    }
                    top_bar_divider(ui, p);
                    ui.label(
                        RichText::new(if self.create_mode {
                            "New workspace"
                        } else {
                            "Workspaces"
                        })
                        .size(12.5_f32)
                        .color(p.muted),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                        let pill_w = (galley.size().x + 30.0_f32).ceil();
                        let (pill_rect, pill_resp) = ui.allocate_exact_size(
                            egui::vec2(pill_w, 24.0_f32),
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
                                    .lerp_to_gamma(p.muted, if dark { 0.28_f32 } else { 0.36_f32 }),
                            )
                        };
                        ui.painter().rect(
                            pill_rect,
                            12.0_f32,
                            pill_fill,
                            pill_border,
                            egui::StrokeKind::Inside,
                        );
                        let dot_c = Pos2::new(pill_rect.left() + 11.0_f32, pill_rect.center().y);
                        ui.painter().circle_filled(dot_c, 4.2_f32, p.panel);
                        ui.painter()
                            .circle_stroke(dot_c, 4.2_f32, Stroke::new(1.2_f32, p.accent));
                        let fg = if pill_resp.hovered() {
                            p.text
                        } else {
                            p.ink_on(p.text, pill_fill)
                        };
                        let gh = galley.size().y;
                        ui.painter().galley(
                            Pos2::new(
                                pill_rect.left() + 20.0_f32,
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
                                    theme::primary_btn(ui, "+ New workspace")
                                })
                                .inner
                                .clicked()
                        {
                            start_create_bar = true;
                        }

                        if wide_bar {
                            if crate::desktop::llm_tracker::ui::paint_topbar_pill(
                                ui,
                                &self.llm_tracker.global_summary,
                                true,
                                false,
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
                    });
                });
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
        egui::CentralPanel::default()
            .frame(design::page_frame(ctx, pad))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("library-content", self.create_mode))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let width = ui.available_width().min(1340.0_f32);
                        let indent = ((ui.available_width() - width) * 0.5_f32).max(0.0_f32);
                        ui.horizontal_top(|ui| {
                            if indent > 1.0_f32 {
                                ui.add_space(indent - ui.spacing().item_spacing.x);
                            }
                            ui.vertical(|ui| {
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
                .inner_margin(egui::Margin::symmetric(16, 12))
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
                        Some("Across all local studios"),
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
            if let Some(resp) = win_resp {
                let win_rect = resp.response.rect;
                if !viewport.contains_rect(win_rect) && prev_rect != Some(win_rect) {
                    ctx.request_repaint();
                }
                let chrome_rect = win_rect.intersect(viewport);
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
            if scrim_resp.clicked()
                || (!egui::Popup::is_any_open(ctx)
                    && ctx.memory(|m| m.top_modal_layer().is_none())
                    && !ctx.wants_keyboard_input()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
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
                if scrim_resp.clicked()
                    || (!egui::Popup::is_any_open(ctx)
                        && ctx.memory(|m| m.top_modal_layer().is_none())
                        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
                {
                    open = false;
                }
                self.open_path &= open;
            }
        }
        if toggle_theme_bar {
            self.library_dark = !self.library_dark;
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
                    ui.label(design::safe_display("Reading your studios…", 30.0_f32, p.text));
                    ui.add_space(8.0_f32);
                    ui.horizontal(|ui| {
                        let row_w = 290.0_f32.min(ui.available_width());
                        let pad = ((ui.available_width() - row_w) * 0.5_f32).max(0.0_f32);
                        ui.add_space(pad);
                        design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                        ui.label(
                            RichText::new("Scanning local studio folders on this computer.")
                                .size(13.0_f32)
                                .color(p.muted),
                        );
                    });
                } else {
                    ui.label(design::safe_display(
                        "Assemble your first studio",
                        34.0_f32,
                        p.text,
                    ));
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
                                    .size(13.5_f32)
                                    .color(p.muted),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.add_space(18.0_f32);
                    ui.scope(|ui| {
                        ui.spacing_mut().button_padding = egui::vec2(18.0_f32, 8.0_f32);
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
        let editable_count = totals.editable_count;
        let archive_count = totals.archive_count;
        let needs_you_count = totals.needs_you_count;
        let has_both_kinds = editable_count > 0 && archive_count > 0;
        if !has_both_kinds {
            self.library_kind = LibraryKind::All;
        }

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
            let latest_recency =
                format_relative_recency(latest.last_activity.or(latest.opened), latest.editable);
            let latest_hue = latest
                .people
                .first()
                .map(|person| neural::persona_color(&person.id))
                .unwrap_or(p.accent);
            let latest_title = latest.display_title.as_str();
            let latest_path = &latest.path;

            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(11)
                .inner_margin(egui::Margin::symmetric(20, 14))
                .show(ui, |ui| {
                    let avail_w = ui.available_width();
                    ui.set_min_width(avail_w);
                    let mut draw_folio_copy = |ui: &mut Ui, open_hero: &mut Option<PathBuf>| {
                        ui.label(design::caption("Studio folio", p.ink_on(p.accent, p.panel)));
                        ui.add_space(1.0_f32);
                        ui.label(design::safe_display(
                            "Your studios",
                            if wide_hero { 32.0_f32 } else { 28.0_f32 },
                            p.text,
                        ));
                        ui.add_space(2.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Pick up a saved studio, inspect deliveries, or launch a new workspace.",
                                )
                                .size(13.0_f32)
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
                                p.ink_on(p.accent, p.panel),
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
                                p.ink_on(p.teal, p.panel),
                            ),
                            (
                                format!(
                                    "{total_works} {}",
                                    if total_works == 1 { "WORK" } else { "WORKS" }
                                ),
                                p.ink_on(p.blue, p.panel),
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
                                p.ink_on(p.green, p.panel),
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
                        let art_w = (avail_w * 0.45_f32).clamp(310.0_f32, 540.0_f32);
                        let left_w = (avail_w - art_w - gap).max(260.0_f32);
                        let art_h = 138.0_f32;
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(left_w);
                                draw_folio_copy(ui, &mut open_hero);
                            });
                            ui.add_space((gap - ui.spacing().item_spacing.x).max(0.0_f32));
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
        let has_active_filter = !self.library_filter.trim().is_empty()
            || self.library_kind != LibraryKind::All
            || self.library_needs_you;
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
                Stroke::new(0.9_f32, p.border)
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
                .selected_text(format!("Sort: {}", sort.label()))
                .width(126.0_f32)
                .show_ui(ui, |ui| {
                    for choice in [
                        LibrarySort::Recent,
                        LibrarySort::NeedsYou,
                        LibrarySort::Deliveries,
                        LibrarySort::Alpha,
                    ] {
                        if ui
                            .selectable_value(sort, choice, choice.label())
                            .changed()
                        {
                            changed = true;
                        }
                    }
                });
            changed
        };
        let mut show_search = |ui: &mut Ui| -> bool {
            let search_id = ui.id().with(("studio-search-field", "library-search"));
            if search_focus_req {
                ui.memory_mut(|m| m.request_focus(search_id));
            }
            design::search_field(
                ui,
                &mut self.library_filter,
                "Find studio or persona… (/)",
                "library-search",
            )
        };

        // Clean single-row triage + sort + search bar
        if ui.available_width() >= 780.0_f32 {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                if has_both_kinds {
                    let tabs = [
                        (LibraryKind::All, "All", Some(self.saved.len())),
                        (LibraryKind::Studios, "Studios", Some(editable_count)),
                        (LibraryKind::Archives, "Archives", Some(archive_count)),
                    ];
                    if design::segmented_tabs(
                        ui,
                        "library-kind-filter",
                        &mut self.library_kind,
                        &tabs,
                        None,
                    ) {
                        filter_changed = true;
                    }
                }
                if show_needs_you_chip(ui, &mut self.library_needs_you) {
                    filter_changed = true;
                }
                if has_active_filter || !has_both_kinds {
                    ui.label(
                        RichText::new(&count_detail)
                            .size(12.0_f32)
                            .color(p.muted),
                    );
                }
                design::action_at_right(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    if show_sort_control(ui, &mut self.library_sort, "library-sort-wide") {
                        filter_changed = true;
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(248.0_f32, ui.spacing().interact_size.y),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if show_search(ui) {
                                filter_changed = true;
                            }
                        },
                    );
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 6.0_f32);
                if has_both_kinds {
                    let tabs = [
                        (LibraryKind::All, "All", Some(self.saved.len())),
                        (LibraryKind::Studios, "Studios", Some(editable_count)),
                        (LibraryKind::Archives, "Archives", Some(archive_count)),
                    ];
                    if design::segmented_tabs(
                        ui,
                        "library-kind-filter-compact",
                        &mut self.library_kind,
                        &tabs,
                        None,
                    ) {
                        filter_changed = true;
                    }
                }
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
            if show_search(ui) {
                filter_changed = true;
            }
        }

        if filter_changed {
            self.refresh_library_filter_cache();
            self.library_cursor = (!self.library_filter_cache.indices.is_empty()).then_some(0);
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
            let library_gen = self.library_gen;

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
                                            library_gen,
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
            self.library_kind = LibraryKind::All;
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
            || cache.kind != Some(self.library_kind)
            || cache.needs_you != self.library_needs_you
            || cache.sort != Some(self.library_sort)
            || cache.filter != self.library_filter;
        if !dirty {
            return;
        }
        cache.filter.clear();
        cache.filter.push_str(&self.library_filter);
        cache.kind = Some(self.library_kind);
        cache.needs_you = self.library_needs_you;
        cache.sort = Some(self.library_sort);
        cache.generation = self.library_gen;

        let query = self.library_filter.trim().to_lowercase();
        cache.indices.clear();
        for (idx, entry) in self.saved.iter().enumerate() {
            let kind_ok = match self.library_kind {
                LibraryKind::All => true,
                LibraryKind::Studios => entry.editable,
                LibraryKind::Archives => !entry.editable,
            };
            if !kind_ok {
                continue;
            }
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
        self.busy = true;
        self.cancellable = false;
        self.error = None;
        let (tx, ctx, operator) = (self.tx.clone(), ctx.clone(), self.operator.clone());
        std::thread::spawn(move || {
            let result = (|| {
                tokio::runtime::Runtime::new()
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
            let _ = tx.send(Update::Opened(result));
            ctx.request_repaint();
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
    fit_slug_galley(ui, name, max_width, |s| design::safe_display(s, size, color))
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

fn format_relative_recency(time: Option<std::time::SystemTime>, editable: bool) -> String {
    let Some(secs) = time.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()) else {
        return if editable {
            "Saved studio".to_owned()
        } else {
            "Archived session".to_owned()
        };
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
/// alphabetical roster order, real persona names + epoch (`e2` when > 1), subtle connecting arcs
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

    // Compute clean orbital node positions & uniform peer crystal diameters.
    let top_bar_h = 24.0_f32;
    let label_band_h = 22.0_f32;
    let extra_reserve = if extra_people > 0 { 32.0_f32 } else { 0.0_f32 };
    let usable_w = (rect.width() - 20.0_f32 - extra_reserve).max(40.0_f32);
    let slot_w = if shown > 0 {
        usable_w / shown as f32
    } else {
        usable_w
    };
    let h_scale = ((rect.height() - top_bar_h - label_band_h) / 86.0_f32).clamp(0.74_f32, 1.05_f32);
    let crystal_mid_y =
        rect.top() + top_bar_h + (rect.height() - top_bar_h - label_band_h) * 0.48_f32;

    struct SpotlightNode<'a> {
        pos: Pos2,
        diameter: f32,
        slot_rect: Rect,
        person: &'a SavedPersona,
        color: Color32,
    }

    let mut nodes: Vec<SpotlightNode<'_>> = Vec::with_capacity(shown);
    for (i, person) in studio.people.iter().take(shown).enumerate() {
        let cx = rect.left() + 10.0_f32 + slot_w * (i as f32 + 0.5_f32);
        let lift = if shown >= 3 {
            let u = (i as f32 / (shown - 1) as f32) * 2.0_f32 - 1.0_f32;
            -4.0_f32 * (1.0_f32 - u * u)
        } else {
            0.0_f32
        };
        let cy = crystal_mid_y + lift;
        let raw_d = if shown <= 2 { 38.0_f32 } else { 34.0_f32 };
        let max_slot_d = (slot_w - 10.0_f32).clamp(22.0_f32, 40.0_f32);
        let diameter = (raw_d * h_scale).clamp(22.0_f32, max_slot_d);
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
                        design::mono_bold(format!("e{p_epoch}"), 11.0_f32).color(tp.muted),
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

    // 1. Recessed optical plinth + soft ambient glow from the studio's personas.
    let well_bg = if dark {
        p.plinth.lerp_to_gamma(Color32::from_rgb(18, 22, 27), 0.50_f32)
    } else {
        p.canvas.lerp_to_gamma(p.plinth, 0.45_f32)
    };
    painter.rect_filled(rect, corner, well_bg);

    let glow_tint = |hue: Color32| if dark { hue } else { p.ink(hue) };
    let base_r = rect.height().min(rect.width() * 0.48_f32);
    if let Some(first) = nodes.first() {
        let lead = glow_tint(first.color);
        let glow_c = Pos2::new(
            rect.left() + rect.width() * 0.28_f32,
            rect.top() + rect.height() * 0.52_f32,
        );
        for (factor, alpha_dark, alpha_light) in [
            (1.15_f32, 0.036_f32, 0.026_f32),
            (0.68_f32, 0.062_f32, 0.044_f32),
        ] {
            let a = if dark { alpha_dark } else { alpha_light };
            painter.circle_filled(glow_c, base_r * factor, lead.gamma_multiply(a));
        }
        if let Some(second) = nodes.get(1) {
            let glow_c2 = Pos2::new(
                rect.left() + rect.width() * 0.74_f32,
                rect.top() + rect.height() * 0.56_f32,
            );
            let second_tint = glow_tint(second.color);
            for (factor, alpha_dark, alpha_light) in [
                (1.05_f32, 0.032_f32, 0.022_f32),
                (0.62_f32, 0.054_f32, 0.038_f32),
            ] {
                let a = if dark { alpha_dark } else { alpha_light };
                painter.circle_filled(glow_c2, base_r * factor, second_tint.gamma_multiply(a));
            }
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
    } else if total_turns > 0 {
        format!(
            "{total_turns} {}",
            if total_turns == 1 { "turn" } else { "turns" }
        )
    } else {
        format_relative_recency(studio.last_activity.or(studio.opened), studio.editable)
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
        let empty_label = if studio.editable {
            "No personas seeded yet"
        } else {
            "Archived session"
        };
        let empty_g = painter.layout_no_wrap(
            empty_label.to_owned(),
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

        // Render each real persona crystal + cleanly legible name + epoch (`e2` when > 1) beneath.
        for (i, node) in nodes.iter().enumerate() {
            let is_hov = hovered_node == Some(i);
            let glow_r = node.diameter * if is_hov { 0.80_f32 } else { 0.66_f32 };
            let glow_a = if is_hov {
                if dark { 0.24_f32 } else { 0.16_f32 }
            } else if dark {
                0.13_f32
            } else {
                0.085_f32
            };
            painter.circle_filled(node.pos, glow_r, glow_tint(node.color).gamma_multiply(glow_a));
            let sigil_rect = Rect::from_center_size(node.pos, Vec2::splat(node.diameter));
            let mut spec = design::PersonaSigilSpec::seeded(&node.person.id);
            spec.epoch = node.person.epoch;
            design::persona_sigil(ui, sigil_rect, &node.person.label, node.color, &spec);

            let label_max_w = (slot_w - 6.0_f32).max(28.0_f32);
            let mut label_job = egui::text::LayoutJob::default();
            label_job.wrap = egui::text::TextWrapping::truncate_at_width(label_max_w);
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
                    &format!(" e{}", node.person.epoch),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(10.0_f32),
                        color: if is_hov {
                            p.ink_on(node.color, well_bg)
                        } else {
                            well_muted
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
            painter.rect(
                badge_rect,
                10.0_f32,
                p.header,
                Stroke::new(0.8_f32, p.border),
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

    // 5. Clean plinth frame (accented gently when hovered so click-to-open is clear).
    let frame_col = if plinth_hovered {
        p.border.lerp_to_gamma(p.ink(lead_col), 0.52_f32)
    } else {
        p.border.lerp_to_gamma(p.hairline, 0.5_f32)
    };
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(if plinth_hovered { 1.15_f32 } else { 1.0_f32 }, frame_col),
        egui::StrokeKind::Inside,
    );

    clicked_any
}

#[derive(Clone, Default)]
struct WorkspacePauseDetail {
    active_personas: usize,
    paused_personas: usize,
    canceled_personas: usize,
    paused_works: usize,
    canceled_works: usize,
    paused_controls: usize,
    canceled_controls: usize,
    global_state: Option<String>,
    admission_state: Option<String>,
    workspace_paused: bool,
    workspace_canceled: bool,
    paused_names: Vec<String>,
    canceled_names: Vec<String>,
    primary_paused_reason: Option<String>,
    primary_canceled_reason: Option<String>,
    resolved_from_db: bool,
}

impl WorkspacePauseDetail {
    fn fallback(paused_controls: usize, canceled_controls: usize) -> Self {
        Self {
            paused_controls,
            canceled_controls,
            workspace_paused: paused_controls > 0 && canceled_controls == 0,
            workspace_canceled: canceled_controls > 0,
            resolved_from_db: false,
            ..Self::default()
        }
    }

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

fn query_workspace_pause_detail(root: &Path) -> rusqlite::Result<WorkspacePauseDetail> {
    let db_path = root.join("neural.sqlite");
    let database = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    database.busy_timeout(std::time::Duration::from_millis(40))?;
    database.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;

    let mut paused_controls = 0usize;
    let mut canceled_controls = 0usize;
    let mut global_control: Option<(String, String)> = None;
    let mut admission_control: Option<(String, String)> = None;
    let mut work_controls: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut persona_controls: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    {
        let mut stmt = database.prepare(
            "SELECT scope, state, COALESCE(reason, '')
             FROM controls
             WHERE state IN ('paused', 'canceled') AND scope NOT LIKE 'job:%'
             ORDER BY scope",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (scope, state, reason_raw) = row?;
            let reason = reason_raw.trim().to_owned();
            if state == "canceled" {
                canceled_controls += 1;
            } else {
                paused_controls += 1;
            }
            if scope == "global" {
                global_control = Some((state, reason));
            } else if scope == "admission" {
                admission_control = Some((state, reason));
            } else if let Some(wid) = scope.strip_prefix("work:") {
                if !wid.is_empty() {
                    work_controls.insert(wid.to_owned(), (state, reason));
                }
            } else if let Some(pid) = scope.strip_prefix("persona:") {
                if !pid.is_empty() {
                    persona_controls.insert(pid.to_owned(), (state, reason));
                }
            }
        }
    }

    let mut personas: Vec<(String, String, bool)> = Vec::new();
    {
        let mut stmt = database.prepare(
            "SELECT h.id,
                    COALESCE(NULLIF(json_extract(CAST(o.bytes AS TEXT),'$.label'),''), h.id),
                    CASE
                        WHEN COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.lifecycle'),'') = 'retired'
                          OR COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.retired'), 0) = 1
                        THEN 1 ELSE 0
                    END
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='persona'
             ORDER BY 2 COLLATE NOCASE, h.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            personas.push(row?);
        }
    }

    let mut open_works: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut stmt = database.prepare(
            "SELECT h.id
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='work'
               AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.phase'),'open') != 'dissolved'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let wid = row?;
            if !wid.is_empty() {
                open_works.insert(wid);
            }
        }
    }

    let mut has_open_part: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut persona_active_works: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut work_active_members: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if !open_works.is_empty() {
        let mut stmt = database.prepare(
            "SELECT o.bytes
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='participation'",
        )?;
        let rows = stmt.query_map([], |row| match row.get_ref(0)? {
            rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => {
                Ok(b.to_vec())
            }
            _ => Ok(Vec::new()),
        })?;
        for row in rows {
            let bytes = row?;
            let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let pid = body["persona"].as_str().unwrap_or("");
            let wid = body["work"].as_str().unwrap_or("");
            if pid.is_empty() || wid.is_empty() || !open_works.contains(wid) {
                continue;
            }
            has_open_part.insert(pid.to_owned());
            let closed = body["closed_by_activity"].is_string()
                || body["closed_by_activity"].is_object();
            let departed = body["departure"].is_string() || body["departure"].is_object();
            let declined = body["declined"] == true;
            if closed || departed || declined {
                continue;
            }
            let stopped = matches!(
                body["continuation"]["kind"].as_str(),
                Some("stop" | "stopped")
            ) && body["pending_resume"].is_null();
            if stopped {
                continue;
            }
            let p_works = persona_active_works.entry(pid.to_owned()).or_default();
            if !p_works.iter().any(|w| w == wid) {
                p_works.push(wid.to_owned());
            }
            let w_members = work_active_members.entry(wid.to_owned()).or_default();
            if !w_members.iter().any(|p| p == pid) {
                w_members.push(pid.to_owned());
            }
        }
    }

    fn pick_better_hold<'a>(
        current: Option<(u8, u8, &'a str, &'a str)>,
        scope_rank: u8,
        state: &'a str,
        reason: &'a str,
    ) -> Option<(u8, u8, &'a str, &'a str)> {
        let severity_rank = if state == "canceled" { 0 } else { 1 };
        let candidate = (severity_rank, scope_rank, state, reason);
        match current {
            None => Some(candidate),
            Some(prev) if (candidate.0, candidate.1) < (prev.0, prev.1) => Some(candidate),
            Some(prev) => Some(prev),
        }
    }

    let mut active_personas = 0usize;
    let mut paused_personas = 0usize;
    let mut canceled_personas = 0usize;
    let mut paused_names: Vec<String> = Vec::new();
    let mut canceled_names: Vec<String> = Vec::new();
    let mut persona_state: std::collections::HashMap<String, &'static str> =
        std::collections::HashMap::new();
    let mut primary_paused_reason: Option<String> = global_control
        .as_ref()
        .filter(|(st, r)| st == "paused" && !r.is_empty())
        .map(|(_, r)| r.clone())
        .or_else(|| {
            admission_control
                .as_ref()
                .filter(|(st, r)| st == "paused" && !r.is_empty())
                .map(|(_, r)| r.clone())
        });
    let mut primary_canceled_reason: Option<String> = global_control
        .as_ref()
        .filter(|(st, r)| st == "canceled" && !r.is_empty())
        .map(|(_, r)| r.clone())
        .or_else(|| {
            admission_control
                .as_ref()
                .filter(|(st, r)| st == "canceled" && !r.is_empty())
                .map(|(_, r)| r.clone())
        });

    for (pid, label, retired) in &personas {
        if *retired {
            continue;
        }
        active_personas += 1;
        let active_works = persona_active_works
            .get(pid.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if has_open_part.contains(pid.as_str()) && active_works.is_empty() {
            continue;
        }
        let mut best: Option<(u8, u8, &str, &str)> = None;
        if let Some((state, reason)) = persona_controls.get(pid.as_str()) {
            best = pick_better_hold(best, 0, state.as_str(), reason.as_str());
        }
        for wid in active_works {
            if let Some((state, reason)) = work_controls.get(wid.as_str()) {
                best = pick_better_hold(best, 1, state.as_str(), reason.as_str());
            }
        }
        if let Some((state, reason)) = global_control.as_ref() {
            best = pick_better_hold(best, 2, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = admission_control.as_ref() {
            best = pick_better_hold(best, 3, state.as_str(), reason.as_str());
        }
        if let Some((_, _, state, reason)) = best {
            if state == "canceled" {
                canceled_personas += 1;
                canceled_names.push(label.clone());
                persona_state.insert(pid.clone(), "canceled");
                if primary_canceled_reason.is_none() && !reason.is_empty() {
                    primary_canceled_reason = Some(reason.to_owned());
                }
            } else {
                paused_personas += 1;
                paused_names.push(label.clone());
                persona_state.insert(pid.clone(), "paused");
                if primary_paused_reason.is_none() && !reason.is_empty() {
                    primary_paused_reason = Some(reason.to_owned());
                }
            }
        }
    }

    let mut paused_works = 0usize;
    let mut canceled_works = 0usize;
    for wid in &open_works {
        let mut best: Option<(u8, u8, &str, &str)> = None;
        if let Some((state, reason)) = work_controls.get(wid.as_str()) {
            best = pick_better_hold(best, 1, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = global_control.as_ref() {
            best = pick_better_hold(best, 2, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = admission_control.as_ref() {
            best = pick_better_hold(best, 3, state.as_str(), reason.as_str());
        }
        let work_hold = if let Some((_, _, state, _)) = best {
            Some(state)
        } else if let Some(members) = work_active_members.get(wid.as_str()).filter(|m| !m.is_empty())
        {
            let mut all_held = true;
            let mut any_paused = false;
            let mut any_canceled = false;
            for member in members {
                match persona_state.get(member.as_str()).copied() {
                    Some("paused") => any_paused = true,
                    Some("canceled") => any_canceled = true,
                    _ => {
                        all_held = false;
                        break;
                    }
                }
            }
            if all_held && any_paused {
                Some("paused")
            } else if all_held && any_canceled {
                Some("canceled")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(state) = work_hold {
            if state == "canceled" {
                canceled_works += 1;
            } else {
                paused_works += 1;
            }
        }
    }

    let global_state = global_control.map(|(st, _)| st);
    let admission_state = admission_control.map(|(st, _)| st);
    let workspace_canceled = global_state.as_deref() == Some("canceled")
        || admission_state.as_deref() == Some("canceled")
        || (active_personas > 0 && canceled_personas == active_personas);
    let workspace_paused = !workspace_canceled
        && (global_state.as_deref() == Some("paused")
            || admission_state.as_deref() == Some("paused")
            || (active_personas > 0
                && paused_personas + canceled_personas == active_personas
                && paused_personas > 0));

    Ok(WorkspacePauseDetail {
        active_personas,
        paused_personas,
        canceled_personas,
        paused_works,
        canceled_works,
        paused_controls,
        canceled_controls,
        global_state,
        admission_state,
        workspace_paused,
        workspace_canceled,
        paused_names,
        canceled_names,
        primary_paused_reason,
        primary_canceled_reason,
        resolved_from_db: true,
    })
}

fn resolve_workspace_pause_detail(
    entry: &SavedWorkspace,
    library_gen: u64,
) -> WorkspacePauseDetail {
    if entry.paused_controls == 0 && entry.canceled_controls == 0 {
        return WorkspacePauseDetail::default();
    }
    if !entry.editable {
        return WorkspacePauseDetail::fallback(entry.paused_controls, entry.canceled_controls);
    }
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<(PathBuf, u64, usize, usize), WorkspacePauseDetail>,
        >,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let key = (
        entry.path.clone(),
        library_gen,
        entry.paused_controls,
        entry.canceled_controls,
    );
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            return hit.clone();
        }
    }
    let resolved = query_workspace_pause_detail(&entry.path).unwrap_or_else(|_| {
        WorkspacePauseDetail::fallback(entry.paused_controls, entry.canceled_controls)
    });
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 256 {
            guard.retain(|k, _| k.1 == library_gen);
        }
        guard.insert(key, resolved.clone());
    }
    resolved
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
    library_gen: u64,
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

    // Subtle elevation shadow in both Graphite Dark and Paper Light that deepens on hover/focus.
    let shadow = if active && !pressed {
        egui::Shadow {
            offset: [0, 4],
            blur: if dark { 16 } else { 14 },
            spread: 0,
            color: if dark {
                Color32::from_rgba_unmultiplied(4, 5, 8, 92)
            } else {
                Color32::from_rgba_unmultiplied(28, 25, 22, 24)
            },
        }
    } else if dark {
        egui::Shadow {
            offset: [0, 2],
            blur: 10,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(4, 5, 8, 56),
        }
    } else {
        p.shadow()
    };
    painter.add(egui::Shape::from(
        shadow.as_shape(r, egui::CornerRadius::same(10)),
    ));

    let fill = if pressed {
        p.panel
            .lerp_to_gamma(surface_hue, if dark { 0.10_f32 } else { 0.06_f32 })
    } else if active {
        if dark {
            p.panel
                .lerp_to_gamma(p.hover, 0.55_f32)
                .lerp_to_gamma(accent, 0.04_f32)
        } else {
            p.panel.lerp_to_gamma(accent_ink, 0.032_f32)
        }
    } else {
        p.panel
    };

    let border_stroke = if response.has_focus() || is_cursor {
        Stroke::new(1.5_f32, p.accent)
    } else if active {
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

    // Data-proportional top spectrum bar (6% floor, calm hairline for 0-turn studios).
    if r.width() > 28.0_f32 {
        let hairline_h = if active { 3.0_f32 } else { 2.5_f32 };
        let hairline_rect = Rect::from_min_max(
            Pos2::new(r.left() + 10.0_f32, r.top() + 1.0_f32),
            Pos2::new(r.right() - 10.0_f32, r.top() + 1.0_f32 + hairline_h),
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
    }

    painter.rect_stroke(r, 10, border_stroke, egui::StrokeKind::Inside);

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

    // Row 1: Quiet recency/route (only show `Archive` badge when `!editable`), split status pills,
    // and hover-revealed `Open ↗` affordance (zero static `[↗]` or `[📁] Studio` repetition).
    let row1_cy = r.top() + 21.0_f32;
    let mut right_edge = inner_right;

    // Reveal `Open ↗` only on hover/focus/cursor.
    if active {
        let open_fill = p
            .panel
            .lerp_to_gamma(surface_hue, if dark { 0.22_f32 } else { 0.11_f32 });
        let open_ink = p.ink_on(accent, open_fill);
        let open_g = egui::WidgetText::from(design::semibold("Open ↗", 11.0_f32).color(open_ink))
            .into_galley(
                ui_ref,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Body,
            );
        let pill_w = (open_g.size().x + 14.0_f32).ceil();
        let open_rect = Rect::from_center_size(
            Pos2::new(right_edge - pill_w * 0.5_f32, row1_cy),
            egui::vec2(pill_w, 20.0_f32),
        );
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
            Pos2::new(open_rect.center().x - ow * 0.5_f32, open_rect.center().y - oh * 0.5_f32),
            open_g,
            open_ink,
        );
        right_edge = open_rect.left() - 6.0_f32;
    }

    // Resolve per-persona & workspace-level pause/cancel counts (never show `1 paused` when
    // global pause holds all personas).
    let pause_detail = resolve_workspace_pause_detail(entry, library_gen);
    let canceled_text = pause_detail.canceled_pill_text();
    let paused_text = pause_detail.paused_pill_text();

    // Track pill rects so each badge gets a crisp dedicated hover tooltip without blocking clicks.
    let mut canceled_pill_rect: Option<Rect> = None;
    let mut paused_pill_rect: Option<Rect> = None;
    let mut awaiting_pill_rect: Option<Rect> = None;

    // Place highest-priority `• N awaiting you` first (right-to-left) so hover `Open ↗` or
    // paused badges never crowd out open human requests.
    if entry.open_human_requests > 0 && right_edge > inner_left + 92.0_f32 {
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
        if right_edge - pill_w > inner_left + 68.0_f32 {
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
        if right_edge > inner_left + 104.0_f32 {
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
            if right_edge - pill_w > inner_left + 78.0_f32 {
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
        if right_edge > inner_left + 104.0_f32 {
            let paused_fill = p.header;
            let paused_ink = p.ink_on(p.muted, paused_fill);
            let paused_border = p
                .border
                .lerp_to_gamma(p.muted, if dark { 0.16_f32 } else { 0.28_f32 });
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
            if right_edge - pill_w > inner_left + 78.0_f32 {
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

    let recent = format_relative_recency(entry.last_activity.or(entry.opened), entry.editable);
    let recency_line = if let Some(tag) = entry.route_tag.as_deref() {
        format!("{recent} · {tag}")
    } else {
        recent
    };
    let mut meta_x = inner_left;
    if !entry.editable {
        // Show `Archive` badge only for read-only archives (never repeat `[📁] Studio` on editable studios).
        let badge_fill = p
            .panel
            .lerp_to_gamma(surface_hue, if dark { 0.18_f32 } else { 0.09_f32 });
        let badge_ink = p.ink_on(accent, badge_fill);
        let badge_g = egui::WidgetText::from(
            design::semibold("Archive", 10.5_f32).color(badge_ink),
        )
        .into_galley(
            ui_ref,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        );
        let bw = (badge_g.size().x + 24.0_f32).ceil();
        let badge_rect = Rect::from_min_size(
            Pos2::new(meta_x, row1_cy - 9.5_f32),
            egui::vec2(bw, 19.0_f32),
        );
        let badge_stroke = if dark {
            accent.gamma_multiply(0.36_f32)
        } else {
            badge_ink.gamma_multiply(0.38_f32)
        };
        painter.rect(
            badge_rect,
            6,
            badge_fill,
            Stroke::new(0.85_f32, badge_stroke),
            egui::StrokeKind::Inside,
        );
        let icon_rect = Rect::from_center_size(
            Pos2::new(badge_rect.left() + 10.0_f32, badge_rect.center().y),
            Vec2::splat(11.0_f32),
        );
        theme::paint_icon(painter, icon_rect, Icon::Sessions, badge_ink);
        let bh = badge_g.size().y;
        painter.galley(
            Pos2::new(badge_rect.left() + 18.0_f32, badge_rect.center().y - bh * 0.5_f32),
            badge_g,
            badge_ink,
        );
        meta_x = badge_rect.right() + 7.0_f32;
    }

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

    let divider_y = r.bottom() - 42.0_f32;

    // Row 2: Workspace title with middle-elision for long folder slugs so duplicate prefixes stay distinct.
    let title_y = r.top() + 38.0_f32;
    let title_galley = fit_title_label(ui_ref, name, inner_w, 21.5_f32, p.text);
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

    // Optional Row 3b: Crisp upright 1-line active brief preview when a studio has issued work.
    if let Some(brief) = entry.active_brief.as_deref() {
        let brief_y = content_bottom + 5.0_f32;
        if brief_y + 16.0_f32 < divider_y - 22.0_f32 {
            let brief_galley = galley(
                RichText::new(brief).size(12.5_f32).color(p.muted),
                inner_w,
            );
            content_bottom = brief_y + brief_galley.size().y;
            body_clip.galley(Pos2::new(inner_left, brief_y), brief_galley, p.muted);
        }
    }

    // Row 4: Merged single-LayoutJob telemetry strip (1 galley instead of 5 per card).
    let telemetry_cy = ((content_bottom + divider_y) * 0.5_f32)
        .max(content_bottom + 10.0_f32)
        .min(divider_y - 11.0_f32);
    let mut row4_job = egui::text::LayoutJob::default();
    row4_job.wrap = egui::text::TextWrapping::truncate_at_width(inner_w);
    let append_metric =
        |job: &mut egui::text::LayoutJob, idx: usize, label: &str, hue: Color32, is_active: bool| {
            if idx > 0 {
                job.append(
                    "  ·  ",
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::proportional(11.0_f32),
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
                "• ",
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::proportional(11.5_f32),
                    color: dot_col,
                    ..Default::default()
                },
            );
            job.append(
                label,
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::monospace(11.0_f32),
                    color: text_col,
                    ..Default::default()
                },
            );
        };
    if entry.editable {
        let p_n = entry.people.len();
        let p_lbl = format!("{p_n} {}", if p_n == 1 { "persona" } else { "personas" });
        append_metric(&mut row4_job, 0, &p_lbl, accent, p_n > 0);
        let w_lbl = if entry.open_works > 0 {
            format!("{} open", entry.open_works)
        } else {
            let w_n = entry.tasks;
            format!("{w_n} {}", if w_n == 1 { "work" } else { "works" })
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
            "{d_n} {}",
            if d_n == 1 { "delivery" } else { "deliveries" }
        );
        append_metric(&mut row4_job, 2, &d_lbl, p.green, d_n > 0);
    } else {
        append_metric(&mut row4_job, 0, "Read-only archive", accent, true);
    }
    let row4_galley = painter.layout_job(row4_job);
    body_clip.galley(
        Pos2::new(inner_left, telemetry_cy - row4_galley.size().y * 0.5_f32),
        row4_galley,
        p.muted,
    );

    // Crisp hairline divider above the color-tinted persona identity footer.
    if r.width() > pad_x * 2.0_f32 {
        painter.hline(
            r.shrink2(egui::vec2(pad_x, 0.0_f32)).x_range(),
            divider_y,
            Stroke::new(1.0_f32, p.hairline),
        );
    }

    // Row 5: Color-tinted bordered persona identity pills (20px crystal + 12pt calibrated chip_ink).
    let chip_cy = r.bottom() - 21.0_f32;
    let chip_h = 26.0_f32;
    let crystal_d = 20.0_f32;
    if entry.people.is_empty() {
        let empty_label = if entry.editable {
            "Ready for personas"
        } else {
            "Historical session record"
        };
        let empty_galley = galley(
            RichText::new(empty_label).size(12.0_f32).color(p.muted),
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
            if shown > 0 && avail_for_chip < 68.0_f32 {
                break;
            }
            let color = neural::persona_color(&person.id);
            let chip_tint = if dark { color } else { p.ink(color) };
            let chip_fill = p
                .panel
                .lerp_to_gamma(chip_tint, if dark { 0.17_f32 } else { 0.085_f32 });
            let chip_ink = p.ink_on(color, chip_fill);
            let max_text_w = if remaining_after == 0 {
                (avail_for_chip - 36.0_f32).max(1.0_f32)
            } else if shown == 0 {
                let fair_cap = ((inner_w - 48.0_f32) * 0.50_f32).clamp(90.0_f32, 160.0_f32);
                (avail_for_chip - 36.0_f32).clamp(1.0_f32, fair_cap)
            } else {
                let fair_cap = ((inner_w - 48.0_f32) * 0.42_f32).clamp(80.0_f32, 134.0_f32);
                (avail_for_chip - 36.0_f32).clamp(1.0_f32, fair_cap)
            };
            let label_galley = galley(
                design::medium(person.label.as_str(), 12.0_f32).color(chip_ink),
                max_text_w,
            );
            let chip_w = (36.0_f32 + label_galley.size().x).min((max_right - x).max(1.0_f32));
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
                chip_ink.gamma_multiply(0.42_f32)
            };
            painter.rect(
                chip_rect,
                7,
                chip_fill,
                Stroke::new(1.0_f32, chip_border),
                egui::StrokeKind::Inside,
            );
            let mark = Rect::from_center_size(
                Pos2::new(chip_rect.left() + 13.0_f32, chip_cy),
                Vec2::splat(crystal_d),
            );
            let mut spec = design::PersonaSigilSpec::seeded(&person.id);
            spec.epoch = person.epoch;
            design::persona_sigil(ui_ref, mark, &person.label, color, &spec);
            let label_h = label_galley.size().y;
            let chip_clip = painter.with_clip_rect(
                painter
                    .clip_rect()
                    .intersect(chip_rect.shrink2(egui::vec2(2.0_f32, 0.0_f32))),
            );
            chip_clip.galley(
                Pos2::new(chip_rect.left() + 27.0_f32, chip_cy - label_h * 0.5_f32),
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
            painter.rect(
                more_rect,
                7,
                p.header,
                Stroke::new(1.0_f32, p.border),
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

    let kind = if entry.editable {
        "Studio"
    } else {
        "Archive"
    };
    let response = response
        .on_hover_ui(|ui| {
            let tip_p = theme::palette(ui);
            ui.set_max_width(390.0_f32);
            ui.spacing_mut().item_spacing.y = 5.0_f32;
            ui.horizontal_wrapped(|ui| {
                ui.label(design::semibold(name, 14.5_f32).color(tip_p.text));
                ui.label(
                    RichText::new(format!("·  {kind}"))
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
            if entry.editable {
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
            }
            if !entry.people.is_empty() {
                let roster = entry
                    .people
                    .iter()
                    .map(|person| {
                        let mut s = person.label.clone();
                        if person.epoch > 1 && person.accepted_turns > 0 {
                            s.push_str(&format!(" (e{}, {}t)", person.epoch, person.accepted_turns));
                        } else if person.epoch > 1 {
                            s.push_str(&format!(" (e{})", person.epoch));
                        } else if person.accepted_turns > 0 {
                            s.push_str(&format!(" ({}t)", person.accepted_turns));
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
        if entry.editable
            && !entry.people.is_empty()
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
        Stroke::new(1.0_f32, p.border.lerp_to_gamma(p.muted, 0.25_f32))
    }
}

fn top_bar_action(label: &str, p: theme::Palette, dark: bool) -> egui::Button<'_> {
    egui::Button::new(design::medium(label, 12.5_f32).color(p.text))
        .fill(p.field)
        .stroke(top_bar_button_stroke(p, dark))
        .corner_radius(7)
        .min_size(egui::vec2(0.0_f32, 24.0_f32))
        .wrap_mode(egui::TextWrapMode::Extend)
}
