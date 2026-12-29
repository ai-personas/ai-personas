use super::*;
mod returns;
use ai_personas::neural::character_paths::{inspect, Query};
use std::{
    path::Path,
    sync::{
        mpsc::{Receiver, TryRecvError},
        OnceLock,
    },
};

fn standard_contract() -> &'static FeatureContract {
    static CONTRACT: OnceLock<FeatureContract> = OnceLock::new();
    CONTRACT.get_or_init(FeatureContract::standard)
}

type PendingPathsResult = Receiver<Result<(Value, Option<String>), String>>;

#[derive(Default)]
pub(super) struct Window {
    query: Option<Query>,
    owner: String,
    accepted: String,
    pending: Option<PendingPathsResult>,
    result: Option<Result<Value, String>>,
}

fn strongest_axis(report: &Value, contract: &FeatureContract) -> Option<String> {
    if let Some(changes) = report["alternate"]["changed_outputs"]
        .as_array()
        .filter(|v| !v.is_empty())
    {
        if let Some(best) = changes.iter().max_by(|a, b| {
            let rev_a = a["supplied"].as_f64().unwrap_or(0.0_f64)
                * a["alternate"].as_f64().unwrap_or(0.0_f64)
                < 0.0_f64;
            let rev_b = b["supplied"].as_f64().unwrap_or(0.0_f64)
                * b["alternate"].as_f64().unwrap_or(0.0_f64)
                < 0.0_f64;
            rev_a.cmp(&rev_b).then_with(|| {
                a["delta"]
                    .as_f64()
                    .unwrap_or(0.0_f64)
                    .abs()
                    .total_cmp(&b["delta"].as_f64().unwrap_or(0.0_f64).abs())
            })
        }) {
            if let Some(axis) = best["axis"].as_str() {
                return Some(axis.to_owned());
            }
        }
    }
    let outputs = report["supplied"]["paths"]["outputs"].as_object()?;
    contract
        .outputs
        .iter()
        .filter_map(|axis| {
            let val = outputs.get(&axis.id)?.as_f64()?.abs();
            val.is_finite().then_some((axis.id.as_str(), val))
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(id, _)| id.to_owned())
}

impl Window {
    pub(super) fn open(&mut self, ctx: &egui::Context, root: &Path, decision: &Value) {
        self.open_query(
            ctx,
            root,
            s(decision, "actor"),
            s(decision, "accepted_utc"),
            Query {
                decision: format!("experience:{}@1", s(decision, "invocation")),
                axis: None,
                hidden_unit: None,
                compare: None,
            },
        );
    }

    pub(super) fn open_query(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        owner: &str,
        accepted: &str,
        query: Query,
    ) {
        self.owner = owner.into();
        self.accepted = accepted.into();
        self.query = Some(query);
        self.load(ctx, root);
    }

    fn load(&mut self, ctx: &egui::Context, root: &Path) {
        let Some(query) = self.query.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.result = None;
        let (ctx, root, owner) = (ctx.clone(), root.to_owned(), self.owner.clone());
        std::thread::spawn(move || {
            let result = data::open(&root).and_then(|db| {
                let mut report = inspect(&db, Some(&owner), &query)?;
                let mut chosen_axis = query.axis.clone();
                if chosen_axis.is_none() {
                    let contract = standard_contract();
                    if let Some(best) = strongest_axis(&report, contract) {
                        let focused = Query {
                            axis: Some(best.clone()),
                            ..query.clone()
                        };
                        if let Ok(detailed) = inspect(&db, Some(&owner), &focused) {
                            report = detailed;
                            chosen_axis = Some(best);
                        }
                    }
                }
                Ok((report, chosen_axis))
            });
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        candidates: &[Value],
        status: &Value,
    ) -> Option<String> {
        let query = self.query.as_mut()?;
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok((report, chosen_axis))) => {
                    if query.axis.is_none() {
                        query.axis = chosen_axis;
                    }
                    self.result = Some(Ok(report));
                    self.pending = None;
                }
                Ok(Err(error)) => {
                    self.result = Some(Err(error));
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.result = Some(Err("The decision reader stopped.".into()));
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut visible = true;
        let popup_open_before = egui::Popup::is_any_open(ctx);
        let mut refresh = false;
        let mut open = None;
        let contract = standard_contract();
        let viewport = ctx.content_rect().shrink(14.0_f32);
        let bounds =
            (viewport.size() - egui::vec2(16.0_f32, 32.0_f32)).max(egui::vec2(1.0_f32, 1.0_f32));
        let compact = bounds.y < 400.0_f32 || bounds.x < 420.0_f32;
        let default_size = egui::vec2(980.0_f32, 620.0_f32).min(bounds);
        let dark = ctx.style().visuals.dark_mode;
        let pal = theme::Palette::new(dark);
        let modal_frame = egui::Frame::new()
            .fill(pal.canvas)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::ZERO)
            .shadow(pal.elevated_shadow());
        let scrim_id = egui::Id::new("decision-paths-scrim");
        let win_id = egui::Id::new("decision-paths");
        let scrim_layer = egui::LayerId::new(egui::Order::Foreground, scrim_id);
        let win_layer = egui::LayerId::new(egui::Order::Foreground, win_id);
        let scrim_resp = design::backdrop_scrim(ctx, scrim_id, egui::Order::Foreground);
        ctx.set_sublayer(scrim_layer, win_layer);
        let win_resp = egui::Window::new("Decision paths")
            .id(win_id)
            .order(egui::Order::Foreground)
            .movable(true)
            .title_bar(false)
            .frame(modal_frame)
            .default_pos(viewport.center() - default_size * 0.5_f32)
            .constrain_to(viewport)
            .min_size(egui::vec2(1.0_f32, 1.0_f32))
            .max_size(bounds)
            .default_size(default_size)
            .vscroll(compact)
            .resizable(true)
            .show(ctx, |ui| {
                if compact {
                    ui.set_max_width(ui.available_width().min(bounds.x));
                }
                let p = theme::palette(ui);
                let width = ui.available_width();
                let owner_color = persona_color(&self.owner);
                let owner_ink = p.ink(owner_color);
                let name = self
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|r| r["owner_label"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| persona_label(status, &self.owner));
                let epoch = self
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|r| r["epoch"].as_u64());
                let basis_raw = self
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|r| s(r, "basis"))
                    .filter(|b| !b.is_empty());

                let draw_identity = |ui: &mut Ui| {
                    // Subtle 2×3 grip-dot drag affordance on the leading edge of the header
                    let (grip_rect, _) =
                        ui.allocate_exact_size(egui::vec2(8.0_f32, 16.0_f32), egui::Sense::hover());
                    let grip_col = p.muted.gamma_multiply(0.55_f32);
                    for col_i in 0..2 {
                        for row_i in 0..3 {
                            let gx = grip_rect.left() + 2.0_f32 + (col_i as f32) * 3.5_f32;
                            let gy = grip_rect.top() + 3.0_f32 + (row_i as f32) * 4.5_f32;
                            ui.painter().circle_filled(egui::pos2(gx, gy), 1.05_f32, grip_col);
                        }
                    }
                    let (sig_rect, _) =
                        ui.allocate_exact_size(egui::vec2(24.0_f32, 24.0_f32), egui::Sense::hover());
                    let mut spec = design::PersonaSigilSpec::seeded(&self.owner);
                    spec.epoch = epoch.unwrap_or(0);
                    design::persona_sigil(ui, sig_rect, name, owner_color, &spec);
                    theme::badge(ui, "Decision paths", TEAL);
                    ui.add(
                        egui::Label::new(design::semibold(name, 15.0_f32).color(owner_ink))
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    )
                    .on_hover_text(&self.owner);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.accepted)
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                    );
                    if let Some(basis) = basis_raw {
                        let basis_tone = if basis == "contextual" {
                            TEAL
                        } else if basis == "baseline" {
                            p.accent
                        } else {
                            p.muted
                        };
                        theme::badge(ui, &title(basis), basis_tone);
                    }
                    if let Some(ep) = epoch {
                        theme::badge(ui, &format!("Epoch {ep}"), owner_color);
                    }
                };

                let draw_close_btn = |ui: &mut Ui, visible: &mut bool| -> egui::Response {
                    let close_btn = egui::Button::new(
                        design::semibold("×", 15.0_f32).color(p.text),
                    )
                    .small()
                    .fill(p.field)
                    .stroke(Stroke::new(0.85_f32, p.border));
                    let resp = ui
                        .add(close_btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Close Decision paths (Esc)");
                    if resp.clicked() {
                        *visible = false;
                    }
                    resp
                };

                let draw_compare_combo =
                    |ui: &mut Ui, combo_w: f32, query: &mut Query, refresh: &mut bool| -> egui::Response {
                        let choices = candidates
                            .iter()
                            .filter(|c| c["body"]["owner"] == self.owner);
                        let caption = |c: &Value| {
                            let intent = s(&c["body"], "intent");
                            format!(
                                "{} · {}",
                                excerpt(intent, 26),
                                s(&c["body"], "model")
                                    .chars()
                                    .take(8)
                                    .collect::<String>()
                            )
                        };
                        let comparison = query.compare.as_deref();
                        let selected = choices.clone().find(|c| {
                            comparison == Some(s(c, "reference"))
                                || comparison
                                    .and_then(|v| v.strip_prefix("object:"))
                                    .is_some_and(|v| c["body"]["model"] == v)
                        });
                        egui::ComboBox::from_id_salt("paths-package")
                            .width(combo_w)
                            .truncate()
                            .selected_text(if comparison == Some("previous-epoch") {
                                "Previous active epoch".into()
                            } else {
                                selected
                                    .map(&caption)
                                    .or_else(|| {
                                        query.compare.as_deref().map(|p| excerpt(p, 24))
                                    })
                                    .unwrap_or_else(|| "Compare another package…".into())
                            })
                            .show_ui(ui, |ui| {
                                *refresh |= ui
                                    .selectable_value(
                                        &mut query.compare,
                                        None,
                                        "Supplied package only",
                                    )
                                    .changed();
                                if epoch.is_some_and(|n| n > 1)
                                    || query.compare.as_deref() == Some("previous-epoch")
                                {
                                    *refresh |= ui
                                        .selectable_value(
                                            &mut query.compare,
                                            Some("previous-epoch".into()),
                                            "Previous active epoch",
                                        )
                                        .on_hover_text(
                                            "Use the package in effect immediately before this recorded epoch.",
                                        )
                                        .changed();
                                }
                                for c in choices {
                                    *refresh |= ui
                                        .selectable_value(
                                            &mut query.compare,
                                            Some(s(c, "reference").into()),
                                            caption(c),
                                        )
                                        .on_hover_text(s(&c["body"], "intent"))
                                        .changed();
                                }
                            })
                            .response
                    };

                // Flush edge-to-edge Studio sheet header bar matching stage.rs::tool_sheet
                let saved_spacing_y = ui.spacing().item_spacing.y;
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                let mut header_ctrl_hovered = false;
                let hdr_resp = egui::Frame::new()
                    .fill(p.header)
                    .corner_radius(egui::CornerRadius {
                        nw: 10,
                        ne: 10,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if width >= 880.0_f32 {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                draw_identity(ui);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        header_ctrl_hovered |=
                                            draw_close_btn(ui, &mut visible).hovered();
                                        header_ctrl_hovered |= draw_compare_combo(
                                            ui,
                                            width.min(220.0_f32),
                                            query,
                                            &mut refresh,
                                        )
                                        .hovered();
                                    },
                                );
                            });
                        } else {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 5.0_f32;
                                egui::Sides::new()
                                    .height(28.0_f32)
                                    .shrink_left()
                                    .spacing(8.0_f32)
                                    .show(
                                        ui,
                                        |ui| {
                                            ui.with_layout(
                                                egui::Layout::left_to_right(egui::Align::Center)
                                                    .with_main_wrap(true),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(7.0_f32, 4.0_f32);
                                                    draw_identity(ui);
                                                },
                                            );
                                        },
                                        |ui| {
                                            header_ctrl_hovered |=
                                                draw_close_btn(ui, &mut visible).hovered();
                                        },
                                    );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new("Compare:")
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        )
                                        .selectable(false),
                                    );
                                    let combo_w =
                                        (ui.available_width() - 8.0_f32).clamp(140.0_f32, 260.0_f32);
                                    header_ctrl_hovered |=
                                        draw_compare_combo(ui, combo_w, query, &mut refresh)
                                            .hovered();
                                });
                            });
                        }
                    })
                    .response;
                let hr = hdr_resp.rect;
                ui.painter().line_segment(
                    [
                        egui::pos2(hr.left(), hr.bottom()),
                        egui::pos2(hr.right(), hr.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.border),
                );
                let move_id = win_id.with("move");
                if ctx.is_being_dragged(move_id) {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if !header_ctrl_hovered
                    && ui.rect_contains_pointer(hr)
                    && !ctx.is_using_pointer()
                {
                    ctx.set_cursor_icon(egui::CursorIcon::Grab);
                }
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = saved_spacing_y;
                        ui.set_min_width(ui.available_width());
                        match &self.result {
                    None => {
                        ui.horizontal(|ui| {
                            design::inline_calm_spinner(ui, 15.0_f32, p.accent);
                            ui.label("Verifying the recorded input…");
                        });
                    }
                    Some(Err(error)) => {
                        ui.label(
                            design::semibold("Cannot verify this decision", 14.5_f32).color(p.text),
                        );
                        ui.colored_label(p.ink(theme::ACCENT), error);
                        refresh |= ui.button("Retry").clicked();
                    }
                    Some(Ok(report)) => {
                        let supplied = &report["supplied"]["paths"];
                        let alternate = &report["alternate"]["paths"];
                        if !alternate.is_null() {
                            ui.horizontal_wrapped(|ui| {
                                let prior = &report["alternate"]["previous"];
                                if let (Some(epoch), Some(change)) =
                                    (prior["epoch"].as_u64(), prior["change"].as_str())
                                {
                                    ui.label(
                                        design::semibold(
                                            format!("Compared with epoch {epoch}"),
                                            14.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    if ui.link("Open switch record").clicked() {
                                        open = Some(change.into());
                                    }
                                }
                                let count = report["alternate"]["changed_outputs"]
                                    .as_array()
                                    .map_or(0, Vec::len);
                                let verb = if count == 1 { "changes" } else { "change" };
                                ui.small(format!(
                                    "{count} of {} inclinations {verb} on this recorded appraisal.",
                                    contract.outputs.len()
                                ));
                            });
                        }
                        let decision = query.decision.clone();
                        let wide = !compact && ui.available_width() >= 680.0_f32;
                        if wide {
                            let avail_h = ui.available_height().max(320.0_f32);
                            let left_w = if alternate.is_null() {
                                280.0_f32
                            } else {
                                312.0_f32
                            };
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 12.0_f32;
                                ui.allocate_ui_with_layout(
                                    egui::vec2(left_w, avail_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_min_width(left_w);
                                        egui::ScrollArea::vertical()
                                            .id_salt(("paths-left", &decision))
                                            .max_height(avail_h)
                                            .show(ui, |ui| {
                                                render_inclination_list(
                                                    ui,
                                                    contract,
                                                    supplied,
                                                    alternate,
                                                    query,
                                                    &mut refresh,
                                                );
                                            });
                                    },
                                );
                                ui.separator();
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width().max(260.0_f32), avail_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt(("paths-right", &decision))
                                            .max_height(avail_h)
                                            .show(ui, |ui| {
                                                render_path_detail(
                                                    ui,
                                                    contract,
                                                    report,
                                                    supplied,
                                                    alternate,
                                                    status,
                                                    &decision,
                                                    query,
                                                    &mut refresh,
                                                    &mut open,
                                                );
                                            });
                                    },
                                );
                            });
                        } else if compact {
                            render_inclination_list(
                                ui,
                                contract,
                                supplied,
                                alternate,
                                query,
                                &mut refresh,
                            );
                            ui.separator();
                            render_path_detail(
                                ui,
                                contract,
                                report,
                                supplied,
                                alternate,
                                status,
                                &decision,
                                query,
                                &mut refresh,
                                &mut open,
                            );
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt(("paths-body", &decision))
                                .show(ui, |ui| {
                                    render_inclination_list(
                                        ui,
                                        contract,
                                        supplied,
                                        alternate,
                                        query,
                                        &mut refresh,
                                    );
                                    ui.separator();
                                    render_path_detail(
                                        ui,
                                        contract,
                                        report,
                                        supplied,
                                        alternate,
                                        status,
                                        &decision,
                                        query,
                                        &mut refresh,
                                        &mut open,
                                    );
                                });
                        }
                    }
                }
                    });
            });
        let win_rect = win_resp.as_ref().map(|r| r.response.rect);
        let scrim_dismiss = scrim_resp.clicked()
            && win_rect.is_none_or(|rect| {
                ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !rect.contains(pos))
            });
        if visible
            && !popup_open_before
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none())
            && (scrim_dismiss
                || (!ctx.wants_keyboard_input()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))))
        {
            visible = false;
        }
        if !visible || open.is_some() {
            self.query = None;
            self.pending = None;
            self.result = None;
        } else if refresh {
            self.load(ctx, root);
        }
        open
    }
}

