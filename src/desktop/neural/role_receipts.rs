//! On-demand, pinned reading of a named human's role as supplied to personas.
use super::*;
use std::path::Path;

const PAGE: usize = 6;
pub(super) struct Window {
    role: String,
    cursors: Vec<i64>,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,
}

impl Window {
    fn read(&mut self, ctx: &egui::Context, root: &Path) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.result = None;
        let (ctx, root, role, before) = (
            ctx.clone(),
            root.to_owned(),
            self.role.clone(),
            self.cursors.last().copied(),
        );
        std::thread::spawn(move || {
            let r = data::open(&root)
                .and_then(|db| ai_personas::neural::task_roles::received(&db, &role, before, PAGE));
            let _ = tx.send(r.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }
    fn draw(&mut self, ui: &mut Ui, app: &mut App) -> bool {
        if let Some(rx) = &self.pending {
            self.result = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("The role receipt reader stopped.".into()))
                }
            };
            if self.result.is_some() {
                self.pending = None;
            }
        }
        let Some(result) = &self.result else {
            design::state_card(
                ui,
                design::StateKind::Loading,
                "Loading role receipts…",
                "Checking accepted persona inputs that received this role declaration.",
                |_| {},
            );
            return false;
        };
        let r = match result {
            Ok(r) => r,
            Err(error) => {
                let mut retry = false;
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Could not load role receipts",
                    error.as_str(),
                    |ui| {
                        if theme::tinted_btn(ui, "Try again", theme::ACCENT).clicked() {
                            retry = true;
                        }
                    },
                );
                if retry {
                    self.read(ui.ctx(), &app.root);
                }
                return false;
            }
        };
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let role = &r["role"];
        let work = s(r, "work");
        let mut selected = None;
        let is_owner = role["role"] == "owner";
        let (role_label, role_color) = if is_owner {
            ("Task owner", TEAL)
        } else {
            ("Contributor", theme::BLUE)
        };
        let summary_card = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(14, 11))
            .shadow(p.shadow())
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let paint_role_identity = |ui: &mut Ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 4.0_f32);
                        let (crest_rect, _) = ui.allocate_exact_size(
                            egui::Vec2::splat(26.0_f32),
                            egui::Sense::hover(),
                        );
                        responsibilities::paint_human_crest(ui, crest_rect, role_color, true);
                        ui.add(
                            egui::Label::new(design::safe_display_serif(
                                s(role, "operator"),
                                20.0_f32,
                                p.text,
                            ))
                            .wrap(),
                        );
                        design::pill_tag(ui, role_label, role_color, false, true);
                    });
                };
                if ui.available_width() >= 480.0_f32 {
                    egui::Sides::new()
                        .height(28.0_f32)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.with_layout(
                                    egui::Layout::top_down(egui::Align::Min),
                                    paint_role_identity,
                                );
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if ui
                                    .small_button("Brief at declaration ↗")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(s(role, "brief"))
                                    .clicked()
                                {
                                    selected = Some(s(role, "brief").into());
                                }
                                if ui
                                    .small_button("Role declaration ↗")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(s(r, "declaration"))
                                    .clicked()
                                {
                                    selected = Some(s(r, "declaration").into());
                                }
                            },
                        );
                } else {
                    paint_role_identity(ui);
                    ui.add_space(5.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        if ui
                            .small_button("Role declaration ↗")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(s(r, "declaration"))
                            .clicked()
                        {
                            selected = Some(s(r, "declaration").into());
                        }
                        if ui
                            .small_button("Brief at declaration ↗")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(s(role, "brief"))
                            .clicked()
                        {
                            selected = Some(s(role, "brief").into());
                        }
                    });
                }
                let note = s(role, "note").trim();
                if !note.is_empty() {
                    ui.add_space(6.0_f32);
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::NONE)
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            document::message_markdown(ui, note);
                        });
                }
                let need = r["original_need"].as_str().unwrap_or(work);
                if !need.is_empty() {
                    ui.add_space(5.0_f32);
                    ui.label(
                        RichText::new(document::excerpt(need, 96))
                            .size(12.0_f32)
                            .color(p.muted),
                    )
                    .on_hover_text(need);
                }
            });
        design::specimen_card_chrome(
            ui.painter(),
            summary_card.response.rect,
            8.0_f32,
            Some(role_color),
            p,
            dark,
        );
        ui.add_space(12.0_f32);
        let items = r["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        let verified = items.iter().filter(|v| v["kind"] == "supplied").count();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                design::pill_tag(
                    ui,
                    &format!("{verified} verified on this page"),
                    if verified > 0 { TEAL } else { p.muted },
                    true,
                    verified > 0,
                );
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(design::caption("Accepted decisions", p.muted));
                });
            });
        });
        ui.add_space(3.0_f32);
        design::divider_h(ui);
        ui.add_space(4.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "A receipt means the exact role was supplied, not that the persona agreed or the human did the work.",
                )
                .size(12.0_f32)
                .color(p.muted),
            )
            .wrap(),
        );
        ui.add_space(8.0_f32);
        if items.is_empty() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No matching accepted inputs on this page",
                "A name in a message or an invitation alone does not count.",
                |_| {},
            );
        }
        let work_filter = (!work.is_empty()).then_some(work);
        for (i, row) in items.iter().enumerate() {
            ui.push_id(i, |ui| {
                if row["kind"] == "unavailable" {
                    let fill = p.wash(theme::ACCENT);
                    let warn_ink = p.ink_on(theme::ACCENT, fill);
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(0.9_f32, p.border_for(theme::ACCENT)))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(11, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                theme::glyph(ui, Icon::Alert, warn_ink);
                                ui.label(
                                    design::semibold(
                                        "Input unavailable · not counted as received",
                                        12.5_f32,
                                    )
                                    .color(warn_ink),
                                );
                            });
                            let reason = s(row, "reason");
                            if !reason.is_empty() {
                                ui.add_space(2.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(reason)
                                            .size(12.0_f32)
                                            .color(p.ink_on(p.text, fill)),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                } else {
                    let actor = s(row, "persona");
                    let display_name = row["label_at_decision"]
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .unwrap_or(actor);
                    let (status_label, status_tone, status_dot) = match row["continuation"].as_str()
                    {
                        Some("stop") => ("Chose to stop", p.muted, false),
                        Some("wait") => ("Chose to wait", TEAL, true),
                        _ => ("Supplied", theme::GREEN, true),
                    };
                    let brief_changed = row["brief"] != role["brief"];
                    let row_card = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(11, 8))
                        .shadow(p.shadow())
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            let paint_left = |ui: &mut Ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 3.0_f32);
                                    let (sig_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(24.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    app.paint_persona_sigil(ui, sig_rect, actor, work_filter);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing =
                                                egui::vec2(6.0_f32, 2.0_f32);
                                            ui.label(
                                                design::semibold(display_name, 13.5_f32)
                                                    .color(p.ink_on(persona_color(actor), p.panel)),
                                            )
                                            .on_hover_text(actor);
                                            design::pill_tag(
                                                ui,
                                                status_label,
                                                status_tone,
                                                false,
                                                status_dot,
                                            );
                                        });
                                        let accepted_utc = s(row, "accepted_utc");
                                        if !accepted_utc.is_empty() {
                                            ui.label(
                                                RichText::new(accepted_utc)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                    });
                                });
                            };
                            if ui.available_width() >= 470.0_f32 {
                                egui::Sides::new()
                                    .height(28.0_f32)
                                    .shrink_left()
                                    .spacing(8.0_f32)
                                    .show(
                                        ui,
                                        |ui| {
                                            ui.with_layout(
                                                egui::Layout::top_down(egui::Align::Min),
                                                paint_left,
                                            );
                                        },
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            if brief_changed
                                                && action_chip(
                                                    ui,
                                                    "Changed brief ↗",
                                                    Some(theme::ACCENT),
                                                    s(row, "brief"),
                                                )
                                            {
                                                selected = Some(s(row, "brief").into());
                                            }
                                            if action_chip(
                                                ui,
                                                "Decision ↗",
                                                None,
                                                s(row, "decision"),
                                            ) {
                                                selected = Some(s(row, "decision").into());
                                            }
                                            if action_chip(
                                                ui,
                                                "Supplied input ↗",
                                                None,
                                                s(row, "input"),
                                            ) {
                                                selected = Some(s(row, "input").into());
                                            }
                                        },
                                    );
                            } else {
                                paint_left(ui);
                                ui.add_space(5.0_f32);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                                    if action_chip(ui, "Supplied input ↗", None, s(row, "input")) {
                                        selected = Some(s(row, "input").into());
                                    }
                                    if action_chip(ui, "Decision ↗", None, s(row, "decision")) {
                                        selected = Some(s(row, "decision").into());
                                    }
                                    if brief_changed
                                        && action_chip(
                                            ui,
                                            "Changed brief ↗",
                                            Some(theme::ACCENT),
                                            s(row, "brief"),
                                        )
                                    {
                                        selected = Some(s(row, "brief").into());
                                    }
                                });
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        row_card.response.rect,
                        7.0_f32,
                        None,
                        p,
                        dark,
                    );
                }
            });
            ui.add_space(6.0_f32);
        }
        let mut read = false;
        ui.add_space(4.0_f32);
        design::divider_h(ui);
        ui.add_space(7.0_f32);
        let page_num = self.cursors.len() + 1;
        let has_prev = !self.cursors.is_empty();
        let next_before = r["next_before"].as_i64();
        let has_next = next_before.is_some();
        let range_text = format!("Page {page_num} · newest first");
        let mut prev_clicked = false;
        let mut next_clicked = false;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::ghost_btn(ui, "Refresh").clicked() {
                    self.cursors.clear();
                    read = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let (prev, next) =
                        design::editorial_pager(ui, &range_text, has_prev, has_next);
                    prev_clicked = prev;
                    next_clicked = next;
                });
            });
        });
        if prev_clicked {
            self.cursors.pop();
            read = true;
        } else if next_clicked {
            if let Some(before) = next_before {
                self.cursors.push(before);
                read = true;
            }
        }
        if let Some(reference) = selected {
            app.select_activity(work);
            app.open_choice_or_record(ui.ctx(), reference);
            return true;
        }
        if read {
            self.read(ui.ctx(), &app.root);
        }
        false
    }
}

