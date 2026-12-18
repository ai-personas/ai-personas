//! Stage Canvas Column 2: Shared Work & Outcomes cards, agreements pills,
//! outcome rows, and readiness telemetry.
use super::super::super::{widgets, TEAL};
use super::super::{
    model::{clip, outcome_is_withdrawn, Node, OutcomeNode, StageModel, WorkNode},
    stream, Action, Actions, Focus, Tool, View,
};
use super::{lit_opacity, tooltips_allowed, LitSet, COL_INSET_X, CORAL_ISSUE};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{borrow::Cow, collections::BTreeMap};

const INDIGO_CONSENSUS: Color32 = Color32::from_rgb(142, 152, 232);
const MAX_OUTCOME_ROWS: usize = 6;

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_works_column<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    works: &[&'a WorkNode],
    col_rect: Rect,
    active_lit: &LitSet,
    has_focus: bool,
    hovered_node: Option<&Node>,
    time: f64,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    work_rects: &mut BTreeMap<&'a str, Rect>,
    outcome_anchors: &mut BTreeMap<&'a str, Pos2>,
    p: theme::Palette,
    dark: bool,
) {
    let card_w = (col_rect.width() - COL_INSET_X * 2.0_f32).max(80.0_f32);
    if works.is_empty() {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
            .show(ui, |ui| {
                ui.add_space(20.0_f32);
                egui::Frame::new()
                    .fill(p.panel.gamma_multiply(0.65_f32))
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(widgets::folio_shadow(dark))
                    .inner_margin(Margin::symmetric(14, 14))
                    .show(ui, |ui| {
                        ui.set_min_width((card_w - 30.0_f32).max(60.0_f32));
                        ui.label(design::semibold("No active work yet", 14.5_f32).color(p.text));
                        ui.add_space(3.0_f32);
                        ui.label(
                            RichText::new("Give the ensemble a brief so personas converge here.")
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                        ui.add_space(8.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            if theme::primary_btn(ui, "+ Brief").clicked() {
                                actions.push(Action::NewBrief);
                            }
                            if theme::tinted_btn(ui, "+ Evening Tea", p.amber).clicked() {
                                actions.push(Action::NewConversation);
                            }
                        });
                    });
            });
        return;
    }

    // Center 1-2 work cards vertically so the Work prism sits gracefully across from Personas.
    let height_key = ui.id().with((
        "col2-works-content-h",
        works.first().map(|w| w.id.as_str()),
        works.len(),
        card_w as i32,
    ));
    let can_center = works.len() <= 2 && col_rect.height() > 260.0_f32;
    let prev_measured = if can_center {
        ui.ctx().data(|d| d.get_temp::<f32>(height_key))
    } else {
        None
    };
    let top_pad = if can_center {
        match prev_measured {
            Some(content_h) if content_h > 20.0_f32 && content_h < col_rect.height() - 24.0_f32 => {
                ((col_rect.height() - content_h) * 0.42_f32).clamp(0.0_f32, col_rect.height() * 0.30_f32)
            }
            Some(_) => 0.0_f32,
            None => {
                if works.len() == 1 {
                    (col_rect.height() * 0.16_f32).clamp(12.0_f32, 92.0_f32)
                } else {
                    12.0_f32
                }
            }
        }
    } else {
        0.0_f32
    };

    egui::ScrollArea::vertical()
        .id_salt("stage-works")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                .show(ui, |ui| {
                    ui.set_min_width(card_w);
                    if top_pad > 0.5_f32 {
                        ui.add_space(top_pad);
                    }
                    let start_y = ui.cursor().min.y;
                    ui.spacing_mut().item_spacing.y = 12.0_f32;
                    for &work in works {
                        let card_rect = paint_work_card(
                            ui,
                            view,
                            work,
                            card_w,
                            col_rect,
                            active_lit,
                            has_focus,
                            hovered_node,
                            time,
                            focus,
                            actions,
                            next_hovered,
                            outcome_anchors,
                            p,
                            dark,
                        );
                        if card_rect.intersects(col_rect) {
                            let vis_top = card_rect.top().max(col_rect.top());
                            let vis_bottom = card_rect.bottom().min(col_rect.bottom());
                            if vis_bottom > vis_top + 4.0_f32 {
                                let inset = 12.0_f32.min((vis_bottom - vis_top) * 0.5_f32);
                                let anchor_y = card_rect
                                    .center()
                                    .y
                                    .clamp(vis_top + inset, vis_bottom - inset);
                                let anchor_rect = Rect::from_min_max(
                                    pos2(card_rect.left(), anchor_y),
                                    pos2(card_rect.right(), anchor_y),
                                );
                                work_rects.insert(work.id.as_str(), anchor_rect);
                            }
                        }
                    }
                    let content_h = (ui.cursor().min.y - start_y).max(0.0_f32);
                    if can_center {
                        let _ = design::update_layout_height_bounded(ui.ctx(), height_key, content_h);
                    }
                    ui.add_space(8.0_f32);
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_work_card<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    work: &'a WorkNode,
    card_w: f32,
    col_rect: Rect,
    active_lit: &LitSet,
    has_focus: bool,
    hovered_node: Option<&Node>,
    time: f64,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    outcome_anchors: &mut BTreeMap<&'a str, Pos2>,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let model = view.model;
    let selected = matches!(focus, Focus::Work(id) if id == &work.id);
    let hovered = matches!(hovered_node, Some(Node::Work(id)) if id == &work.id);
    let is_lit = active_lit.has_work(&work.id);
    let alpha = lit_opacity(dark, is_lit, active_lit.is_empty(), has_focus);
    let work_live = work.is_open()
        && work.members.iter().any(|m| {
            model
                .persona_in_work(m, &work.id)
                .is_some_and(|person| person.state.is_live())
        });

    let work_pending_invites =
        work.is_open() && work.members.is_empty() && !work.invited_members.is_empty();
    let work_unassigned = work.is_open()
        && work.members.is_empty()
        && work.invited_members.is_empty()
        && work.deliveries.is_empty();
    let base_fill = if work_pending_invites {
        p.panel
            .lerp_to_gamma(p.amber, if dark { 0.035_f32 } else { 0.025_f32 })
    } else if work.is_open() && !work_unassigned {
        p.panel.lerp_to_gamma(p.accent, if dark { 0.04_f32 } else { 0.03_f32 })
    } else {
        p.panel
    };
    let fill = if selected {
        p.panel.lerp_to_gamma(p.accent, if dark { 0.13_f32 } else { 0.08_f32 })
    } else if hovered {
        base_fill.lerp_to_gamma(p.hover, if dark { 0.55_f32 } else { 0.45_f32 })
    } else {
        base_fill
    };

    let live_breath = if work_live {
        0.55_f32 + 0.45_f32 * (((time * 2.5_f64).sin() as f32) * 0.5_f32 + 0.5_f32)
    } else {
        0.0_f32
    };
    let card_stroke = if selected {
        let col = p.ink_on(p.accent, fill);
        Stroke::new(1.5_f32, col)
    } else if hovered {
        let col = p.ink_on(p.accent, fill);
        Stroke::new(1.35_f32, col.gamma_multiply(0.82_f32))
    } else if work_live {
        let col = p
            .border
            .lerp_to_gamma(p.ink(TEAL), if dark { 0.62_f32 } else { 0.50_f32 });
        Stroke::new(1.3_f32, col.gamma_multiply(0.68_f32 + 0.32_f32 * live_breath))
    } else if is_lit && !active_lit.is_empty() {
        Stroke::new(1.2_f32, widgets::dual_border(p, dark, p.accent))
    } else {
        Stroke::new(1.0_f32, p.border)
    };

    let mut card_rect = Rect::NOTHING;
    ui.scope(|ui| {
        if alpha < 0.99_f32 {
            ui.multiply_opacity(alpha);
        }
        let inner_margin = if card_w < 204.0_f32 {
            Margin::symmetric(10, 9)
        } else {
            Margin::symmetric(13, 11)
        };
        let inner_w = (card_w - f32::from(inner_margin.left + inner_margin.right) - 2.0_f32).max(60.0_f32);
        let corner = CornerRadius::same(12);
        let mut work_clicked = false;
        let mut work_hovered = false;
        let mut any_outcome_hovered = false;
        let mut outcome_row_ys: Vec<(&'a str, f32)> = Vec::new();

        let frame_resp = egui::Frame::new()
            .fill(fill)
            .stroke(card_stroke)
            .corner_radius(corner)
            .shadow(widgets::folio_shadow(dark))
            .inner_margin(inner_margin)
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.y = 6.0_f32;

                // Clickable top zone: status pill + optional consensus pill + counts + editorial Work title
                let mut agree_pill_rect: Option<Rect> = None;
                let header_resp = ui
                    .vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 5.0_f32;

                        let (phase_label, phase_tone): (Cow<'static, str>, Color32) = if work_live {
                            (Cow::Borrowed("LIVE"), TEAL)
                        } else if work_pending_invites {
                            (
                                Cow::Owned(format!("{} INVITED", work.invited_members.len())),
                                p.amber,
                            )
                        } else if work_unassigned {
                            (Cow::Borrowed("UNASSIGNED"), p.muted)
                        } else if work.is_open() {
                            (Cow::Borrowed("OPEN"), theme::GREEN)
                        } else {
                            (Cow::Borrowed("DISSOLVED"), p.muted)
                        };
                        let members_n = work.members.len();
                        let deliveries_n = work.deliveries.len();
                        let social_counts = work.is_social().then(|| {
                            let exchanges = if work.social_exchange_count == 1 {
                                "1 exchange".to_owned()
                            } else if work.social_exchange_count > 1 {
                                format!("{} exchanges", work.social_exchange_count)
                            } else {
                                "Quiet room".to_owned()
                            };
                            format!("{members_n} in room · {exchanges}")
                        });
                        let wide_threshold = if work.agreements.is_empty() {
                            if work.is_social() {
                                304.0_f32
                            } else {
                                265.0_f32
                            }
                        } else {
                            360.0_f32
                        };
                        let counts_text = if work.is_social() {
                            (inner_w >= wide_threshold
                                && (members_n > 0
                                    || work.social_exchange_count > 0
                                    || !work.invited_members.is_empty()))
                            .then(|| social_counts.clone())
                            .flatten()
                        } else {
                            (inner_w >= wide_threshold && (members_n > 0 || deliveries_n > 0)).then(
                                || {
                                    let p_word =
                                        if members_n == 1 { "persona" } else { "personas" };
                                    let d_word = if deliveries_n == 1 {
                                        "delivery"
                                    } else {
                                        "deliveries"
                                    };
                                    format!("{members_n} {p_word} · {deliveries_n} {d_word}")
                                },
                            )
                        };

                        // Row 1: LIVE / INVITED / OPEN / UNASSIGNED / DISSOLVED mono pill + optional TEA pill + agreements + counts
                        let wrap_agreements = !work.agreements.is_empty() && card_w < 210.0_f32;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            paint_work_phase_pill(
                                ui,
                                phase_label.as_ref(),
                                phase_tone,
                                work_live,
                                time,
                                p,
                                dark,
                            );
                            if work.is_social() {
                                paint_work_tag_pill(ui, "TEA", p.amber, p, dark);
                            }

                            if !work.agreements.is_empty() && !wrap_agreements {
                                agree_pill_rect = Some(paint_work_agreements_pill(ui, work, p, dark));
                            }

                            if let Some(ref counts) = counts_text {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(counts)
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(p.muted),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                });
                            }
                        });
                        if wrap_agreements {
                            ui.horizontal_wrapped(|ui| {
                                agree_pill_rect = Some(paint_work_agreements_pill(ui, work, p, dark));
                            });
                        }

                        // Row 2: Crisp wrapped Work Title in Inter SemiBold (`14.5pt`)
                        let title_text = if work.title.trim().is_empty() {
                            if work.is_social() {
                                "Evening Tea"
                            } else {
                                "Untitled work"
                            }
                        } else {
                            work.title.as_str()
                        };
                        ui.add(
                            egui::Label::new(design::semibold(title_text, 14.5_f32).color(p.text))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );

                        if work.is_social() && counts_text.is_none() {
                            if let Some(ref social_summary) = social_counts {
                                if members_n > 0
                                    || work.social_exchange_count > 0
                                    || !work.invited_members.is_empty()
                                {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(social_summary)
                                                .monospace()
                                                .size(10.2_f32)
                                                .color(p.muted),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                }
                            }
                        }

                        if !work.members.is_empty() || !work.invited_members.is_empty() {
                            paint_work_member_chips(ui, view, work, p, dark);
                        }

                        if work.is_social() {
                            if let Some((from, to, preview)) = &work.latest_social_exchange {
                                let preview_trimmed = preview.trim();
                                if !preview_trimmed.is_empty() {
                                    paint_social_exchange_preview(
                                        ui,
                                        model,
                                        view.root,
                                        from,
                                        to,
                                        preview_trimmed,
                                        inner_w,
                                        view.scope_work == Some(work.id.as_str()),
                                        p,
                                        dark,
                                    );
                                }
                            }
                        }
                    })
                    .response
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);

                let allow_tooltips = tooltips_allowed(ui, view);
                let pointer_on_agree = agree_pill_rect.is_some_and(|r| ui.rect_contains_pointer(r));
                let header_resp = if header_resp.hovered()
                    && allow_tooltips
                    && !pointer_on_agree
                    && !work.need.trim().is_empty()
                {
                    header_resp.on_hover_text(clip(&work.need, 360))
                } else {
                    header_resp
                };
                let mut agree_acted = false;
                let mut agree_hovered = false;
                if let Some(pill_rect) = agree_pill_rect {
                    let aresp = ui
                        .interact(
                            pill_rect,
                            ui.id().with(("work-agreements-pill", &work.id)),
                            Sense::click(),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand);
                    let aresp = if aresp.hovered() {
                        agree_hovered = true;
                        if allow_tooltips {
                            aresp.on_hover_text(format_work_agreements_tooltip(work))
                        } else {
                            aresp
                        }
                    } else {
                        aresp
                    };
                    if aresp.clicked() {
                        *focus = Focus::Work(work.id.clone());
                        actions.push(Action::OpenTool(Tool::Agreements));
                        agree_acted = true;
                    }
                }
                if header_resp.hovered() || agree_hovered {
                    work_hovered = true;
                }
                if !agree_acted && header_resp.clicked() {
                    work_clicked = true;
                }

                // Row 3: Outcomes Breakdown inside the Work card
                if !work.outcomes.is_empty() {
                    ui.add_space(2.0_f32);
                    let rule_y = ui.cursor().min.y;
                    let rule_x0 = ui.cursor().left();
                    ui.painter().hline(
                        rule_x0..=rule_x0 + inner_w,
                        rule_y,
                        Stroke::new(0.75_f32, p.hairline),
                    );
                    ui.add_space(5.0_f32);

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let outcomes_hdr = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "OUTCOMES ({}/{})",
                                        work.outcomes_complete,
                                        work.outcomes_active
                                    ))
                                    .monospace()
                                    .size(10.0_f32)
                                    .extra_letter_spacing(0.85_f32)
                                    .color(p.muted),
                                )
                                .sense(Sense::click())
                                .selectable(false),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if outcomes_hdr.hovered() {
                            work_hovered = true;
                        }
                        if outcomes_hdr.clicked() {
                            work_clicked = true;
                        }
                        if work.outcomes_unowned > 0 {
                            let badge_txt = if work.outcomes_unowned == 1 {
                                "⚠ unowned".to_owned()
                            } else {
                                format!("⚠ {} unowned", work.outcomes_unowned)
                            };
                            paint_work_tag_pill(ui, &badge_txt, CORAL_ISSUE, p, dark);
                        }
                    });

                    ui.spacing_mut().item_spacing.y = 2.5_f32;
                    for outcome_ref in work.outcomes.iter().take(MAX_OUTCOME_ROWS) {
                        let Some(outcome) = model.outcome(outcome_ref) else {
                            continue;
                        };
                        let (row_hovered, row_rect) = paint_outcome_row(
                            ui,
                            view,
                            outcome,
                            inner_w,
                            active_lit,
                            time,
                            focus,
                            next_hovered,
                            p,
                            dark,
                        );
                        outcome_row_ys.push((outcome.reference.as_str(), row_rect.center().y));
                        if row_hovered {
                            any_outcome_hovered = true;
                        }
                    }

                    if work.outcomes.len() > MAX_OUTCOME_ROWS {
                        let extra = work.outcomes.len().saturating_sub(MAX_OUTCOME_ROWS);
                        let more_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(format!("+{extra} more outcomes"))
                                        .size(10.5_f32)
                                        .color(p.muted),
                                )
                                .sense(Sense::click())
                                .selectable(false),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if more_resp.hovered() {
                            work_hovered = true;
                        }
                        if more_resp.clicked() {
                            work_clicked = true;
                        }
                    }
                }

                // Row 4: Verification / Readiness Bar
                if !work.deliveries.is_empty() {
                    ui.add_space(3.0_f32);
                    let foot_resp = ui
                        .vertical(|ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 4.0_f32;
                            paint_readiness_bar(ui, work, inner_w, p, dark);
                            paint_readiness_footer(ui, work, fill, p);
                        })
                        .response
                        .interact(Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand);
                    if foot_resp.hovered() {
                        work_hovered = true;
                    }
                    if foot_resp.clicked() {
                        work_clicked = true;
                    }
                }
            });

        card_rect = frame_resp.response.rect;

        // Record visible outcome-row left-edge anchors on the Work card for outcome-targeted Bézier strands
        for (oref, row_cy) in outcome_row_ys {
            if row_cy >= col_rect.top() + 4.0_f32 && row_cy <= col_rect.bottom() - 4.0_f32 {
                outcome_anchors.insert(oref, pos2(card_rect.left(), row_cy));
            }
        }

        let top_accent = if work_live {
            Some(p.border.lerp_to_gamma(TEAL, 0.55_f32 + 0.45_f32 * live_breath))
        } else {
            selected.then_some(p.accent)
        };
        design::specimen_card_chrome(ui.painter(), card_rect, 12.0_f32, top_accent, p, dark);

        if (work_hovered || frame_resp.response.hovered()) && !any_outcome_hovered {
            *next_hovered = Some(Node::Work(work.id.clone()));
        }
        if work_clicked {
            if selected {
                *focus = Focus::None;
            } else {
                *focus = Focus::Work(work.id.clone());
            }
        }
    });

    card_rect
}