fn render_inclination_list(
    ui: &mut Ui,
    contract: &FeatureContract,
    supplied: &Value,
    alternate: &Value,
    query: &mut Query,
    refresh: &mut bool,
) {
    let p = theme::palette(ui);
    ui.horizontal(|ui| {
        eyebrow(ui, "12 inclinations");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new("Click to trace").size(10.5_f32).color(p.muted));
        });
    });
    ui.add_space(4.0_f32);
    for axis in &contract.outputs {
        let is_sel = query.axis.as_deref() == Some(axis.id.as_str());
        let value = supplied["outputs"][&axis.id].as_f64().unwrap_or_default();
        let other = (!alternate.is_null())
            .then(|| alternate["outputs"][&axis.id].as_f64().unwrap_or_default());
        let val_ink = if value >= 0.0_f64 {
            p.ink(TEAL)
        } else {
            p.ink(theme::ACCENT)
        };
        let row_frame = egui::Frame::new()
            .fill(if is_sel {
                p.selection
            } else {
                Color32::TRANSPARENT
            })
            .stroke(if is_sel {
                Stroke::new(1.0_f32, val_ink.gamma_multiply(0.55_f32))
            } else {
                Stroke::NONE
            })
            .corner_radius(5)
            .inner_margin(egui::Margin::symmetric(6, 3));
        let frame_resp = row_frame
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let name_lbl = egui::Label::new(
                        design::semibold(title(&axis.id), 12.5_f32)
                            .color(if is_sel { p.text } else { p.muted }),
                    )
                    .selectable(false)
                    .truncate();
                    ui.add_sized([92.0_f32, 18.0_f32], name_lbl);
                    ui.label(
                        design::mono_bold(format!("{value:+.3}"), 11.5_f32).color(val_ink),
                    );
                    inclination_bar_compared(ui, value, other);
                    if let Some(other_val) = other {
                        if value * other_val < 0.0_f64 {
                            reversal_pill(ui, value, other_val);
                        }
                    }
                });
            })
            .response;
        let click_resp = ui
            .interact(
                frame_resp.rect,
                ui.id().with(("path-axis-row", &axis.id)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!(
                "{} ({value:+.4})\n{}\nClick to inspect exact synaptic pathway",
                title(&axis.id),
                axis.meaning
            ));
        if click_resp.clicked() && !is_sel {
            query.axis = Some(axis.id.clone());
            query.hidden_unit = None;
            *refresh = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_path_detail(
    ui: &mut Ui,
    contract: &FeatureContract,
    report: &Value,
    supplied: &Value,
    alternate: &Value,
    status: &Value,
    decision: &str,
    query: &mut Query,
    refresh: &mut bool,
    open: &mut Option<String>,
) {
    let p = theme::palette(ui);
    if let Some(axis_owned) = query.axis.clone() {
        let axis_id = axis_owned.as_str();
        if supplied["selected"].is_object() {
            ui.horizontal_wrapped(|ui| {
                ui.label(design::semibold(title(axis_id), 16.0_f32).color(p.text));
                if let Some(axis_meta) = contract.outputs.iter().find(|a| a.id == axis_id) {
                    ui.small(&axis_meta.meaning);
                }
            });
            let units = supplied["hidden_units"]
                .as_u64()
                .unwrap_or(0)
                .max(alternate["hidden_units"].as_u64().unwrap_or(0));
            if units > 0 {
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    ui.label(
                        RichText::new("Hidden unit:")
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    let total_units = units as usize;
                    let pill_count = total_units.min(12);
                    let unit_labels: Vec<String> =
                        (0..pill_count).map(|i| format!("h{}", i + 1)).collect();
                    let mut tab_items: Vec<(Option<usize>, &str, Option<usize>)> =
                        Vec::with_capacity(pill_count + 1);
                    tab_items.push((None, "All", None));
                    for (i, lbl) in unit_labels.iter().enumerate() {
                        tab_items.push((Some(i), lbl.as_str(), None));
                    }
                    if design::segmented_tabs(
                        ui,
                        ("paths-hidden-units", axis_id),
                        &mut query.hidden_unit,
                        &tab_items,
                        Some(PURPLE),
                    ) {
                        *refresh = true;
                    }
                    if total_units > pill_count {
                        let overflow_text = query
                            .hidden_unit
                            .filter(|&u| u >= pill_count)
                            .map(|u| format!("h{}", u + 1))
                            .unwrap_or_else(|| format!("h{}…h{total_units}", pill_count + 1));
                        egui::ComboBox::from_id_salt(("paths-hidden-overflow", axis_id))
                            .width(86.0_f32)
                            .selected_text(overflow_text)
                            .show_ui(ui, |ui| {
                                for idx in pill_count..total_units {
                                    *refresh |= ui
                                        .selectable_value(
                                            &mut query.hidden_unit,
                                            Some(idx),
                                            format!("h{}", idx + 1),
                                        )
                                        .changed();
                                }
                            });
                    }
                });
            }
            ui.add_space(4.0_f32);
            path_card(
                ui,
                "Supplied to the decision",
                supplied,
                TEAL,
                query.hidden_unit,
            );
            if !alternate.is_null() && alternate["selected"].is_object() {
                path_card(
                    ui,
                    "Local comparison",
                    alternate,
                    PURPLE,
                    query.hidden_unit,
                );
            }
        }
    } else {
        ui.weak("Select an inclination on the left to inspect its exact Bias + Direct + Hidden pathway.");
    }
    let choice = &report["choice"];
    let judgment = s(&choice["judgment"], "reason");
    let caption = choice["reply"].as_str().unwrap_or(judgment);
    let label = if ui.available_width() < 520.0_f32 {
        "Recorded choice".into()
    } else {
        format!("Recorded choice · {}", document::excerpt(caption, 52))
    };
    egui::CollapsingHeader::new(label)
        .id_salt(("paths-choice", decision))
        .show(ui, |ui| {
            if let Some(reply) = choice["reply"].as_str() {
                document::message_markdown(ui, reply);
            }
            if !judgment.is_empty() {
                document::message_markdown(ui, judgment);
            }
            if let Some(w) = choice.get("work_choice") {
                let route = &w["independent"];
                let open_result = s(w, "open_result");
                if !open_result.trim().is_empty() {
                    ui.small(RichText::new("Still open").color(theme::palette(ui).muted));
                    document::message_markdown(ui, open_result);
                }
                ui.label(
                    design::semibold(
                        match s(route, "kind") {
                            "pursue" => "Independent step chosen",
                            "defer" => "Avenue deliberately deferred",
                            _ => "No useful independent step identified",
                        },
                        14.0_f32,
                    )
                    .color(theme::palette(ui).text),
                );
                for k in ["action", "reason"] {
                    if let Some(text) = route[k].as_str().filter(|t| !t.trim().is_empty()) {
                        document::message_markdown(ui, text);
                    }
                }
                ui.small(format!("Basis at this decision: {}", s(w, "basis")));
            }
            if ui.small_button("Open exact response").clicked() {
                *open = choice["response"].as_str().map(str::to_owned);
            }
        });
    for (field, received) in [("received_pause", true), ("requested_pause", false)] {
        if report[field].is_object() {
            ui.push_id((s(report, "decision"), field), |ui| {
                if let Some(source) = pause_card(ui, &report[field], received, status, refresh) {
                    *open = Some(source);
                }
            });
        }
    }
    if let Some(images) = report["ordered_image_inputs"].as_array() {
        ui.collapsing(
            format!("Image inputs to this choice · {}", images.len()),
            |ui| {
                ui.weak("In provider input order. Receiving an image does not establish what the persona inferred from it.");
                for (i, item) in images.iter().enumerate() {
                    let object = s(item, "object");
                    ui.push_id(i, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::semibold(
                                    format!("{} · {}", i + 1, s(item, "mime")),
                                    14.0_f32,
                                )
                                .color(theme::palette(ui).text),
                            );
                            let bytes_text = match item["bytes"].as_u64() {
                                Some(bytes) => counted(bytes, "byte", "bytes"),
                                None => format!("{} bytes", item["bytes"]),
                            };
                            ui.small(bytes_text);
                            if ui.link("Open image ↗").on_hover_text(object).clicked() {
                                *open = Some(object.into());
                            }
                            if ui.small_button("Copy address").clicked() {
                                ui.ctx().copy_text(object.into());
                            }
                        });
                        for (field, label) in [
                            (
                                "images_selected_for_next_choice",
                                "Named at this pause for the next choice",
                            ),
                            (
                                "images_from_pause",
                                "Received again from the earlier pause",
                            ),
                        ] {
                            for src in report[field]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|v| v["object"] == object)
                            {
                                ui.small(label).on_hover_text(s(src, "reference"));
                            }
                        }
                    });
                }
            },
        );
    }
    if let Some(ranges) = report["selected_text_for_next_choice"].as_array() {
        let unit = if ranges.len() == 1 { "range" } else { "ranges" };
        ui.collapsing(
            format!("Text behind the next appraisal · {} {unit}", ranges.len()),
            |ui| {
                ui.weak("The persona read this text before pausing and selected it again. A selection does not mean the next decision ran.");
                for item in ranges {
                    let reference = s(item, "reference");
                    let label = item["path"]
                        .as_str()
                        .map(|p| excerpt(p, 48))
                        .unwrap_or_else(|| {
                            format!(
                                "Retained text · {}",
                                excerpt(reference.trim_start_matches("object:"), 12)
                            )
                        });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::semibold(label, 14.0_f32).color(theme::palette(ui).text),
                        )
                        .on_hover_text(reference);
                        if ui
                            .small_button("Copy range")
                            .on_hover_text("Copy the exact file selection, not the whole file")
                            .clicked()
                        {
                            ui.ctx().copy_text(
                                serde_json::json!({
                                    "reference": reference,
                                    "start": item["range"][0],
                                    "end": item["range"][1]
                                })
                                .to_string(),
                            );
                        }
                    });
                    ui.small(format!(
                        "UTF-8 bytes [{}..{}) of {}",
                        item["range"][0], item["range"][1], item["resource_bytes"]
                    ))
                    .on_hover_text(format!("SHA-256 of this range: {}", s(item, "text_sha256")));
                }
            },
        );
    }
    ui.add_space(6.0_f32);
    ui.horizontal_wrapped(|ui| {
        for (key, label) in [
            ("character_use", "Character receipt"),
            ("evaluation", "Appraisal & evidence"),
            ("provider_receipt", "Provider receipt"),
        ] {
            if let Some(r) = report[key].as_str() {
                if ui.small_button(label).clicked() {
                    *open = Some(r.to_owned());
                }
            }
        }
    });
}