fn action_chip(ui: &mut Ui, label: &str, tone: Option<Color32>, hover: &str) -> bool {
    let p = theme::palette(ui);
    let btn = if let Some(col) = tone {
        let fill = p.wash(col);
        let ink = p.ink_on(col, fill);
        egui::Button::new(design::medium(label, 11.5_f32).color(ink))
            .small()
            .fill(fill)
            .stroke(Stroke::new(0.75_f32, p.border_for(col)))
            .corner_radius(5)
            .wrap_mode(egui::TextWrapMode::Extend)
    } else {
        egui::Button::new(design::medium(label, 11.5_f32).color(p.text))
            .small()
            .fill(p.field)
            .stroke(Stroke::new(0.8_f32, p.border))
            .corner_radius(5)
            .wrap_mode(egui::TextWrapMode::Extend)
    };
    let mut resp = ui
        .add(btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if !hover.is_empty() {
        resp = resp.on_hover_text(hover);
    }
    resp.clicked()
}

impl App {
    pub(super) fn open_role_receipts(&mut self, ctx: &egui::Context, role: String) {
        let mut w = Window {
            role,
            cursors: vec![],
            pending: None,
            result: None,
        };
        w.read(ctx, &self.root);
        self.role_receipts = Some(w);
    }
    pub(super) fn role_receipts_window(&mut self, ctx: &egui::Context) {
        let Some(mut w) = self.role_receipts.take() else {
            return;
        };
        let mut open = true;
        let allow_dismiss = !self.workspace_find.open;
        let spec = design::ModalSheetSpec::new("task-role-receipts", "Who received this role?")
            .subtitle("Responsibility board · Role receipts")
            .chrome(design::ModalChrome::None)
            .default_size(egui::vec2(680.0_f32, 500.0_f32))
            .min_size(egui::vec2(320.0_f32, 220.0_f32))
            .close_on_scrim(allow_dismiss)
            .close_on_escape(allow_dismiss)
            .show_esc_hint(true);
        let jumped = design::modal_sheet(ctx, &mut open, spec, |ui| {
            let scroll_id = egui::Id::new(("role-receipts-body", &w.role));
            egui::ScrollArea::vertical()
                .id_salt(scroll_id)
                .auto_shrink([false, false])
                .show(ui, |ui| w.draw(ui, self))
                .inner
        })
        .unwrap_or(false);
        if open && !jumped {
            self.role_receipts = Some(w);
        } else {
            ctx.request_repaint();
        }
    }
}