fn short_member_name(label: &str) -> String {
    let trimmed = label.trim();
    let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
    clip(token, 10)
}

fn paint_member_status_chip(
    ui: &mut Ui,
    name: &str,
    dot_color: Color32,
    invited: bool,
    p: theme::Palette,
    dark: bool,
) {
    let fill = if invited {
        widgets::dual_wash(p, dark, p.amber)
    } else {
        p.field
    };
    let text_col = if invited {
        p.ink_on(p.amber, fill)
    } else {
        p.text.lerp_to_gamma(p.muted, 0.28_f32)
    };
    let border_col = if invited {
        text_col.gamma_multiply(0.55_f32)
    } else {
        p.hairline
    };
    let galley = WidgetText::from(RichText::new(name).size(9.6_f32).color(text_col)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + 17.0_f32, (sz.y + 3.0_f32).max(15.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(0.75_f32, border_col),
        StrokeKind::Inside,
    );
    let dot_c = pos2(rect.left() + 6.5_f32, rect.center().y);
    if invited {
        painter.circle_stroke(dot_c, 2.5_f32, Stroke::new(1.15_f32, text_col));
    } else {
        let dot_ink = p.ink_on(dot_color, fill);
        painter.circle_filled(dot_c, 2.6_f32, dot_ink);
    }
    painter.galley(
        pos2(rect.left() + 12.0_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        text_col,
    );
}

fn paint_work_member_chips(
    ui: &mut Ui,
    view: &View,
    work: &WorkNode,
    p: theme::Palette,
    dark: bool,
) {
    const MAX_CHIPS: usize = 6;
    let total = work.members.len() + work.invited_members.len();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
        let mut shown = 0usize;
        for mid in &work.members {
            if shown >= MAX_CHIPS {
                break;
            }
            let name = short_member_name(view.model.label(mid));
            paint_member_status_chip(ui, &name, view.color(mid), false, p, dark);
            shown += 1;
        }
        for mid in &work.invited_members {
            if shown >= MAX_CHIPS {
                break;
            }
            let name = short_member_name(view.model.label(mid));
            paint_member_status_chip(ui, &name, p.amber, true, p, dark);
            shown += 1;
        }
        if total > shown {
            let extra = total - shown;
            ui.add(
                egui::Label::new(
                    RichText::new(format!("+{extra}"))
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted),
                )
                .selectable(false),
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn paint_social_exchange_preview(
    ui: &mut Ui,
    model: &StageModel,
    root: &std::path::Path,
    from: &str,
    to: &str,
    preview: &str,
    width: f32,
    scoped: bool,
    p: theme::Palette,
    dark: bool,
) {
    let cleaned = stream::sanitize_single_line_preview(&stream::strip_workspace_prefixes(
        preview, root,
    ));
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return;
    }

    let bg = p
        .field
        .lerp_to_gamma(p.amber, if dark { 0.065_f32 } else { 0.04_f32 });
    let border = p.hairline.lerp_to_gamma(p.ink(p.amber), 0.35_f32);
    let accent = p.ink_on(p.amber, bg);
    let body_col = p.text.lerp_to_gamma(p.muted, 0.22_f32);
    let from_label = clip(model.label(from), 16);
    let prefix = if !to.trim().is_empty() && to != from {
        format!("{from_label} → {}: ", clip(model.label(to), 16))
    } else {
        format!("{from_label}: ")
    };

    let pad_left = 11.0_f32;
    let pad_right = 8.0_f32;
    let pad_y = 6.0_f32;
    let text_avail = (width - pad_left - pad_right).max(40.0_f32);
    let (max_rows, char_cap) = if scoped { (3, 240) } else { (2, 180) };
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = text_avail;
    job.wrap.max_rows = max_rows;
    job.wrap.overflow_character = Some('…');
    job.append(
        &prefix,
        0.0_f32,
        egui::TextFormat {
            font_id: FontId::proportional(11.0_f32),
            color: accent,
            ..Default::default()
        },
    );
    job.append(
        &clip(cleaned, char_cap),
        0.0_f32,
        egui::TextFormat {
            font_id: FontId::proportional(11.0_f32),
            color: body_col,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(job);
    let h = (galley.size().y + pad_y * 2.0_f32).max(26.0_f32);
    let (rect, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let box_clip = ui.clip_rect().intersect(rect);
    let painter = ui.painter().with_clip_rect(box_clip);
    painter.rect_filled(rect, CornerRadius::same(6), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(0.75_f32, border),
        StrokeKind::Inside,
    );
    let bar = Rect::from_min_max(
        pos2(rect.left() + 3.5_f32, rect.top() + 4.5_f32),
        pos2(rect.left() + 5.5_f32, rect.bottom() - 4.5_f32),
    );
    painter.rect_filled(bar, CornerRadius::same(1), accent.gamma_multiply(0.72_f32));
    // Strictly clip inner text well inside the frame border so long exchange tokens never overflow.
    let text_clip = box_clip.intersect(Rect::from_min_max(
        pos2(rect.left() + pad_left - 1.0_f32, rect.top() + 3.0_f32),
        pos2(
            (rect.right() - pad_right + 1.0_f32).max(rect.left() + pad_left + 1.0_f32),
            rect.bottom() - 3.0_f32,
        ),
    ));
    ui.painter().with_clip_rect(text_clip).galley(
        pos2(rect.left() + pad_left, rect.top() + pad_y),
        galley,
        body_col,
    );
}

fn paint_work_phase_pill(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    live: bool,
    time: f64,
    p: theme::Palette,
    dark: bool,
) {
    let fill = if tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, tone)
    };
    let ink = p.ink_on(tone, fill);
    let galley = WidgetText::from(
        design::mono_bold(label, 9.8_f32).extra_letter_spacing(0.7_f32),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = galley.size();
    let dot_space = 11.0_f32;
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + dot_space + 12.0_f32, (sz.y + 4.0_f32).max(17.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(0.8_f32, ink.gamma_multiply(if tone == p.muted { 0.28_f32 } else { 0.42_f32 })),
        StrokeKind::Inside,
    );

    let dot_center = pos2(rect.left() + 8.5_f32, rect.center().y);
    if live {
        let pulse = ((time * 3.0_f64).sin() * 0.5_f64 + 0.5_f64) as f32;
        painter.circle_filled(dot_center, 4.6_f32 + pulse * 1.4_f32, ink.gamma_multiply(0.22_f32));
        painter.circle_filled(dot_center, 3.0_f32, ink);
    } else if tone == p.muted {
        painter.circle_stroke(dot_center, 2.8_f32, Stroke::new(1.0_f32, ink));
    } else {
        painter.circle_filled(dot_center, 3.0_f32, ink);
    }
    painter.galley(
        pos2(rect.left() + dot_space + 5.0_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
}

fn paint_work_tag_pill(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let galley = WidgetText::from(
        design::mono_bold(label, 9.5_f32).extra_letter_spacing(0.5_f32),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + 11.0_f32, (sz.y + 3.0_f32).max(16.0_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(0.8_f32, ink.gamma_multiply(0.45_f32)),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
}

fn paint_work_agreements_pill(
    ui: &mut Ui,
    work: &WorkNode,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let has_active_current = work.agreements.iter().any(|a| a.is_active());
    let mut count = 0usize;
    let mut any_dissent = false;
    let mut all_endorsed = true;
    let mut total_endorsed = 0usize;
    let mut total_participants = 0usize;
    for a in &work.agreements {
        let in_cohort = if has_active_current {
            a.is_active()
        } else {
            !a.is_withdrawn()
        };
        if !in_cohort {
            continue;
        }
        count += 1;
        if a.dissented > 0 {
            any_dissent = true;
        }
        if !a.has_consensus() {
            all_endorsed = false;
        }
        total_endorsed += a.endorsed;
        total_participants += a.participants;
    }

    let (label, tone) = if count == 0 {
        (format!("{} withdrawn", work.agreements.len()), p.muted)
    } else if any_dissent {
        ("! dissent".to_owned(), CORAL_ISSUE)
    } else if all_endorsed {
        (format!("✓ {count} agreed"), theme::GREEN)
    } else if total_participants > 0 {
        (
            format!("{count} agree · {total_endorsed}/{total_participants}"),
            INDIGO_CONSENSUS,
        )
    } else if total_endorsed > 0 {
        (format!("{count} agree · {total_endorsed}"), INDIGO_CONSENSUS)
    } else {
        (format!("{count} agree"), INDIGO_CONSENSUS)
    };

    let galley = WidgetText::from(design::mono_bold(label, 9.8_f32))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = galley.size();
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + 12.0_f32, (sz.y + 4.0_f32).max(17.0_f32)),
        Sense::hover(),
    );
    let hovered = ui.rect_contains_pointer(rect);
    let base_fill = widgets::dual_wash(p, dark, tone);
    let fill = if hovered {
        base_fill.lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.08_f32 })
    } else {
        base_fill
    };
    let ink = p.ink_on(tone, fill);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(
            if hovered { 1.0_f32 } else { 0.8_f32 },
            ink.gamma_multiply(if hovered { 0.72_f32 } else { 0.42_f32 }),
        ),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        ink,
    );
    rect
}

fn format_work_agreements_tooltip(work: &WorkNode) -> String {
    let total = work.agreements.len();
    let withdrawn = work.agreements.iter().filter(|a| a.is_withdrawn()).count();
    let active = total.saturating_sub(withdrawn);
    let mut lines = Vec::with_capacity(total.min(6) + 2);
    let header = if withdrawn == 0 {
        let noun = if total == 1 { "agreement" } else { "agreements" };
        format!("{total} {noun}")
    } else if active == 0 {
        format!("{withdrawn} withdrawn")
    } else {
        format!("{active} active · {withdrawn} withdrawn")
    };
    lines.push(header);
    for a in work
        .agreements
        .iter()
        .filter(|a| !a.is_withdrawn())
        .chain(work.agreements.iter().filter(|a| a.is_withdrawn()))
        .take(6)
    {
        let title = if a.title.trim().is_empty() {
            a.reference.as_str()
        } else {
            a.title.as_str()
        };
        let mut counts = if a.is_withdrawn() {
            format!("(withdrawn · {} withdrew)", a.withdrew)
        } else {
            let mut c = if a.participants > 0 {
                format!("{}/{} endorsed", a.endorsed, a.participants)
            } else {
                format!("{} endorsed", a.endorsed)
            };
            if a.dissented > 0 {
                c.push_str(&format!(" · {} dissented", a.dissented));
            }
            if a.withdrew > 0 {
                c.push_str(&format!(" · {} withdrew", a.withdrew));
            }
            c
        };
        if !a.current_brief {
            counts.push_str(" · prior brief");
        }
        lines.push(format!("· {}: {counts}", clip(title, 54)));
    }
    if total > 6 {
        lines.push(format!("+{} more", total - 6));
    }
    lines.push("Click to open Work → Agreements".to_owned());
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn paint_outcome_row(
    ui: &mut Ui,
    view: &View,
    outcome: &OutcomeNode,
    width: f32,
    active_lit: &LitSet,
    time: f64,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> (bool, Rect) {
    let selected = matches!(focus, Focus::Outcome(r) if r == &outcome.reference);
    let outcome_lit = !active_lit.is_empty() && active_lit.has_outcome(&outcome.reference);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0_f32), Sense::click());
    let hovered = resp.hovered();

    let owner_col = if outcome.owner.is_empty() {
        p.muted
    } else {
        view.color(&outcome.owner)
    };
    let owner_persona = (!outcome.owner.is_empty())
        .then(|| view.model.persona_in_work(&outcome.owner, &outcome.work))
        .flatten();
    let owner_live = owner_persona.is_some_and(|person| person.state.is_live());
    let (glyph, use_owner_color, fallback_tone, state_tag) = outcome_state_visual(outcome, p);
    let is_withdrawn = outcome_is_withdrawn(outcome);
    let is_unowned_gap =
        !is_withdrawn && (outcome.ownership_state == "unowned" || outcome.owner.is_empty());
    let actively_advancing = !is_withdrawn
        && owner_live
        && owner_persona
            .is_some_and(|person| person.active_outcome_id.as_deref() == Some(outcome.reference.as_str()));
    let breath = if actively_advancing {
        0.50_f32 + 0.50_f32 * (((time * 2.8_f64).sin() as f32) * 0.5_f32 + 0.5_f32)
    } else {
        0.0_f32
    };

    let row_bg = if selected {
        widgets::dual_wash(p, dark, owner_col)
    } else if hovered {
        p.panel.lerp_to_gamma(p.hover, 0.80_f32)
    } else if actively_advancing {
        p.panel.lerp_to_gamma(
            owner_col,
            (if dark { 0.08_f32 } else { 0.05_f32 }) + 0.045_f32 * breath,
        )
    } else if outcome_lit {
        p.panel.lerp_to_gamma(owner_col, if dark { 0.09_f32 } else { 0.06_f32 })
    } else {
        Color32::TRANSPARENT
    };

    let painter = ui.painter();
    if row_bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(5), row_bg);
        if selected {
            painter.rect_stroke(
                rect,
                CornerRadius::same(5),
                Stroke::new(1.0_f32, p.ink_on(owner_col, row_bg).gamma_multiply(0.65_f32)),
                StrokeKind::Inside,
            );
        }
    }

    let bg_for_contrast = if row_bg == Color32::TRANSPARENT { p.panel } else { row_bg };
    let owner_ink = p.ink_on(owner_col, bg_for_contrast);

    if actively_advancing {
        let edge_rect = Rect::from_min_max(
            pos2(rect.left() + 1.0_f32, rect.top() + 3.0_f32),
            pos2(rect.left() + 3.2_f32, rect.bottom() - 3.0_f32),
        );
        painter.rect_filled(
            edge_rect,
            CornerRadius::same(1),
            owner_ink.gamma_multiply(0.50_f32 + 0.45_f32 * breath),
        );
    }

    // Single clean owner-colored state indicator: `✓` (complete), `◐` (in progress), `○` (open), or `·` (withdrawn)
    let ind_c = pos2(rect.left() + 7.5_f32, rect.center().y);
    if actively_advancing {
        painter.circle_filled(
            ind_c,
            5.0_f32 + 1.1_f32 * breath,
            owner_ink.gamma_multiply(0.20_f32 * breath),
        );
    }
    let ind_col = if use_owner_color && !outcome.owner.is_empty() {
        owner_ink
    } else if fallback_tone == p.muted {
        p.muted
    } else {
        p.ink_on(fallback_tone, bg_for_contrast)
    };
    painter.text(
        ind_c,
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(11.0_f32),
        ind_col,
    );

    // Optional right-aligned state label (e.g. "withdrawn", "⚠ unowned", "Claimed complete")
    let tag_color = if is_unowned_gap {
        p.ink_on(CORAL_ISSUE, bg_for_contrast)
    } else if state_tag == Some("Claimed complete") {
        p.ink_on(TEAL, bg_for_contrast)
    } else {
        p.muted
    };
    let tag_galley = state_tag.map(|tag| {
        WidgetText::from(RichText::new(tag).monospace().size(9.5_f32).color(tag_color))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });
    let tag_reserve = tag_galley.as_ref().map_or(0.0_f32, |g| g.size().x + 8.0_f32);

    // Crisp single-line truncated outcome title (+12px gained from eliminating double-dot)
    let text_x = rect.left() + 15.0_f32;
    let text_max_w = (rect.right() - text_x - 5.0_f32 - tag_reserve).max(30.0_f32);
    let label_col = if is_withdrawn && !(selected || hovered) {
        p.muted
    } else if selected || hovered || outcome_lit {
        p.text
    } else {
        p.text.lerp_to_gamma(p.muted, 0.18_f32)
    };
    let galley = WidgetText::from(RichText::new(&outcome.short_title).size(11.5_f32).color(label_col))
        .into_galley(ui, Some(TextWrapMode::Truncate), text_max_w, TextStyle::Small);
    let gh = galley.size().y;
    painter.galley(
        pos2(text_x, rect.center().y - gh * 0.5_f32),
        galley,
        label_col,
    );
    if let Some(tg) = tag_galley {
        let tsz = tg.size();
        if rect.right() - 5.0_f32 - tsz.x >= text_x + 24.0_f32 {
            painter.galley(
                pos2(rect.right() - 5.0_f32 - tsz.x, rect.center().y - tsz.y * 0.5_f32),
                tg,
                tag_color,
            );
        }
    }

    // Rich hover tooltip (built lazily on hover — zero allocations when idle)
    let allow_tooltips = tooltips_allowed(ui, view);
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let resp = if hovered {
        *next_hovered = Some(Node::Outcome(outcome.reference.clone()));
        if allow_tooltips {
            let owner_name = if outcome.owner.is_empty() {
                "Unassigned"
            } else {
                view.model.label(&outcome.owner)
            };
            let state_clean = if is_withdrawn {
                "withdrawn".to_owned()
            } else if is_unowned_gap {
                "unowned gap".to_owned()
            } else if outcome.state == "claimed_complete" || outcome.ownership_state == "claimed_complete" {
                "Claimed complete".to_owned()
            } else {
                outcome.state.replace('_', " ")
            };
            let rem_n = outcome.remaining.len();
            let mut tip = format!("{owner_name} · {state_clean}");
            if !outcome.description.trim().is_empty() {
                tip.push('\n');
                tip.push_str(&clip(&outcome.description, 260));
            }
            if !is_withdrawn && rem_n > 0 {
                tip.push_str(&format!("\nRemaining: {rem_n}"));
                if let Some(first) = outcome.remaining.first() {
                    tip.push_str(&format!(" — {}", clip(first, 110)));
                }
            }
            resp.on_hover_text(tip)
        } else {
            resp
        }
    } else {
        resp
    };
    if resp.clicked() {
        if selected {
            *focus = Focus::None;
        } else {
            *focus = Focus::Outcome(outcome.reference.clone());
        }
    }
    (hovered, rect)
}

fn outcome_state_visual(
    outcome: &OutcomeNode,
    p: theme::Palette,
) -> (&'static str, bool, Color32, Option<&'static str>) {
    let st = outcome.state.as_str();
    let own = outcome.ownership_state.as_str();
    if outcome_is_withdrawn(outcome) {
        ("·", false, p.muted, Some("withdrawn"))
    } else if matches!(st, "complete" | "claimed_complete" | "achieved" | "done")
        || own == "claimed_complete"
    {
        // Reserve green `✓` strictly for State 7 Human Acceptance; persona-claimed
        // completion is rendered distinctly as `"Claimed complete"`.
        ("◉", true, TEAL, Some("Claimed complete"))
    } else if own == "unowned" || outcome.owner.is_empty() {
        ("⚠", false, CORAL_ISSUE, Some("⚠ unowned"))
    } else if matches!(st, "partial" | "in_progress" | "active" | "working")
        || matches!(own, "ready_owner" | "waiting_owner")
    {
        ("◐", true, p.amber, None)
    } else {
        ("○", false, p.muted, None)
    }
}

fn paint_readiness_bar(ui: &mut Ui, work: &WorkNode, width: f32, p: theme::Palette, dark: bool) {
    let total = work.deliveries.len().max(1) as f32;
    let (rect, _) = ui.allocate_exact_size(vec2(width, 4.5_f32), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(2), p.plinth);
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(0.5_f32, p.hairline),
        StrokeKind::Inside,
    );

    // Separate State 7 Human Acceptance (green) from automated checks (teal) and issues (coral).
    let accepted_f = (work.deliveries_accepted as f32 / total).clamp(0.0_f32, 1.0_f32);
    let checked_only = work.deliveries_verified.saturating_sub(work.deliveries_accepted);
    let checked_f = (checked_only as f32 / total).clamp(0.0_f32, 1.0_f32 - accepted_f);
    let issues_f =
        (work.deliveries_issues as f32 / total).clamp(0.0_f32, 1.0_f32 - accepted_f - checked_f);
    let mut x = rect.left();
    if accepted_f > 0.0_f32 {
        let w = (rect.width() * accepted_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(theme::GREEN).gamma_multiply(if dark { 0.92_f32 } else { 0.88_f32 }),
        );
        x += w + 1.0_f32;
    }
    if checked_f > 0.0_f32 && x < rect.right() {
        let w = (rect.width() * checked_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(TEAL).gamma_multiply(if dark { 0.90_f32 } else { 0.84_f32 }),
        );
        x += w + 1.0_f32;
    }
    if issues_f > 0.0_f32 && x < rect.right() {
        let w = (rect.width() * issues_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(CORAL_ISSUE).gamma_multiply(if dark { 0.92_f32 } else { 0.88_f32 }),
        );
    }
}

fn paint_readiness_footer(ui: &mut Ui, work: &WorkNode, card_fill: Color32, p: theme::Palette) {
    let total_del = work.deliveries.len();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        let mut emitted = false;
        // Automated checks (never shown with green ✓ — green ✓ is reserved for human acceptance).
        if work.deliveries_verified > 0 {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}/{total_del} checked", work.deliveries_verified))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.ink_on(TEAL, card_fill)),
                )
                .selectable(false),
            );
            emitted = true;
        }
        if work.deliveries_issues > 0 {
            if emitted {
                ui.add(
                    egui::Label::new(RichText::new("·").monospace().size(10.0_f32).color(p.muted))
                        .selectable(false),
                );
            }
            let issue_label = if work.deliveries_issues == 1 {
                "! 1 issue".to_owned()
            } else {
                format!("! {} issues", work.deliveries_issues)
            };
            ui.add(
                egui::Label::new(
                    RichText::new(issue_label)
                        .monospace()
                        .size(10.0_f32)
                        .color(p.ink_on(CORAL_ISSUE, card_fill)),
                )
                .selectable(false),
            );
            emitted = true;
        }
        // State 7 Human Acceptance — ALWAYS shown separately from automated checks.
        if emitted {
            ui.add(
                egui::Label::new(RichText::new("·").monospace().size(10.0_f32).color(p.muted))
                    .selectable(false),
            );
        }
        if work.deliveries_accepted > 0 {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("✓ {}/{total_del} accepted", work.deliveries_accepted))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.ink_on(theme::GREEN, card_fill)),
                )
                .selectable(false),
            );
            let awaiting = total_del.saturating_sub(work.deliveries_accepted);
            if awaiting > 0 {
                ui.add(
                    egui::Label::new(RichText::new("·").monospace().size(10.0_f32).color(p.muted))
                        .selectable(false),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{awaiting} awaiting review"))
                            .monospace()
                            .size(10.0_f32)
                            .color(p.ink_on(p.amber, card_fill)),
                    )
                    .selectable(false),
                );
            }
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{total_del} awaiting review"))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.ink_on(p.amber, card_fill)),
                )
                .selectable(false),
            );
        }
    });
}