#[derive(Clone)]
struct CachedInlineDecomp {
    model_hash: u64,
    appraisal_hash: u64,
    axis_id: String,
    bias: f64,
    direct: f64,
    hidden: f64,
    pre: f64,
    out: f64,
    at_limit: bool,
    drivers: Vec<(String, f64)>,
}

fn hash_model_package(model: &ai_personas::persona_model::ModelPackage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    model.version.hash(&mut h);
    model.persona.hash(&mut h);
    model.contract.hash(&mut h);
    model.predecessor.hash(&mut h);
    model.hidden_units.hash(&mut h);
    model.parameters.len().hash(&mut h);
    for p in &model.parameters {
        (p.tensor as u8).hash(&mut h);
        p.row.hash(&mut h);
        p.column.hash(&mut h);
        p.value.to_bits().hash(&mut h);
    }
    h.finish()
}

fn hash_appraisal(appraisal: &ai_personas::persona_model::Appraisal) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    appraisal.features.len().hash(&mut h);
    for (k, feat) in &appraisal.features {
        k.hash(&mut h);
        feat.value.map(f64::to_bits).hash(&mut h);
    }
    h.finish()
}

fn compute_inline_decomp(
    model: &ai_personas::persona_model::ModelPackage,
    contract: &FeatureContract,
    appraisal: &ai_personas::persona_model::Appraisal,
    axis_id: &str,
    model_hash: u64,
    appraisal_hash: u64,
) -> Option<CachedInlineDecomp> {
    let eval = model.evaluate(contract, appraisal).ok()?;
    let row = contract.outputs.iter().position(|a| a.id == axis_id)?;
    let total = eval.outputs.get(axis_id)?;
    let bias = total.bias;
    let direct = total.direct;
    let hidden = total.interaction;
    let raw_pre = bias + direct + hidden;
    let pre = if raw_pre == 0.0_f64 { 0.0_f64 } else { raw_pre };
    let out = total.value;
    let at_limit = out.abs() == 1.0_f64;

    let mut drivers: Vec<(String, f64)> = Vec::new();
    for param in &model.parameters {
        if param.value == 0.0_f64 || param.row != row {
            continue;
        }
        match param.tensor {
            Tensor::Direct => {
                let in_idx = param.column / 2;
                let Some(in_axis) = contract.inputs.get(in_idx) else {
                    continue;
                };
                let is_known = param.column % 2 == 1;
                let feat_val = appraisal
                    .features
                    .get(&in_axis.id)
                    .and_then(|f| f.value)
                    .filter(|v| v.is_finite());
                let input_val = match (feat_val, is_known) {
                    (Some(_), true) => 1.0_f64,
                    (Some(v), false) => {
                        if v == 0.0_f64 {
                            0.0_f64
                        } else {
                            v
                        }
                    }
                    (None, _) => 0.0_f64,
                };
                let prod = param.value * input_val;
                if prod.abs() >= 1e-4_f64 {
                    let ch = if is_known { "known" } else { "val" };
                    drivers.push((format!("{} ({ch})", title(&in_axis.id)), prod));
                }
            }
            Tensor::Output => {
                let act = eval.hidden.get(param.column).copied().unwrap_or(0.0_f64);
                let contrib = param.value * act;
                if contrib.abs() >= 1e-4_f64 {
                    drivers.push((format!("Hidden h{}", param.column + 1), contrib));
                }
            }
            _ => {}
        }
    }
    drivers.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
    drivers.truncate(4);

    Some(CachedInlineDecomp {
        model_hash,
        appraisal_hash,
        axis_id: axis_id.to_owned(),
        bias,
        direct,
        hidden,
        pre,
        out,
        at_limit,
        drivers,
    })
}

/// Compact inline forward-pass path decomposition embedded directly in
/// Character Lab's `Stance & Voice` lens for the selected axis.
/// Reads typed model & evaluation fields directly and memoizes per `(model, appraisal, axis)`.
pub(super) fn inline_axis_decomposition(
    ui: &mut Ui,
    model: &ai_personas::persona_model::ModelPackage,
    contract: &FeatureContract,
    appraisal: &ai_personas::persona_model::Appraisal,
    axis_id: &str,
    accent: Color32,
) {
    let model_hash = hash_model_package(model);
    let appraisal_hash = hash_appraisal(appraisal);
    let cache_id = ui.id().with("inline-axis-decomp-cache");
    let cached = ui
        .data(|d| d.get_temp::<Arc<CachedInlineDecomp>>(cache_id))
        .filter(|c| {
            c.model_hash == model_hash
                && c.appraisal_hash == appraisal_hash
                && c.axis_id == axis_id
        });
    let decomp = match cached {
        Some(hit) => hit,
        None => {
            let Some(fresh) = compute_inline_decomp(
                model,
                contract,
                appraisal,
                axis_id,
                model_hash,
                appraisal_hash,
            ) else {
                return;
            };
            let arc = Arc::new(fresh);
            ui.data_mut(|d| d.insert_temp(cache_id, Arc::clone(&arc)));
            arc
        }
    };
    let bias = decomp.bias;
    let direct = decomp.direct;
    let hidden = decomp.hidden;
    let pre = decomp.pre;
    let out = decomp.out;
    let at_limit = decomp.at_limit;
    let p = theme::palette(ui);

    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                eyebrow(ui, "Active pathway decomposition");
                ui.label(design::semibold(title(axis_id), 12.5_f32).color(p.ink(accent)));
                ui.label(
                    RichText::new(format!(
                        "Bias {bias:+.3}  ·  Direct {direct:+.3}  ·  Hidden {hidden:+.3}  →  tanh({pre:+.3}) = {out:+.3}"
                    ))
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted),
                );
            });
            ui.add_space(4.0_f32);
            decomposition_waterfall(ui, bias, direct, hidden, pre, out, at_limit);
            ui.add_space(3.0_f32);
            paint_waterfall_lane_legend(ui, bias, direct, hidden, p);
            if !decomp.drivers.is_empty() {
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                    ui.label(RichText::new("Top terms:").size(11.0_f32).color(p.muted));
                    for (name, contrib) in &decomp.drivers {
                        let col = if *contrib >= 0.0_f64 {
                            TEAL
                        } else {
                            theme::ACCENT
                        };
                        theme::badge(ui, &format!("{name} {contrib:+.3}"), col);
                    }
                });
            }
        });
}

/// Compact inline lane legend identifying active waterfall rows (collapsing zero Direct/Hidden lanes cleanly).
fn paint_waterfall_lane_legend(
    ui: &mut Ui,
    bias: f64,
    direct: f64,
    hidden: f64,
    p: theme::Palette,
) {
    let pos_ink = p.ink(TEAL);
    let neg_ink = p.ink(theme::ACCENT);
    let bias_only = direct.abs() < 1e-9_f64 && hidden.abs() < 1e-9_f64;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(10.0_f32, 2.0_f32);
        ui.label(
            RichText::new(if bias_only {
                "Single lane:"
            } else {
                "Lanes (top → bottom):"
            })
            .size(10.5_f32)
            .color(p.muted),
        );
        let items: &[(&str, f64, f32)] = if bias_only {
            &[("Bias", bias, 0.85_f32)]
        } else {
            &[
                ("Bias", bias, 0.78_f32),
                ("Direct", direct, 0.92_f32),
                ("Hidden", hidden, 0.88_f32),
            ]
        };
        for &(label, val, alpha) in items {
            let swatch_col = if val > 1e-9_f64 {
                pos_ink.gamma_multiply(alpha)
            } else if val < -1e-9_f64 {
                neg_ink.gamma_multiply(alpha)
            } else {
                p.muted.gamma_multiply(0.55_f32)
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                let (swatch_rect, _) =
                    ui.allocate_exact_size(egui::vec2(10.0_f32, 10.0_f32), egui::Sense::hover());
                let bar = egui::Rect::from_center_size(
                    swatch_rect.center(),
                    egui::vec2(10.0_f32, 4.0_f32),
                );
                ui.painter().rect_filled(bar, 2.0_f32, swatch_col);
                ui.label(
                    RichText::new(format!("{label} {val:+.2}"))
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted),
                );
            });
        }
        if bias_only {
            ui.label(
                RichText::new("· Direct 0.00 · Hidden 0.00 (collapsed)")
                    .monospace()
                    .size(10.0_f32)
                    .color(p.muted),
            );
        }
    });
}

/// Keep the decision-maker's words distinct from what the forward pass did.
/// In particular, don't mark one of the alternatives as the numerical winner.
fn pause_card(ui: &mut Ui, frame: &Value, received: bool, status: &Value, refresh: &mut bool) -> Option<String> {
    let mut open = None;
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    ui.add_space(4.0_f32);
    let card_resp = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            eyebrow(ui, if received { "Appraisal received before acting" } else { "Decision to pause" });
            document::message_markdown(ui, s(frame, "reason"));
            ui.collapsing("What the persona weighed", |ui| {
                if frame["alternatives"].as_array().is_some_and(Vec::is_empty) { ui.small("No options named at the pause."); }
                for (index, alternative) in frame["alternatives"].as_array().into_iter().flatten().enumerate() {
                    if let Some(label) = alternative.as_str().or(alternative["action"].as_str()) {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.label(RichText::new(format!("{}.", index + 1)).color(p.muted));
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                document::message_markdown(ui, label);
                            });
                        });
                    }
                }
                if frame["shared_input"] == "all_unknown" { ui.small("No feature was scored for all options. The shared result is the unknown-input baseline."); }
                for report in frame["peer_reports_then"].as_array().into_iter().flatten() {
                    let source = &report["publication"];
                    ui.collapsing(format!("Desk report · {} · #{}", s(source,"author"), source["event"]), |ui| {
                        document::message_markdown(ui, s(&report["record"], "text"));
                        ui.small("What the peer reported, not an independent read of any linked source.");
                    });
                }
                for route in frame["route_responses"].as_array().into_iter().flatten() {
                    ui.collapsing(format!("Conditional inclinations · option {}", route["option"]), |ui| {
                        ui.small("On the persona’s appraisal of this route, not a probability of success or a selected action.");
                        for (axis, feature) in route["appraisal"]["features"].as_object().into_iter().flatten() {
                            ui.label(
                                design::semibold(
                                    format!("{}: {}", title(axis), feature["value"]),
                                    14.0_f32,
                                )
                                .color(p.text),
                            );
                            let interp = s(feature, "interpretation");
                            if !interp.trim().is_empty() {
                                document::message_markdown(ui, interp);
                            }
                        }
                        for (axis, v) in route["inclinations"].as_object().into_iter().flatten() {
                            if let Some(n) = v.as_f64() { ui.small(format!("{} {n:+.3}", title(axis))); }
                        }
                    });
                }
                for (axis, feature) in frame["appraisal"]["features"].as_object().into_iter().flatten() {
                    if let Some(value) = feature["value"].as_f64() {
                        ui.label(
                            design::semibold(format!("{}  {value:+.2}", title(axis)), 14.0_f32)
                                .color(p.text),
                        );
                        let interp = s(feature, "interpretation");
                        if !interp.trim().is_empty() {
                            document::message_markdown(ui, interp);
                        }
                    }
                }
            });
            returns::show(ui, frame, status, &mut open, refresh);
            if received {
                let differences = frame["different_from_baseline"].as_array().map(Vec::as_slice).unwrap_or_default();
                if differences.is_empty() {
                    ui.small("Same outputs as the supplied baseline.");
                } else {
                    ui.small("Same model · supplied baseline → appraised output");
                    for difference in differences {
                        if let (Some(a), Some(b)) = (difference["baseline"].as_f64(), difference["contextual"].as_f64()) {
                            ui.label(
                                design::semibold(
                                    format!("{}   {a:+.4} → {b:+.4}", title(s(difference, "axis"))),
                                    14.0_f32,
                                )
                                .color(p.text),
                            );
                        }
                    }
                }
                if ui.link("Read earlier pause ↗").clicked() {
                    open = frame["decision"].as_str().map(str::to_owned);
                }
            } else {
                ui.small("Chosen for a fresh decision, not used to compute the values on this one.");
            }
        })
        .response;
    design::specimen_card_chrome(
        ui.painter(),
        card_resp.rect,
        8.0_f32,
        Some(if received { TEAL } else { p.amber }),
        p,
        dark,
    );
    ui.add_space(4.0_f32);
    open
}

pub(super) fn inclination_bar(ui: &mut Ui, value: f64) {
    inclination_bar_compared(ui, value, None);
}

fn inclination_bar_compared(ui: &mut Ui, value: f64, compare: Option<f64>) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(88.0_f32, 14.0_f32), egui::Sense::hover());
    let p = theme::palette(ui);
    let painter = ui.painter();
    let track = egui::Rect::from_center_size(rect.center(), egui::vec2(88.0_f32, 10.0_f32));
    let center = track.center();
    let pad = 3.5_f32;
    let half_span = (track.width() * 0.5_f32 - pad).max(1.0_f32);
    let to_x = |v: f64| {
        let clamped = if v.is_finite() {
            v.clamp(-1.0_f64, 1.0_f64) as f32
        } else {
            0.0_f32
        };
        center.x + clamped * half_span
    };

    painter.rect_filled(track, egui::CornerRadius::same(5), p.field);
    painter.rect_stroke(
        track,
        egui::CornerRadius::same(5),
        Stroke::new(0.8_f32, p.border.gamma_multiply(0.85_f32)),
        egui::StrokeKind::Inside,
    );
    for tick in [-0.5_f64, 0.5_f64] {
        painter.vline(
            to_x(tick),
            (track.top() + 2.5_f32)..=(track.bottom() - 2.5_f32),
            Stroke::new(0.7_f32, p.border.gamma_multiply(0.55_f32)),
        );
    }

    let ink = if value < 0.0_f64 {
        p.ink(theme::ACCENT)
    } else {
        p.ink(TEAL)
    };
    let tip_x = to_x(value);
    if value.abs() > 1e-6_f64 {
        let fill_rect = egui::Rect::from_min_max(
            egui::pos2(center.x.min(tip_x), track.top() + 1.5_f32),
            egui::pos2(center.x.max(tip_x), track.bottom() - 1.5_f32),
        );
        painter.rect_filled(
            fill_rect,
            egui::CornerRadius::same(3),
            ink.gamma_multiply(0.84_f32),
        );
        let tip = egui::pos2(tip_x, center.y);
        painter.circle_filled(tip, 4.5_f32, ink.gamma_multiply(0.24_f32));
        painter.circle_filled(tip, 2.4_f32, ink);
    } else {
        painter.circle_filled(center, 2.0_f32, p.muted.gamma_multiply(0.75_f32));
    }

    painter.vline(
        center.x,
        (track.top() - 1.5_f32)..=(track.bottom() + 1.5_f32),
        Stroke::new(1.2_f32, p.muted.gamma_multiply(0.85_f32)),
    );

    if let Some(other) = compare {
        let cmp_ink = p.ink(PURPLE);
        let cmp_x = to_x(other);
        if (other - value).abs() > 1e-6_f64 {
            painter.line_segment(
                [egui::pos2(tip_x, center.y), egui::pos2(cmp_x, center.y)],
                Stroke::new(1.2_f32, cmp_ink.gamma_multiply(0.45_f32)),
            );
        }
        let d = 4.3_f32;
        let diamond = vec![
            egui::pos2(cmp_x, center.y - d),
            egui::pos2(cmp_x + d, center.y),
            egui::pos2(cmp_x, center.y + d),
            egui::pos2(cmp_x - d, center.y),
        ];
        painter.add(egui::Shape::convex_polygon(
            diamond,
            cmp_ink,
            Stroke::new(1.0_f32, p.panel),
        ));
    }

    let hover = match compare {
        Some(other) if value * other < 0.0_f64 => format!(
            "Supplied: {value:+.4}\nCompared: {other:+.4} (Δ {:+.4})\n↔ Sign reversal",
            other - value
        ),
        Some(other) => format!(
            "Supplied: {value:+.4}\nCompared: {other:+.4} (Δ {:+.4})",
            other - value
        ),
        None => format!("Supplied: {value:+.4}"),
    };
    response.on_hover_text(hover);
}

fn reversal_pill(ui: &mut Ui, value: f64, other: f64) {
    let p = theme::palette(ui);
    let fill = p.ink(theme::ACCENT).gamma_multiply(0.12_f32);
    let ink = p.ink_on(theme::ACCENT, fill);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, ink.gamma_multiply(0.45_f32)))
        .inner_margin(egui::Margin::symmetric(4, 1))
        .corner_radius(egui::CornerRadius::same(5));
    let response = frame
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold("↔", 11.0_f32).color(ink))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        })
        .response;
    response.on_hover_text(format!(
        "Sign reversal · {value:+.4} → {other:+.4} (Δ {:+.4})",
        other - value
    ));
}

fn path_card(ui: &mut Ui, caption: &str, paths: &Value, color: Color32, focus: Option<usize>) {
    let axis = &paths["selected"];
    let total = &axis["total"];
    ui.push_id(caption, |ui| {
        card(ui).show(ui, |ui| {
            section(ui, caption, &format!("Output row {}", axis["row"]));
            let number = |item: &Value| format!("{:+.5}", item.as_f64().unwrap_or_default());
            ui.horizontal_wrapped(|ui| {
                for (name, key) in [
                    ("Bias", "bias"),
                    ("Direct", "direct"),
                    ("Hidden", "interaction"),
                ] {
                    ui.label(format!("{name} {}", number(&total[key])))
                        .on_hover_text(total[key].to_string());
                }
                ui.label(
                    design::mono_bold(format!("→ tanh({})", number(&axis["preactivation"])), 13.5_f32)
                        .color(theme::palette(ui).text),
                )
                .on_hover_text(format!(
                    "tanh({}) = {}",
                    axis["preactivation"], total["value"]
                ));
                theme::badge(ui, &number(&total["value"]), color);
            });
            ui.add_space(6.0_f32);
            synaptic_flow_diagram(ui, axis);
            ui.add_space(6.0_f32);
            let bias_val = total["bias"].as_f64().unwrap_or_default();
            let direct_val = total["direct"].as_f64().unwrap_or_default();
            let hidden_val = total["interaction"].as_f64().unwrap_or_default();
            let pre_val = axis["preactivation"]
                .as_f64()
                .unwrap_or(bias_val + direct_val + hidden_val);
            let out_val = total["value"].as_f64().unwrap_or_default();
            let at_limit = axis["tanh_at_limit"] == true;
            decomposition_waterfall(
                ui,
                bias_val,
                direct_val,
                hidden_val,
                pre_val,
                out_val,
                at_limit,
            );
            if at_limit {
                ui.colored_label(
                    theme::palette(ui).amber,
                    RichText::new("tanh rounded to its numerical limit.").small(),
                );
            }
            ui.add_space(4.0_f32);
            if let Some(terms) = axis["direct_terms"].as_array().filter(|v| !v.is_empty()) {
                ui.collapsing(format!("Direct input terms · {}", terms.len()), |ui| {
                    input_terms(ui, terms)
                });
            }
            let units = axis["hidden_paths"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if let Some(i) = focus.filter(|&i| i as u64 >= paths["hidden_units"].as_u64().unwrap_or(0)) {
                ui.weak(format!("This package has no hidden unit h{}.", i + 1));
            } else if units.is_empty() {
                ui.weak("No hidden unit connects to this output.");
            }
            let p = theme::palette(ui);
            for unit in units {
                let status = if unit["output_weight"].as_f64() == Some(0.0_f64) {
                    "disconnected"
                } else if unit["activation"].as_f64() == Some(0.0_f64) {
                    "inactive"
                } else {
                    "active"
                };
                let unit_num = unit["unit"].as_u64().map(|u| u + 1).unwrap_or(1);
                ui.collapsing(
                    format!(
                        "Hidden h{unit_num} · {status} · contribution {}",
                        number(&unit["contribution"])
                    ),
                    |ui| {
                        let bias_v = unit["bias"].as_f64().unwrap_or_default();
                        let pre_v = unit["preactivation"].as_f64().unwrap_or_default();
                        let act_v = unit["activation"].as_f64().unwrap_or_default();
                        let out_w = unit["output_weight"].as_f64().unwrap_or_default();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            design::pill_tag(ui, &format!("Bias {bias_v:+.4}"), p.muted, true, false)
                                .on_hover_text(format!("Unit bias = {}", unit["bias"]));
                            design::pill_tag(
                                ui,
                                &format!("Sum {pre_v:+.4}"),
                                if pre_v > 0.0_f64 {
                                    TEAL
                                } else if pre_v < 0.0_f64 {
                                    theme::ACCENT
                                } else {
                                    p.muted
                                },
                                true,
                                false,
                            )
                            .on_hover_text(format!("Preactivation = {}", unit["preactivation"]));
                            design::pill_tag(
                                ui,
                                &format!("ReLU {act_v:.4}"),
                                if act_v > 0.0_f64 { PURPLE } else { p.muted },
                                true,
                                act_v > 0.0_f64,
                            )
                            .on_hover_text(format!("ReLU activation = {}", unit["activation"]));
                            design::pill_tag(
                                ui,
                                &format!("Out wt {out_w:+.4}"),
                                if out_w > 0.0_f64 {
                                    TEAL
                                } else if out_w < 0.0_f64 {
                                    theme::ACCENT
                                } else {
                                    p.muted
                                },
                                true,
                                false,
                            )
                            .on_hover_text(format!("Output weight = {}", unit["output_weight"]));
                        });
                        if let Some(terms) = unit["inputs"].as_array().filter(|v| !v.is_empty()) {
                            ui.add_space(4.0_f32);
                            input_terms(ui, terms);
                        }
                    },
                );
            }
        })
    });
    ui.add_space(6.0_f32);
}

struct FlowInput {
    column: usize,
    axis: String,
    channel: String,
    known: bool,
    input_val: f64,
    direct_weight: Option<f64>,
    direct_product: f64,
    hidden_links: Vec<(usize, f64, f64)>,
}

impl FlowInput {
    fn display_product(&self) -> f64 {
        if self.direct_weight.is_some() && self.direct_product.abs() > 1e-12_f64 {
            self.direct_product
        } else if let Some(&(_, _, prod)) = self
            .hidden_links
            .iter()
            .max_by(|a, b| a.2.abs().total_cmp(&b.2.abs()))
        {
            if prod.abs() > 1e-12_f64 || self.direct_weight.is_none() {
                prod
            } else {
                self.direct_product
            }
        } else {
            self.direct_product
        }
    }

    fn max_signal(&self) -> f64 {
        let direct = self.direct_product.abs();
        let hidden = self
            .hidden_links
            .iter()
            .map(|&(_, _, prod)| prod.abs())
            .fold(0.0_f64, f64::max);
        direct.max(hidden)
    }

    fn max_weight(&self) -> f64 {
        let direct = self.direct_weight.map_or(0.0_f64, f64::abs);
        let hidden = self
            .hidden_links
            .iter()
            .map(|&(_, w, _)| w.abs())
            .fold(0.0_f64, f64::max);
        direct.max(hidden)
    }

    fn short_label(&self) -> String {
        let base = title(&self.axis);
        if self.channel == "known" {
            format!("{base} · known")
        } else {
            base
        }
    }

    fn hover_summary(&self) -> String {
        let mut lines = vec![format!(
            "{} ({}, {})",
            title(&self.axis),
            self.channel,
            if self.known {
                format!("known · x = {:+.4}", self.input_val)
            } else {
                "unknown · x = 0".into()
            }
        )];
        if let Some(w) = self.direct_weight {
            lines.push(format!(
                "Direct → Σ: {w:+.4} × {:+.4} = {:+.5}",
                self.input_val, self.direct_product
            ));
        }
        for &(unit, w, prod) in &self.hidden_links {
            lines.push(format!(
                "→ Hidden h{}: {w:+.4} × {:+.4} = {:+.5}",
                unit + 1,
                self.input_val,
                prod
            ));
        }
        lines.join("\n")
    }
}

struct FlowUnit {
    unit: usize,
    bias: f64,
    preactivation: f64,
    activation: f64,
    output_weight: f64,
    contribution: f64,
}

impl FlowUnit {
    fn is_disconnected(&self) -> bool {
        self.output_weight == 0.0_f64
    }

    fn is_firing(&self) -> bool {
        !self.is_disconnected() && self.activation > 0.0_f64
    }

    fn status_label(&self) -> &'static str {
        if self.is_disconnected() {
            "disconnected"
        } else if self.activation <= 0.0_f64 {
            "dormant (ReLU gated)"
        } else {
            "active"
        }
    }
}

fn format_signed_short(value: f64) -> String {
    if !value.is_finite() || value.abs() < 5e-4_f64 {
        "0.00".into()
    } else if value.abs() >= 10.0_f64 {
        format!("{value:+.1}")
    } else {
        format!("{value:+.2}")
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_bezier_fiber(
    painter: &egui::Painter,
    from: egui::Pos2,
    to: egui::Pos2,
    value: f64,
    max_mag: f64,
    active: bool,
    dim_factor: f32,
    pos_ink: Color32,
    neg_ink: Color32,
    muted: Color32,
) {
    let dx = (to.x - from.x).abs() * 0.46_f32;
    let c1 = egui::pos2(from.x + dx, from.y);
    let c2 = egui::pos2(to.x - dx, to.y);
    let pts = [from, c1, c2, to];
    if !active || !value.is_finite() || value.abs() < 1e-9_f64 {
        painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
            pts,
            false,
            Color32::TRANSPARENT,
            Stroke::new(0.9_f32, muted.gamma_multiply(0.30_f32 * dim_factor)),
        ));
        return;
    }
    let base = if value >= 0.0_f64 { pos_ink } else { neg_ink };
    let norm = ((value.abs() / max_mag.max(1e-6_f64)) as f32).clamp(0.0_f32, 1.0_f32);
    let root = norm.sqrt();
    let boosted = dim_factor > 1.05_f32;
    let width = 1.1_f32 + 2.5_f32 * root + if boosted { 0.55_f32 } else { 0.0_f32 };
    let alpha = ((0.48_f32 + 0.44_f32 * root) * dim_factor).clamp(0.0_f32, 1.0_f32);
    if boosted || (norm > 0.35_f32 && dim_factor >= 0.9_f32) {
        painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
            pts,
            false,
            Color32::TRANSPARENT,
            Stroke::new(
                width + if boosted { 3.0_f32 } else { 2.4_f32 },
                base.gamma_multiply(if boosted { 0.24_f32 } else { 0.14_f32 }),
            ),
        ));
    }
    painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
        pts,
        false,
        Color32::TRANSPARENT,
        Stroke::new(width, base.gamma_multiply(alpha)),
    ));
}

fn synaptic_flow_diagram(ui: &mut Ui, axis: &Value) {
    let total = &axis["total"];
    let bias = total["bias"].as_f64().unwrap_or_default();
    let direct_total = total["direct"].as_f64().unwrap_or_default();
    let hidden_total = total["interaction"].as_f64().unwrap_or_default();
    let preactivation = axis["preactivation"]
        .as_f64()
        .unwrap_or(bias + direct_total + hidden_total);
    let out_val = total["value"].as_f64().unwrap_or_default();
    let at_limit = axis["tanh_at_limit"] == true;

    let mut input_map: BTreeMap<usize, FlowInput> = BTreeMap::new();
    for term in axis["direct_terms"].as_array().into_iter().flatten() {
        let col = term["column"].as_u64().unwrap_or(0) as usize;
        let entry = input_map.entry(col).or_insert_with(|| FlowInput {
            column: col,
            axis: s(term, "axis").to_owned(),
            channel: s(term, "channel").to_owned(),
            known: term["known"] == true,
            input_val: term["input"].as_f64().unwrap_or_default(),
            direct_weight: None,
            direct_product: 0.0_f64,
            hidden_links: Vec::new(),
        });
        entry.direct_weight = Some(term["weight"].as_f64().unwrap_or_default());
        entry.direct_product = term["product"].as_f64().unwrap_or_default();
    }

    let mut all_units = Vec::new();
    for unit_val in axis["hidden_paths"].as_array().into_iter().flatten() {
        let unit_id = unit_val["unit"].as_u64().unwrap_or(0) as usize;
        all_units.push(FlowUnit {
            unit: unit_id,
            bias: unit_val["bias"].as_f64().unwrap_or_default(),
            preactivation: unit_val["preactivation"].as_f64().unwrap_or_default(),
            activation: unit_val["activation"].as_f64().unwrap_or_default(),
            output_weight: unit_val["output_weight"].as_f64().unwrap_or_default(),
            contribution: unit_val["contribution"].as_f64().unwrap_or_default(),
        });
        for term in unit_val["inputs"].as_array().into_iter().flatten() {
            let col = term["column"].as_u64().unwrap_or(0) as usize;
            let entry = input_map.entry(col).or_insert_with(|| FlowInput {
                column: col,
                axis: s(term, "axis").to_owned(),
                channel: s(term, "channel").to_owned(),
                known: term["known"] == true,
                input_val: term["input"].as_f64().unwrap_or_default(),
                direct_weight: None,
                direct_product: 0.0_f64,
                hidden_links: Vec::new(),
            });
            entry.hidden_links.push((
                unit_id,
                term["weight"].as_f64().unwrap_or_default(),
                term["product"].as_f64().unwrap_or_default(),
            ));
        }
    }

    let mut all_inputs: Vec<FlowInput> = input_map.into_values().collect();
    all_inputs.sort_by(|a, b| {
        b.max_signal()
            .total_cmp(&a.max_signal())
            .then_with(|| b.known.cmp(&a.known))
            .then_with(|| b.max_weight().total_cmp(&a.max_weight()))
            .then_with(|| a.column.cmp(&b.column))
    });

    const MAX_INPUT_ROWS: usize = 6;
    let (shown_inputs, overflow_inputs): (Vec<FlowInput>, Vec<FlowInput>) =
        if all_inputs.len() > MAX_INPUT_ROWS {
            let rest = all_inputs.split_off(MAX_INPUT_ROWS - 1);
            (all_inputs, rest)
        } else {
            (all_inputs, Vec::new())
        };

    const MAX_UNIT_NODES: usize = 5;
    let (shown_units, overflow_units): (Vec<FlowUnit>, Vec<FlowUnit>) =
        if all_units.len() > MAX_UNIT_NODES {
            all_units.sort_by(|a, b| {
                b.is_firing()
                    .cmp(&a.is_firing())
                    .then_with(|| b.contribution.abs().total_cmp(&a.contribution.abs()))
                    .then_with(|| b.output_weight.abs().total_cmp(&a.output_weight.abs()))
                    .then_with(|| a.unit.cmp(&b.unit))
            });
            let rest = all_units.split_off(MAX_UNIT_NODES - 1);
            (all_units, rest)
        } else {
            (all_units, Vec::new())
        };

    let left_slots = shown_inputs.len() + usize::from(!overflow_inputs.is_empty());
    let center_h_needed = if shown_units.is_empty() && overflow_units.is_empty() {
        28.0_f32
    } else {
        26.0_f32
            + (shown_units.len() as f32) * 38.0_f32
            + if overflow_units.is_empty() {
                0.0_f32
            } else {
                24.0_f32
            }
    };
    let left_h_needed = (left_slots as f32) * 26.0_f32;
    let height = (38.0_f32 + left_h_needed.max(center_h_needed)).clamp(116.0_f32, 268.0_f32);
    let width = ui.available_width().max(260.0_f32);

    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let pos_ink = p.ink(TEAL);
    let neg_ink = p.ink(theme::ACCENT);
    let purple_ink = p.ink(PURPLE);
    let amber_ink = p.amber;
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, egui::CornerRadius::same(8), p.field);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(8),
        Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );

    let compact = width < 440.0_f32;
    let pad_x = if compact { 8.0_f32 } else { 12.0_f32 };
    let header_y = rect.top() + 12.0_f32;
    let body_top = rect.top() + 26.0_f32;
    let body_bottom = rect.bottom() - 10.0_f32;
    let body_h = (body_bottom - body_top).max(40.0_f32);
    let cy = body_top + body_h * 0.5_f32;

    let orb_r = if compact { 18.5_f32 } else { 21.5_f32 };
    let orb_center = egui::pos2(rect.right() - pad_x - orb_r - 2.0_f32, cy);
    let cap_w = if compact { 50.0_f32 } else { 64.0_f32 };
    let cap_h = 26.0_f32;
    let stem_gap = if compact { 8.0_f32 } else { 14.0_f32 };
    let cap_right = orb_center.x - orb_r - stem_gap;
    let cap_rect = egui::Rect::from_min_max(
        egui::pos2(cap_right - cap_w, cy - cap_h * 0.5_f32),
        egui::pos2(cap_right, cy + cap_h * 0.5_f32),
    );
    let left_x = rect.left() + pad_x;
    let max_left_col = (cap_rect.left() - left_x - 68.0_f32).max(72.0_f32);
    let left_col_w = (width * if compact { 0.34_f32 } else { 0.37_f32 })
        .clamp(72.0_f32, 232.0_f32)
        .min(max_left_col);
    let left_end_x = left_x + left_col_w;
    let center_x = (left_end_x + cap_rect.left()) * 0.5_f32;

    let header_font = FontId::monospace(10.0_f32);
    painter.text(
        egui::pos2(left_x, header_y),
        egui::Align2::LEFT_CENTER,
        "INPUTS",
        header_font.clone(),
        p.muted,
    );
    painter.text(
        egui::pos2(center_x, header_y),
        egui::Align2::CENTER_CENTER,
        if shown_units.is_empty() && overflow_units.is_empty() {
            "BIAS"
        } else {
            "BIAS · HIDDEN"
        },
        header_font.clone(),
        p.muted,
    );
    painter.text(
        egui::pos2(orb_center.x, header_y),
        egui::Align2::CENTER_CENTER,
        "OUTPUT",
        header_font,
        p.muted,
    );

    let mut max_fiber_mag = bias.abs().max(0.25_f64);
    for inp in shown_inputs.iter().chain(overflow_inputs.iter()) {
        max_fiber_mag = max_fiber_mag.max(inp.max_signal());
    }
    for u in shown_units.iter().chain(overflow_units.iter()) {
        max_fiber_mag = max_fiber_mag.max(u.contribution.abs());
    }

    let mut input_positions: Vec<egui::Pos2> = Vec::with_capacity(shown_inputs.len());
    let slot_y = |idx: usize, total_slots: usize| -> f32 {
        if total_slots <= 1 {
            cy
        } else {
            let y0 = body_top + 10.0_f32;
            let y1 = body_bottom - 10.0_f32;
            y0 + (y1 - y0) * (idx as f32) / ((total_slots - 1) as f32)
        }
    };
    for i in 0..shown_inputs.len() {
        input_positions.push(egui::pos2(left_end_x + 2.0_f32, slot_y(i, left_slots)));
    }
    let overflow_in_anchor = (!overflow_inputs.is_empty())
        .then(|| egui::pos2(left_end_x + 2.0_f32, slot_y(shown_inputs.len(), left_slots)));

    const MEDALLION_R: f32 = 13.0_f32;
    let center_room = (cap_rect.left() - left_end_x - 14.0_f32).max(28.0_f32);
    let bias_w = (if compact { 58.0_f32 } else { 78.0_f32 }).min(center_room);
    let bias_text = if bias_w < 68.0_f32 {
        format!("b {}", format_signed_short(bias))
    } else {
        format!("Bias {}", format_signed_short(bias))
    };
    let bias_h = 18.0_f32;
    let bias_y = if shown_units.is_empty() && overflow_units.is_empty() {
        cy
    } else {
        body_top + 9.0_f32
    };
    let bias_rect = egui::Rect::from_center_size(
        egui::pos2(center_x, bias_y),
        egui::vec2(bias_w, bias_h),
    );

    let mut unit_centers: Vec<egui::Pos2> = Vec::with_capacity(shown_units.len());
    let overflow_u_h = if overflow_units.is_empty() {
        0.0_f32
    } else {
        20.0_f32
    };
    if !shown_units.is_empty() {
        let units_top = bias_rect.bottom() + 6.0_f32 + MEDALLION_R;
        let units_bottom = (body_bottom - overflow_u_h - MEDALLION_R - 2.0_f32).max(units_top);
        for i in 0..shown_units.len() {
            let y = if shown_units.len() == 1 {
                (units_top + units_bottom) * 0.5_f32
            } else {
                units_top + (units_bottom - units_top) * (i as f32) / ((shown_units.len() - 1) as f32)
            };
            unit_centers.push(egui::pos2(center_x, y));
        }
    }
    let overflow_u_rect = (!overflow_units.is_empty()).then(|| {
        egui::Rect::from_center_size(
            egui::pos2(center_x, body_bottom - 8.0_f32),
            egui::vec2(64.0_f32.min(center_room), 16.0_f32),
        )
    });

    let unit_center_map: BTreeMap<usize, (egui::Pos2, bool)> = shown_units
        .iter()
        .zip(unit_centers.iter())
        .map(|(u, &pos)| (u.unit, (pos, u.is_firing())))
        .collect();

    let sum_left_for = |src_y: f32| -> egui::Pos2 {
        let offset = ((src_y - cy) / body_h.max(1.0_f32) * 10.0_f32).clamp(-6.0_f32, 6.0_f32);
        egui::pos2(cap_rect.left(), cy + offset)
    };

    // Interactive node hover pathway spotlight: pre-detect hovered node so connected
    // incoming/outgoing Bezier fibers illuminate while unrelated fibers dim to 18% opacity.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FlowHover {
        Input(usize),
        OverflowInput,
        Bias,
        Unit(usize),
        OverflowUnit,
        Output,
    }
    let hovered_node: Option<FlowHover> = ui
        .input(|i| i.pointer.hover_pos())
        .filter(|pos| rect.contains(*pos))
        .and_then(|pos| {
            for (inp, &anchor) in shown_inputs.iter().zip(input_positions.iter()) {
                let hit = egui::Rect::from_min_max(
                    egui::pos2(left_x, anchor.y - 9.0_f32),
                    egui::pos2(left_end_x, anchor.y + 9.0_f32),
                );
                if hit.contains(pos) {
                    return Some(FlowHover::Input(inp.column));
                }
            }
            if let Some(ov_anchor) = overflow_in_anchor {
                let ov_rect = egui::Rect::from_min_max(
                    egui::pos2(left_x, ov_anchor.y - 8.0_f32),
                    egui::pos2(left_end_x, ov_anchor.y + 8.0_f32),
                );
                if ov_rect.contains(pos) {
                    return Some(FlowHover::OverflowInput);
                }
            }
            if bias_rect.contains(pos) {
                return Some(FlowHover::Bias);
            }
            for (u, &ucenter) in shown_units.iter().zip(unit_centers.iter()) {
                if pos.distance(ucenter) <= MEDALLION_R + 4.0_f32 {
                    return Some(FlowHover::Unit(u.unit));
                }
            }
            if let Some(ov_u_rect) = overflow_u_rect {
                if ov_u_rect.contains(pos) {
                    return Some(FlowHover::OverflowUnit);
                }
            }
            if cap_rect.contains(pos) || pos.distance(orb_center) <= orb_r + 5.0_f32 {
                return Some(FlowHover::Output);
            }
            None
        });

    let hovered_input_units: BTreeSet<usize> = match hovered_node {
        Some(FlowHover::Input(col)) => shown_inputs
            .iter()
            .find(|i| i.column == col)
            .map(|i| i.hidden_links.iter().map(|&(uid, _, _)| uid).collect())
            .unwrap_or_default(),
        Some(FlowHover::OverflowInput) => overflow_inputs
            .iter()
            .flat_map(|i| i.hidden_links.iter().map(|&(uid, _, _)| uid))
            .collect(),
        _ => BTreeSet::new(),
    };
    let spot_scale = |connected: bool, base: f32| -> f32 {
        match hovered_node {
            None => base,
            Some(_) if connected => (base * 1.18_f32).max(1.12_f32),
            Some(_) => 0.18_f32,
        }
    };

    // Pass 1: dormant / zero fibers underneath active pathways
    for (inp, &anchor) in shown_inputs.iter().zip(input_positions.iter()) {
        let direct_conn = matches!(
            hovered_node,
            Some(FlowHover::Input(col)) if col == inp.column
        ) || matches!(hovered_node, Some(FlowHover::Output));
        if inp.direct_weight.is_some() && inp.direct_product.abs() < 1e-9_f64 {
            paint_bezier_fiber(
                &painter,
                anchor,
                sum_left_for(anchor.y),
                0.0_f64,
                max_fiber_mag,
                false,
                spot_scale(direct_conn, 1.0_f32),
                pos_ink,
                neg_ink,
                p.muted,
            );
        }
        for &(uid, _, prod) in &inp.hidden_links {
            if let Some(&(ucenter, firing)) = unit_center_map.get(&uid) {
                if prod.abs() < 1e-9_f64 || !firing {
                    let conn = matches!(
                        hovered_node,
                        Some(FlowHover::Input(col)) if col == inp.column
                    ) || matches!(
                        hovered_node,
                        Some(FlowHover::Unit(u)) if u == uid
                    );
                    paint_bezier_fiber(
                        &painter,
                        anchor,
                        ucenter - egui::vec2(MEDALLION_R, 0.0_f32),
                        prod,
                        max_fiber_mag,
                        prod.abs() >= 1e-9_f64,
                        spot_scale(conn, if firing { 1.0_f32 } else { 0.45_f32 }),
                        pos_ink,
                        neg_ink,
                        p.muted,
                    );
                }
            }
        }
    }
    let bias_conn = matches!(hovered_node, Some(FlowHover::Bias | FlowHover::Output));
    if bias.abs() < 1e-9_f64 {
        paint_bezier_fiber(
            &painter,
            egui::pos2(bias_rect.right(), bias_rect.center().y),
            sum_left_for(bias_rect.center().y),
            0.0_f64,
            max_fiber_mag,
            false,
            spot_scale(bias_conn, 1.0_f32),
            pos_ink,
            neg_ink,
            p.muted,
        );
    }
    for (u, &ucenter) in shown_units.iter().zip(unit_centers.iter()) {
        if !u.is_firing() || u.contribution.abs() < 1e-9_f64 {
            let conn = matches!(hovered_node, Some(FlowHover::Unit(uid)) if uid == u.unit)
                || hovered_input_units.contains(&u.unit)
                || matches!(hovered_node, Some(FlowHover::Output));
            paint_bezier_fiber(
                &painter,
                ucenter + egui::vec2(MEDALLION_R, 0.0_f32),
                sum_left_for(ucenter.y),
                0.0_f64,
                max_fiber_mag,
                false,
                spot_scale(conn, 1.0_f32),
                pos_ink,
                neg_ink,
                p.muted,
            );
        }
    }

    // Pass 2: active signed Bezier fibers on top
    for (inp, &anchor) in shown_inputs.iter().zip(input_positions.iter()) {
        let direct_conn = matches!(
            hovered_node,
            Some(FlowHover::Input(col)) if col == inp.column
        ) || matches!(hovered_node, Some(FlowHover::Output));
        if inp.direct_weight.is_some() && inp.direct_product.abs() >= 1e-9_f64 {
            paint_bezier_fiber(
                &painter,
                anchor,
                sum_left_for(anchor.y),
                inp.direct_product,
                max_fiber_mag,
                true,
                spot_scale(direct_conn, 1.0_f32),
                pos_ink,
                neg_ink,
                p.muted,
            );
        }
        for &(uid, _, prod) in &inp.hidden_links {
            if let Some(&(ucenter, firing)) = unit_center_map.get(&uid) {
                if firing && prod.abs() >= 1e-9_f64 {
                    let conn = matches!(
                        hovered_node,
                        Some(FlowHover::Input(col)) if col == inp.column
                    ) || matches!(
                        hovered_node,
                        Some(FlowHover::Unit(u)) if u == uid
                    ) || matches!(hovered_node, Some(FlowHover::Output));
                    paint_bezier_fiber(
                        &painter,
                        anchor,
                        ucenter - egui::vec2(MEDALLION_R, 0.0_f32),
                        prod,
                        max_fiber_mag,
                        true,
                        spot_scale(conn, 1.0_f32),
                        pos_ink,
                        neg_ink,
                        p.muted,
                    );
                }
            }
        }
    }
    if let Some(ov_anchor) = overflow_in_anchor {
        let ov_direct: f64 = overflow_inputs.iter().map(|i| i.direct_product).sum();
        let has_ov_direct = overflow_inputs.iter().any(|i| i.direct_weight.is_some());
        let ov_direct_conn =
            matches!(hovered_node, Some(FlowHover::OverflowInput | FlowHover::Output));
        if has_ov_direct {
            paint_bezier_fiber(
                &painter,
                ov_anchor,
                sum_left_for(ov_anchor.y),
                ov_direct,
                max_fiber_mag,
                ov_direct.abs() >= 1e-9_f64,
                spot_scale(ov_direct_conn, 0.75_f32),
                pos_ink,
                neg_ink,
                p.muted,
            );
        }
        for (&uid, &(ucenter, firing)) in &unit_center_map {
            let mut linked = false;
            let mut sum_prod = 0.0_f64;
            for inp in &overflow_inputs {
                for &(target, _, prod) in &inp.hidden_links {
                    if target == uid {
                        linked = true;
                        sum_prod += prod;
                    }
                }
            }
            if linked {
                let conn = matches!(hovered_node, Some(FlowHover::OverflowInput))
                    || matches!(hovered_node, Some(FlowHover::Unit(u)) if u == uid)
                    || (firing && matches!(hovered_node, Some(FlowHover::Output)));
                paint_bezier_fiber(
                    &painter,
                    ov_anchor,
                    ucenter - egui::vec2(MEDALLION_R, 0.0_f32),
                    sum_prod,
                    max_fiber_mag,
                    firing && sum_prod.abs() >= 1e-9_f64,
                    spot_scale(conn, 0.75_f32),
                    pos_ink,
                    neg_ink,
                    p.muted,
                );
            }
        }
    }
    if bias.abs() >= 1e-9_f64 {
        paint_bezier_fiber(
            &painter,
            egui::pos2(bias_rect.right(), bias_rect.center().y),
            sum_left_for(bias_rect.center().y),
            bias,
            max_fiber_mag,
            true,
            spot_scale(bias_conn, 1.0_f32),
            pos_ink,
            neg_ink,
            p.muted,
        );
    }
    for (u, &ucenter) in shown_units.iter().zip(unit_centers.iter()) {
        if u.is_firing() && u.contribution.abs() >= 1e-9_f64 {
            let conn = matches!(hovered_node, Some(FlowHover::Unit(uid)) if uid == u.unit)
                || hovered_input_units.contains(&u.unit)
                || matches!(hovered_node, Some(FlowHover::Output));
            paint_bezier_fiber(
                &painter,
                ucenter + egui::vec2(MEDALLION_R, 0.0_f32),
                sum_left_for(ucenter.y),
                u.contribution,
                max_fiber_mag,
                true,
                spot_scale(conn, 1.0_f32),
                pos_ink,
                neg_ink,
                p.muted,
            );
        }
    }
    if let Some(ov_u_rect) = overflow_u_rect {
        let ov_contrib: f64 = overflow_units.iter().map(|u| u.contribution).sum();
        let conn = matches!(hovered_node, Some(FlowHover::OverflowUnit | FlowHover::Output));
        paint_bezier_fiber(
            &painter,
            egui::pos2(ov_u_rect.right(), ov_u_rect.center().y),
            sum_left_for(ov_u_rect.center().y),
            ov_contrib,
            max_fiber_mag,
            ov_contrib.abs() >= 1e-9_f64,
            spot_scale(conn, 0.80_f32),
            pos_ink,
            neg_ink,
            p.muted,
        );
    }

    // Connecting stem from Σ → tanh capsule into the luminous output orb
    let out_ink = if out_val < -1e-9_f64 {
        neg_ink
    } else if out_val > 1e-9_f64 {
        pos_ink
    } else {
        p.muted
    };
    let stem_start = egui::pos2(cap_rect.right(), cy);
    let stem_end = egui::pos2(orb_center.x - orb_r - 1.5_f32, cy);
    painter.line_segment(
        [stem_start, stem_end],
        Stroke::new(2.0_f32, out_ink.gamma_multiply(0.85_f32)),
    );
    painter.line_segment(
        [stem_end, stem_end + egui::vec2(-4.5_f32, -3.0_f32)],
        Stroke::new(1.5_f32, out_ink),
    );
    painter.line_segment(
        [stem_end, stem_end + egui::vec2(-4.5_f32, 3.0_f32)],
        Stroke::new(1.5_f32, out_ink),
    );

    // Pass 3: crisp nodes on top of fiber endpoints
    // Left column: input rows
    if shown_inputs.is_empty() && overflow_inputs.is_empty() {
        painter.text(
            egui::pos2(left_x, cy),
            egui::Align2::LEFT_CENTER,
            "No weighted inputs",
            FontId::proportional(11.0_f32),
            p.muted,
        );
    } else {
        let pill_w = if compact { 42.0_f32 } else { 48.0_f32 };
        let pill_h = 17.0_f32;
        for (inp, &anchor) in shown_inputs.iter().zip(input_positions.iter()) {
            let y = anchor.y;
            let prod = inp.display_product();
            let row_hue = if prod > 1e-9_f64 {
                TEAL
            } else if prod < -1e-9_f64 {
                theme::ACCENT
            } else {
                p.muted
            };
            let row_ink = if prod > 1e-9_f64 {
                pos_ink
            } else if prod < -1e-9_f64 {
                neg_ink
            } else {
                p.muted
            };
            let dot_pos = egui::pos2(left_x + 4.5_f32, y);
            if inp.known {
                painter.circle_filled(dot_pos, 3.2_f32, row_ink);
            } else {
                painter.circle_filled(dot_pos, 3.0_f32, p.field);
                painter.circle_stroke(dot_pos, 3.0_f32, Stroke::new(1.2_f32, p.muted));
            }
            let pill_rect = egui::Rect::from_min_max(
                egui::pos2(left_end_x - pill_w, y - pill_h * 0.5_f32),
                egui::pos2(left_end_x, y + pill_h * 0.5_f32),
            );
            let pill_fill = if prod.abs() >= 1e-9_f64 {
                p.wash(row_hue)
            } else {
                p.panel
            };
            let pill_text_ink = p.ink_on(row_hue, pill_fill);
            let pill_stroke = if prod.abs() >= 1e-9_f64 {
                pill_text_ink.gamma_multiply(0.45_f32)
            } else {
                p.border.gamma_multiply(0.75_f32)
            };
            painter.rect(
                pill_rect,
                egui::CornerRadius::same(8),
                pill_fill,
                Stroke::new(0.8_f32, pill_stroke),
                egui::StrokeKind::Inside,
            );
            painter.text(
                pill_rect.center(),
                egui::Align2::CENTER_CENTER,
                format_signed_short(prod),
                FontId::monospace(10.0_f32),
                pill_text_ink,
            );

            let label_left = left_x + 12.0_f32;
            let label_max_w = (pill_rect.left() - label_left - 5.0_f32).max(20.0_f32);
            let label_color = if inp.known { p.text } else { p.muted };
            let galley = egui::WidgetText::from(
                RichText::new(inp.short_label())
                    .size(if compact { 10.5_f32 } else { 11.5_f32 })
                    .color(label_color),
            )
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                label_max_w,
                egui::TextStyle::Small,
            );
            painter.galley(
                egui::pos2(label_left, y - galley.size().y * 0.5_f32),
                galley,
                label_color,
            );

            let hit = egui::Rect::from_min_max(
                egui::pos2(left_x, y - 9.0_f32),
                egui::pos2(left_end_x, y + 9.0_f32),
            );
            ui.interact(hit, ui.id().with(("flow-in", inp.column)), egui::Sense::hover())
                .on_hover_text(inp.hover_summary());
        }
        if let Some(ov_anchor) = overflow_in_anchor {
            let ov_rect = egui::Rect::from_min_max(
                egui::pos2(left_x, ov_anchor.y - 8.0_f32),
                egui::pos2(left_end_x, ov_anchor.y + 8.0_f32),
            );
            painter.rect(
                ov_rect,
                egui::CornerRadius::same(8),
                p.panel,
                Stroke::new(0.8_f32, p.border),
                egui::StrokeKind::Inside,
            );
            let more_label = if overflow_inputs.len() == 1 {
                "+1 more input".to_owned()
            } else {
                format!("+{} more inputs", overflow_inputs.len())
            };
            painter.text(
                ov_rect.center(),
                egui::Align2::CENTER_CENTER,
                more_label,
                FontId::proportional(10.0_f32),
                p.muted,
            );
            let tip = overflow_inputs
                .iter()
                .map(|i| {
                    format!(
                        "{} ({}) · w·x = {:+.4}",
                        title(&i.axis),
                        i.channel,
                        i.display_product()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            ui.interact(ov_rect, ui.id().with("flow-more-in"), egui::Sense::hover())
                .on_hover_text(tip);
        }
    }

    // Center column: Bias pill
    let bias_hue = if bias > 1e-9_f64 {
        TEAL
    } else if bias < -1e-9_f64 {
        theme::ACCENT
    } else {
        p.muted
    };
    let bias_fill = if bias.abs() >= 1e-9_f64 {
        p.wash(bias_hue)
    } else {
        p.panel
    };
    let bias_ink = p.ink_on(bias_hue, bias_fill);
    painter.rect(
        bias_rect,
        egui::CornerRadius::same(9),
        bias_fill,
        Stroke::new(
            1.0_f32,
            if bias.abs() >= 1e-9_f64 {
                bias_ink.gamma_multiply(0.65_f32)
            } else {
                p.border
            },
        ),
        egui::StrokeKind::Inside,
    );
    painter.text(
        bias_rect.center(),
        egui::Align2::CENTER_CENTER,
        bias_text,
        FontId::monospace(10.0_f32),
        bias_ink,
    );
    ui.interact(bias_rect, ui.id().with("flow-bias"), egui::Sense::hover())
        .on_hover_text(format!("Output bias = {bias:+.5}"));

    // Center column: Hidden unit ReLU medallions (r = 13.0_f32)
    for (u, &ucenter) in shown_units.iter().zip(unit_centers.iter()) {
        let unit_num = u.unit + 1;
        if u.is_firing() {
            painter.circle_filled(
                ucenter,
                MEDALLION_R + 4.5_f32,
                purple_ink.gamma_multiply(0.14_f32),
            );
            painter.circle_filled(
                ucenter,
                MEDALLION_R + 2.0_f32,
                purple_ink.gamma_multiply(0.24_f32),
            );
            let fill = p
                .panel
                .lerp_to_gamma(PURPLE, if dark { 0.20_f32 } else { 0.11_f32 });
            painter.circle_filled(ucenter, MEDALLION_R, fill);
            painter.circle_stroke(ucenter, MEDALLION_R, Stroke::new(1.6_f32, purple_ink));
            painter.text(
                ucenter,
                egui::Align2::CENTER_CENTER,
                format!("h{unit_num}"),
                FontId::monospace(if unit_num >= 100 { 10.0_f32 } else { 10.5_f32 }),
                p.ink_on(p.text, fill),
            );
        } else {
            let dormant_fill = p.field.lerp_to_gamma(p.panel, 0.55_f32);
            painter.circle_filled(ucenter, MEDALLION_R, dormant_fill);
            widgets::paint_dashed_circle(
                &painter,
                ucenter,
                MEDALLION_R,
                Stroke::new(1.1_f32, p.muted.gamma_multiply(0.70_f32)),
                12,
            );
            painter.text(
                ucenter,
                egui::Align2::CENTER_CENTER,
                format!("h{unit_num}"),
                FontId::monospace(10.0_f32),
                p.ink_on(p.muted, dormant_fill),
            );
        }
        let hit = egui::Rect::from_center_size(ucenter, egui::Vec2::splat(MEDALLION_R * 2.2_f32));
        ui.interact(hit, ui.id().with(("flow-unit", u.unit)), egui::Sense::hover())
            .on_hover_text(format!(
                "Hidden h{unit_num} · {}\nBias {:+.4} · Sum {:+.4} · ReLU {:.4}\nOutput weight {:+.4} → Contribution {:+.5}",
                u.status_label(),
                u.bias,
                u.preactivation,
                u.activation,
                u.output_weight,
                u.contribution
            ));
    }
    if let Some(ov_u_rect) = overflow_u_rect {
        painter.rect(
            ov_u_rect,
            egui::CornerRadius::same(8),
            p.panel,
            Stroke::new(0.8_f32, p.border),
            egui::StrokeKind::Inside,
        );
        let more_units = if overflow_units.len() == 1 {
            "+1 unit".to_owned()
        } else {
            format!("+{} units", overflow_units.len())
        };
        painter.text(
            ov_u_rect.center(),
            egui::Align2::CENTER_CENTER,
            more_units,
            FontId::monospace(10.0_f32),
            p.muted,
        );
        let tip = overflow_units
            .iter()
            .map(|u| {
                format!(
                    "Hidden h{} · {} · contribution {:+.4}",
                    u.unit + 1,
                    u.status_label(),
                    u.contribution
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        ui.interact(ov_u_rect, ui.id().with("flow-more-u"), egui::Sense::hover())
            .on_hover_text(tip);
    }

    // Right column: Σ → tanh capsule
    let saturated = at_limit || preactivation.abs() >= 2.0_f64;
    let cap_stroke = if saturated {
        Stroke::new(1.3_f32, amber_ink.gamma_multiply(0.85_f32))
    } else {
        Stroke::new(1.1_f32, p.border)
    };
    painter.rect(
        cap_rect,
        egui::CornerRadius::same(13),
        p.panel,
        cap_stroke,
        egui::StrokeKind::Inside,
    );
    painter.text(
        cap_rect.center(),
        egui::Align2::CENTER_CENTER,
        if compact { "Σ→tanh" } else { "Σ → tanh" },
        FontId::monospace(if compact { 10.0_f32 } else { 10.5_f32 }),
        p.text,
    );
    ui.interact(cap_rect, ui.id().with("flow-sum"), egui::Sense::hover())
        .on_hover_text(format!(
            "Preactivation Σ = {:+.5}\nBias {:+.5} + Direct {:+.5} + Hidden {:+.5}\ntanh(Σ) = {:+.5}",
            preactivation, bias, direct_total, hidden_total, out_val
        ));

    // Right column: Luminous bipolar output orb
    let mag = (out_val.abs() as f32).clamp(0.0_f32, 1.0_f32);
    painter.circle_filled(
        orb_center,
        orb_r + 7.0_f32,
        out_ink.gamma_multiply(0.08_f32 + 0.10_f32 * mag),
    );
    painter.circle_filled(
        orb_center,
        orb_r + 3.5_f32,
        out_ink.gamma_multiply(0.14_f32 + 0.14_f32 * mag),
    );
    let orb_fill = p.panel.lerp_to_gamma(
        out_ink,
        if dark {
            0.15_f32 + 0.11_f32 * mag
        } else {
            0.09_f32 + 0.08_f32 * mag
        },
    );
    painter.circle_filled(orb_center, orb_r, orb_fill);
    painter.circle_stroke(orb_center, orb_r, Stroke::new(1.8_f32, out_ink));
    let orb_label = if compact {
        format!("{out_val:+.2}")
    } else {
        format!("{out_val:+.3}")
    };
    painter.text(
        orb_center,
        egui::Align2::CENTER_CENTER,
        orb_label,
        FontId::monospace(10.0_f32),
        p.ink_on(p.text, orb_fill),
    );
    let orb_hit = egui::Rect::from_center_size(orb_center, egui::Vec2::splat((orb_r + 4.0_f32) * 2.0_f32));
    ui.interact(orb_hit, ui.id().with("flow-out"), egui::Sense::hover())
        .on_hover_text(format!(
            "Inclination output = {out_val:+.5}\ntanh({preactivation:+.5}) = {out_val:+.5}"
        ));
}

fn decomposition_waterfall(
    ui: &mut Ui,
    bias: f64,
    direct: f64,
    hidden: f64,
    preactivation: f64,
    output_value: f64,
    tanh_at_limit: bool,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let pos_ink = p.ink(TEAL);
    let neg_ink = p.ink(theme::ACCENT);
    let amber_ink = p.amber;
    let saturated = tanh_at_limit || preactivation.abs() >= 2.0_f64;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0_f32;
        let cue_w = if saturated { 88.0_f32 } else { 0.0_f32 };
        let bar_w =
            (ui.available_width() - if saturated { cue_w + 6.0_f32 } else { 0.0_f32 }).max(80.0_f32);
        let bar_h = 31.0_f32;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(bar_w, bar_h), egui::Sense::hover());
        let painter = ui.painter_at(rect);

        let plot_top = rect.top() + 2.0_f32;
        let plot_bot = rect.bottom() - 11.5_f32;
        let plot_cy = (plot_top + plot_bot) * 0.5_f32;
        let tick_lbl_y = rect.bottom() - 5.5_f32;

        painter.rect_filled(rect, egui::CornerRadius::same(6), p.field);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(6),
            Stroke::new(
                1.0_f32,
                if saturated {
                    amber_ink.gamma_multiply(0.55_f32)
                } else {
                    p.border
                },
            ),
            egui::StrokeKind::Inside,
        );

        let s0 = 0.0_f64;
        let s1 = s0 + bias;
        let s2 = s1 + direct;
        let s3 = s2 + hidden;
        let max_abs = [s1.abs(), s2.abs(), s3.abs(), preactivation.abs(), 1.0_f64]
            .into_iter()
            .filter(|v| v.is_finite())
            .fold(1.0_f64, f64::max);
        let scale = max_abs * 1.15_f64;
        let pad_x = 12.0_f32;
        let half_span = (rect.width() * 0.5_f32 - pad_x).max(12.0_f32);
        let x_of = |v: f64| -> f32 {
            let norm = if v.is_finite() {
                (v / scale).clamp(-1.0_f64, 1.0_f64) as f32
            } else {
                0.0_f32
            };
            rect.center().x + norm * half_span
        };

        // Subtle amber saturation regions beyond |preactivation| >= 2.0
        if scale > 2.0_f64 {
            let neg_sat_x = x_of(-2.0_f64);
            let pos_sat_x = x_of(2.0_f64);
            let left_zone = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 1.0_f32, rect.top() + 1.0_f32),
                egui::pos2(neg_sat_x, plot_bot),
            );
            let right_zone = egui::Rect::from_min_max(
                egui::pos2(pos_sat_x, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 1.0_f32, plot_bot),
            );
            let tint = amber_ink.gamma_multiply(if dark { 0.11_f32 } else { 0.09_f32 });
            painter.rect_filled(left_zone, egui::CornerRadius::same(4), tint);
            painter.rect_filled(right_zone, egui::CornerRadius::same(4), tint);
            for sx in [neg_sat_x, pos_sat_x] {
                painter.vline(
                    sx,
                    plot_top..=plot_bot,
                    Stroke::new(0.8_f32, amber_ink.gamma_multiply(0.45_f32)),
                );
            }
        }

        // Subtle horizontal baseline separating plot lanes from calibrated −1 / 0 / +1 ticks
        painter.hline(
            (rect.left() + 4.0_f32)..=(rect.right() - 4.0_f32),
            plot_bot,
            Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.85_f32)),
        );

        // Crisp −1 / 0 / +1 scale ticks & labels
        let tick_ink = p.ink_on(p.muted, p.field);
        for (val, lbl) in [(-1.0_f64, "−1"), (0.0_f64, "0"), (1.0_f64, "+1")] {
            let tx = x_of(val);
            if val == 0.0_f64 {
                painter.vline(
                    tx,
                    plot_top..=(plot_bot + 1.5_f32),
                    Stroke::new(1.1_f32, tick_ink.gamma_multiply(0.75_f32)),
                );
            } else {
                painter.vline(
                    tx,
                    (plot_bot - 2.0_f32)..=(plot_bot + 1.5_f32),
                    Stroke::new(0.9_f32, tick_ink.gamma_multiply(0.65_f32)),
                );
            }
            let clamped_x = tx.clamp(rect.left() + 10.0_f32, rect.right() - 10.0_f32);
            painter.text(
                egui::pos2(clamped_x, tick_lbl_y),
                egui::Align2::CENTER_CENTER,
                lbl,
                FontId::monospace(8.5_f32),
                tick_ink,
            );
        }

        let paint_lane = |start: f64, end: f64, y0: f32, y1: f32, alpha: f32| {
            let delta = end - start;
            if delta.abs() < 1e-9_f64 {
                let x = x_of(start);
                painter.circle_filled(
                    egui::pos2(x, (y0 + y1) * 0.5_f32),
                    1.3_f32,
                    p.muted.gamma_multiply(0.50_f32),
                );
                return;
            }
            let xa = x_of(start);
            let xb = x_of(end);
            let (left_e, right_e) = if (xb - xa).abs() < 2.0_f32 {
                if delta >= 0.0_f64 {
                    (xa, xa + 2.0_f32)
                } else {
                    (xa - 2.0_f32, xa)
                }
            } else {
                (xa.min(xb), xa.max(xb))
            };
            let seg = egui::Rect::from_min_max(egui::pos2(left_e, y0), egui::pos2(right_e, y1));
            let seg_ink = if delta >= 0.0_f64 { pos_ink } else { neg_ink };
            painter.rect_filled(
                seg,
                egui::CornerRadius::same(2),
                seg_ink.gamma_multiply(alpha),
            );
        };

        // Collapse redundant zero-lane duplication when Direct == 0 && Hidden == 0
        if direct.abs() < 1e-9_f64 && hidden.abs() < 1e-9_f64 {
            paint_lane(s0, s1, plot_cy - 3.6_f32, plot_cy + 3.6_f32, 0.86_f32);
        } else {
            // Three stepped waterfall lanes: Bias (top), Direct (middle), Hidden (bottom)
            let lanes: [(f64, f64, f32, f32, f32); 3] = [
                (s0, s1, plot_top + 1.2_f32, plot_top + 4.8_f32, 0.78_f32),
                (s1, s2, plot_top + 6.4_f32, plot_top + 10.0_f32, 0.92_f32),
                (s2, s3, plot_top + 11.6_f32, plot_top + 15.2_f32, 0.88_f32),
            ];
            painter.vline(
                x_of(s1),
                (plot_top + 3.0_f32)..=(plot_top + 8.2_f32),
                Stroke::new(0.9_f32, p.muted.gamma_multiply(0.55_f32)),
            );
            painter.vline(
                x_of(s2),
                (plot_top + 8.2_f32)..=(plot_top + 13.4_f32),
                Stroke::new(0.9_f32, p.muted.gamma_multiply(0.55_f32)),
            );
            for (start, end, y0, y1, alpha) in lanes {
                paint_lane(start, end, y0, y1, alpha);
            }
        }

        // Preactivation Σ marker needle inside plot band
        let pre_x = x_of(preactivation);
        let pre_ink = if saturated {
            amber_ink
        } else if preactivation > 1e-9_f64 {
            pos_ink
        } else if preactivation < -1e-9_f64 {
            neg_ink
        } else {
            p.muted
        };
        painter.vline(pre_x, plot_top..=plot_bot, Stroke::new(1.8_f32, pre_ink));
        let d = 2.8_f32;
        let cap = vec![
            egui::pos2(pre_x, plot_cy - d),
            egui::pos2(pre_x + d, plot_cy),
            egui::pos2(pre_x, plot_cy + d),
            egui::pos2(pre_x - d, plot_cy),
        ];
        painter.add(egui::Shape::convex_polygon(
            cap,
            pre_ink,
            Stroke::new(0.8_f32, p.panel),
        ));

        response.on_hover_text(format!(
            "Signed Preactivation Waterfall (0 → Σ)\n1. Bias:   {s0:+.5} → {s1:+.5} ({bias:+.5})\n2. Direct: {s1:+.5} → {s2:+.5} ({direct:+.5})\n3. Hidden: {s2:+.5} → {s3:+.5} ({hidden:+.5})\nΣ preactivation = {preactivation:+.5} → tanh = {output_value:+.5}"
        ));

        if saturated {
            let (cue_rect, cue_resp) =
                ui.allocate_exact_size(egui::vec2(cue_w, bar_h), egui::Sense::hover());
            let cue_fill = p
                .panel
                .lerp_to_gamma(p.ink(p.amber), if dark { 0.16_f32 } else { 0.10_f32 });
            let cue_ink = p.ink_on(p.amber, cue_fill);
            let cue_painter = ui.painter();
            cue_painter.rect(
                cue_rect,
                egui::CornerRadius::same(6),
                cue_fill,
                Stroke::new(0.9_f32, cue_ink.gamma_multiply(0.55_f32)),
                egui::StrokeKind::Inside,
            );
            cue_painter.text(
                cue_rect.center(),
                egui::Align2::CENTER_CENTER,
                if tanh_at_limit {
                    "● tanh limit"
                } else {
                    "● tanh sat."
                },
                FontId::monospace(10.0_f32),
                cue_ink,
            );
            cue_resp.on_hover_text(if tanh_at_limit {
                format!(
                    "tanh({preactivation:+.5}) reached its numerical saturation limit ({output_value:+.5})."
                )
            } else {
                format!(
                    "High preactivation (|Σ| = {:.2}) compresses into the tanh saturation shoulder ({output_value:+.5}).",
                    preactivation.abs()
                )
            });
        }
    });
}

fn input_terms(ui: &mut Ui, terms: &[Value]) {
    let max_abs = terms
        .iter()
        .filter_map(|t| t["product"].as_f64().map(f64::abs))
        .filter(|v| v.is_finite())
        .fold(0.25_f64, f64::max);
    let p = theme::palette(ui);
    let pos_ink = p.ink(TEAL);
    let neg_ink = p.ink(theme::ACCENT);

    egui::Grid::new(ui.id().with("path-input-terms"))
        .min_col_width(0.0_f32)
        .spacing([10.0_f32, 4.0_f32])
        .striped(true)
        .show(ui, |ui| {
            ui.label(design::caption("Feature", p.muted));
            ui.label(design::caption("Channel", p.muted));
            ui.label(design::caption("Flow", p.muted));
            ui.label(design::caption("Weight", p.muted));
            ui.label(design::caption("Input", p.muted));
            ui.label(design::caption("Product", p.muted));
            ui.end_row();
            for t in terms {
                let known = t["known"] == true;
                let state = if known { "known" } else { "unknown" };
                let weight = t["weight"].as_f64().unwrap_or_default();
                let input = t["input"].as_f64().unwrap_or_default();
                let product = t["product"].as_f64().unwrap_or_default();
                let eq_color = if product > 1e-9_f64 {
                    pos_ink
                } else if product < -1e-9_f64 {
                    neg_ink
                } else {
                    p.muted
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(
                        RichText::new(if known { "●" } else { "○" })
                            .size(11.0_f32)
                            .color(if known { pos_ink } else { p.muted }),
                    )
                    .on_hover_text(if known {
                        "Appraisal feature known"
                    } else {
                        "Appraisal feature unknown (input = 0)"
                    });
                    ui.label(
                        RichText::new(title(s(t, "axis")))
                            .size(12.0_f32)
                            .color(if known { p.text } else { p.muted }),
                    )
                    .on_hover_text(format!("Column {} · {state}", t["column"]));
                });
                ui.label(
                    RichText::new(format!("{} · {state}", s(t, "channel")))
                        .size(11.0_f32)
                        .color(p.muted),
                );
                term_micro_bar(ui, product, max_abs);
                ui.label(
                    RichText::new(format!("{weight:+.4}"))
                        .monospace()
                        .size(11.5_f32)
                        .color(p.text),
                )
                .on_hover_text(t["weight"].to_string());
                ui.label(
                    RichText::new(format!("{input:+.4}"))
                        .monospace()
                        .size(11.5_f32)
                        .color(if known { p.text } else { p.muted }),
                )
                .on_hover_text(t["input"].to_string());
                ui.label(design::mono_bold(format!("{product:+.4}"), 11.5_f32).color(eq_color))
                .on_hover_text(format!("{} × {} = {}", t["weight"], t["input"], t["product"]));
                ui.end_row();
            }
        });
}

fn term_micro_bar(ui: &mut Ui, product: f64, max_abs: f64) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(36.0_f32, 12.0_f32), egui::Sense::hover());
    let bar = egui::Rect::from_center_size(rect.center(), egui::vec2(36.0_f32, 6.0_f32));
    let p = theme::palette(ui);
    let painter = ui.painter();
    let center = bar.center();
    painter.rect_filled(bar, egui::CornerRadius::same(3), p.field);
    painter.rect_stroke(
        bar,
        egui::CornerRadius::same(3),
        Stroke::new(0.6_f32, p.border.gamma_multiply(0.80_f32)),
        egui::StrokeKind::Inside,
    );
    if product.is_finite() && product.abs() > 1e-9_f64 {
        let half_w = (bar.width() * 0.5_f32 - 1.5_f32).max(1.0_f32);
        let frac = (product.abs() / max_abs.max(1e-6_f64)).clamp(0.0_f64, 1.0_f64) as f32;
        let span = (frac * half_w).max(1.5_f32);
        let (x0, x1) = if product >= 0.0_f64 {
            (center.x, center.x + span)
        } else {
            (center.x - span, center.x)
        };
        let fill = egui::Rect::from_min_max(
            egui::pos2(x0, bar.top() + 1.0_f32),
            egui::pos2(x1, bar.bottom() - 1.0_f32),
        );
        painter.rect_filled(
            fill,
            egui::CornerRadius::same(2),
            if product >= 0.0_f64 {
                p.ink(TEAL)
            } else {
                p.ink(theme::ACCENT)
            },
        );
    }
    painter.vline(
        center.x,
        bar.y_range(),
        Stroke::new(1.0_f32, p.muted.gamma_multiply(0.75_f32)),
    );
    response.on_hover_text(format!("Signed contribution w·x = {product:+.5}"));
}
