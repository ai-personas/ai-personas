//! Inline writing sheet composer and team agreements consensus cards for the
//! right Focus drawer.
use super::{
    compact_action_button, editorial_card, hairline_divider, humanize_token, mono_badge, non_empty,
    secondary_link, status_pill, State, CORAL,
};
use super::super::{
    model::{clip, AgreementSummary, NowState, WorkNode},
    Action, Actions, Tool, View,
};
use super::super::super::widgets::{dual_border, dual_wash, palette_is_dark};
use crate::desktop::{design, theme};
use eframe::egui::{self, pos2, vec2, Color32, FontId, RichText, Sense, Stroke, Ui};

const ROOM_DRAFT_SLOT: &str = "__room__";

impl State {
    pub(in crate::desktop::neural) fn clear_msg_draft_if_matches(
        &mut self,
        persona: &str,
        work: &str,
        sent_text: &str,
    ) {
        let direct_key = (persona.to_owned(), work.to_owned());
        if self
            .msg_drafts
            .get(&direct_key)
            .is_some_and(|draft| draft.trim() == sent_text)
        {
            self.msg_drafts.remove(&direct_key);
        }
        let room_key = (ROOM_DRAFT_SLOT.to_owned(), work.to_owned());
        if self
            .msg_drafts
            .get(&room_key)
            .is_some_and(|draft| draft.trim() == sent_text)
        {
            self.msg_drafts.remove(&room_key);
        }
    }

    pub(in crate::desktop::neural) fn restore_request_reply_if_empty(
        &mut self,
        request: &str,
        note: &str,
    ) {
        let base = request.rsplit_once('@').map_or(request, |(id, _)| id);
        if self.request_ref == base && self.request_reply.trim().is_empty() {
            self.request_reply = note.to_owned();
        }
    }
}

/// Compact amber notice shown inside a writing sheet when the addressed
/// persona(s) are currently `Stopped`, paired with a direct resume action.
fn paint_stopped_recipient_notice(
    ui: &mut Ui,
    message: &str,
    button_label: &str,
    render_tip: impl Fn(&mut Ui),
    enabled: bool,
    on_wake: impl FnOnce() -> Action,
    actions: &mut Actions,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = p
        .canvas
        .lerp_to_gamma(p.amber, if dark { 0.085_f32 } else { 0.055_f32 });
    let ink = p.ink_on(p.amber, fill);
    hairline_divider(ui);
    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(5)
        .inner_margin(egui::Margin {
            left: 10,
            right: 8,
            top: 5,
            bottom: 5,
        })
        .show(ui, |ui| {
            let avail_w = ui.available_width();
            ui.set_width(avail_w);
            let btn_galley = egui::WidgetText::from(design::semibold(button_label, 11.5_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::TextStyle::Button,
                );
            let btn_w = (btn_galley.size().x + ui.spacing().button_padding.x * 2.0_f32 + 4.0_f32)
                .ceil();
            let gap = 8.0_f32;
            if avail_w >= btn_w + gap + 150.0_f32 {
                let text_w = (avail_w - btn_w - gap).max(120.0_f32);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        vec2(text_w, 0.0_f32),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(text_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(message).size(11.0_f32).color(ink),
                                )
                                .wrap(),
                            );
                        },
                    );
                    if compact_action_button(ui, button_label, p.amber, enabled)
                        .on_hover_ui(|ui| render_tip(ui))
                        .clicked()
                    {
                        actions.push(on_wake());
                    }
                });
            } else {
                ui.add(
                    egui::Label::new(RichText::new(message).size(11.0_f32).color(ink)).wrap(),
                );
                ui.add_space(4.0_f32);
                if compact_action_button(ui, button_label, p.amber, enabled)
                    .on_hover_ui(|ui| render_tip(ui))
                    .clicked()
                {
                    actions.push(on_wake());
                }
            }
        })
        .response;
    let r = frame_resp.rect;
    let spine = egui::Rect::from_min_max(
        pos2(r.left() + 1.0_f32, r.top() + 3.0_f32),
        pos2(r.left() + 3.5_f32, r.bottom() - 3.0_f32),
    );
    ui.painter()
        .rect_filled(spine, egui::CornerRadius::same(1), ink);
}

/// Compact subtle 1-line notice when addressed recipient(s) are `Paused`
/// (distinct from `Stopped · cleanly asleep`).
fn paint_paused_queue_notice(
    ui: &mut Ui,
    scope: String,
    enabled: bool,
    actions: &mut Actions,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = p
        .canvas
        .lerp_to_gamma(p.amber, if dark { 0.085_f32 } else { 0.055_f32 });
    let ink = p.ink_on(p.amber, fill);
    ui.add_space(4.0_f32);
    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(5)
        .inner_margin(egui::Margin {
            left: 9,
            right: 7,
            top: 3,
            bottom: 3,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Sides::new()
                .height(18.0_f32)
                .shrink_left()
                .spacing(6.0_f32)
                .show(
                    ui,
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Paused · messages queue until resumed")
                                    .size(10.5_f32)
                                    .color(ink),
                            )
                            .truncate(),
                        );
                    },
                    |ui| {
                        if compact_action_button(ui, "Resume", theme::GREEN, enabled)
                            .on_hover_text(format!("Re-enable scheduling for {scope}"))
                            .clicked()
                        {
                            actions.push(Action::Enable(scope));
                        }
                    },
                );
        })
        .response;
    let r = frame_resp.rect;
    let spine = egui::Rect::from_min_max(
        pos2(r.left() + 1.0_f32, r.top() + 2.0_f32),
        pos2(r.left() + 3.0_f32, r.bottom() - 2.0_f32),
    );
    ui.painter()
        .rect_filled(spine, egui::CornerRadius::same(1), ink);
}

/// Presence dot tone `(color, live_halo, hollow_asleep)`:
/// emerald = live (`Thinking`/`Acting`/`Ready`), warm amber = waiting/paused (`Waiting`/`Invited`/`Paused`),
/// coral = canceled/uncertain (`Canceled`/`Uncertain`), muted = asleep/inactive.
pub(super) fn presence_dot_style(state: NowState, p: theme::Palette) -> (Color32, bool, bool) {
    match state {
        NowState::Thinking | NowState::Acting => (p.green, true, false),
        NowState::Ready => (p.green, false, false),
        NowState::Waiting | NowState::Invited | NowState::Paused => (p.amber, false, false),
        NowState::Canceled | NowState::Uncertain => (p.coral, false, false),
        NowState::Stopped
        | NowState::Idle
        | NowState::Declined
        | NowState::Departed
        | NowState::Retired => (p.muted, false, true),
    }
}

/// Vertically centered `TO` label aligned mathematically with 22px recipient chips.
fn paint_to_label(ui: &mut Ui, p: theme::Palette) {
    let galley = egui::WidgetText::from(design::caption("to", p.muted)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let gsz = galley.size();
    let (rect, _) = ui.allocate_exact_size(vec2(gsz.x.ceil() + 1.0_f32, 22.0_f32), Sense::hover());
    ui.painter().galley(
        pos2(rect.left(), rect.center().y - gsz.y * 0.5_f32),
        galley,
        p.muted,
    );
}

/// Tactile selectable recipient chip with compact 13px Astrolabe micro-sigil,
/// badged live/waiting/paused/asleep presence status dot, and tight 5px horizontal
/// padding so `Everyone + 4 peers` fit cleanly on one single row.
#[allow(clippy::too_many_arguments)]
fn composer_recipient_chip(
    ui: &mut Ui,
    view: &View,
    persona_id: Option<&str>,
    presence: Option<NowState>,
    label: &str,
    tone: Color32,
    selected: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let fill = if selected {
        dual_wash(p, dark, tone)
    } else {
        p.field
    };
    let border = if selected {
        Stroke::new(1.0_f32, dual_border(p, dark, tone))
    } else {
        Stroke::new(0.75_f32, if dark { p.hairline } else { p.border })
    };
    let ink = if selected {
        p.ink_on(tone, fill)
    } else {
        p.muted
    };
    let clipped = clip(label, 16);
    let rt = if selected {
        design::semibold(&clipped, 10.5_f32).color(ink)
    } else {
        design::medium(&clipped, 10.5_f32).color(ink)
    };
    let galley = egui::WidgetText::from(rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let has_sigil = persona_id.is_some();
    let sigil_w = if has_sigil { 13.0_f32 } else { 0.0_f32 };
    let sigil_gap = if has_sigil { 3.5_f32 } else { 0.0_f32 };
    let pad_l = if has_sigil { 4.5_f32 } else { 5.5_f32 };
    let pad_r = 5.0_f32;
    let w = (pad_l + sigil_w + sigil_gap + galley.size().x.ceil() + pad_r).ceil();
    let h = 22.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered() || resp.has_focus();
        let draw_fill = if !selected && hovered {
            p.panel.lerp_to_gamma(p.hover, 0.72_f32)
        } else {
            fill
        };
        let draw_border = if !selected && hovered {
            Stroke::new(0.85_f32, p.border_for(tone))
        } else {
            border
        };
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(11),
            draw_fill,
            draw_border,
            egui::StrokeKind::Inside,
        );
        if let Some(pid) = persona_id {
            let sig_rect = egui::Rect::from_center_size(
                pos2(rect.left() + pad_l + sigil_w * 0.5_f32, rect.center().y),
                vec2(sigil_w, sigil_w),
            );
            view.paint_sigil(ui, sig_rect, pid);
            if let Some(st) = presence {
                let (raw_dot, live_halo, hollow) = presence_dot_style(st, p);
                let dot_col = p.ink_on(raw_dot, draw_fill);
                let dot_c = pos2(sig_rect.right() - 1.5_f32, sig_rect.bottom() - 1.5_f32);
                // Crisp cutout halo separates the presence dot cleanly over the sigil rim.
                ui.painter().circle_filled(dot_c, 3.1_f32, draw_fill);
                if hollow {
                    ui.painter()
                        .circle_filled(dot_c, 2.0_f32, dot_col.gamma_multiply(0.18_f32));
                    ui.painter().circle_stroke(
                        dot_c,
                        2.0_f32,
                        Stroke::new(1.0_f32, dot_col.gamma_multiply(0.85_f32)),
                    );
                } else {
                    if live_halo {
                        ui.painter()
                            .circle_filled(dot_c, 3.6_f32, dot_col.gamma_multiply(0.28_f32));
                    }
                    ui.painter().circle_filled(dot_c, 2.1_f32, dot_col);
                }
            }
        }
        let text_x = rect.left() + pad_l + sigil_w + sigil_gap;
        let text_col = if !selected && hovered { p.text } else { ink };
        ui.painter().galley(
            pos2(text_x, rect.center().y - galley.size().y * 0.5_f32),
            galley,
            text_col,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// True when an open work has at least one non-retired colleague in the studio
/// who is not yet a member or pending invitee of `work_node`.
pub(super) fn work_has_invitable(view: &View, work_node: &WorkNode) -> bool {
    work_node.is_open()
        && view.model.personas.iter().any(|person| {
            person.state != NowState::Retired
                && !work_node.members.iter().any(|m| m == &person.id)
                && !work_node.invited_members.iter().any(|m| m == &person.id)
        })
}

/// Compact `+ Invite` pill sized for section headers and right-aligned composer
/// status rows so it never wraps onto a wasted orphan chip row.
pub(super) fn composer_invite_pill(
    ui: &mut Ui,
    enabled: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let is_enabled = enabled && ui.is_enabled();
    let (fill, border_col, ink) = if is_enabled {
        let f = dual_wash(p, dark, p.accent);
        (f, dual_border(p, dark, p.accent), p.ink_on(p.accent, f))
    } else {
        (
            if dark { p.field } else { p.header },
            p.border,
            p.muted_subtle(),
        )
    };
    let rt = design::semibold("+ Invite", 10.5_f32).color(ink);
    let galley = egui::WidgetText::from(rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let pad_x = 7.5_f32;
    let w = pad_x * 2.0_f32 + galley.size().x.ceil();
    let h = 19.0_f32;
    let sense = if is_enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), sense);
    if ui.is_rect_visible(rect) {
        let hovered = is_enabled && (resp.hovered() || resp.has_focus());
        let draw_fill = if hovered {
            fill.lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.08_f32 })
        } else {
            fill
        };
        let draw_border = if hovered {
            Stroke::new(1.0_f32, p.ink(p.accent))
        } else {
            Stroke::new(0.85_f32, border_col)
        };
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(9),
            draw_fill,
            draw_border,
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(
            pos2(
                rect.left() + pad_x,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
    if is_enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Shared inline team / room composer framed in an accented `editorial_card`
/// with tactile persona-sigil recipient chips, recessed `p.field` input well,
/// crisp text input, sculpted keycap hint, and Cmd/Ctrl+Enter send.
pub(super) fn room_composer_ex(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    context_key: &str,
    work_node: &WorkNode,
    show_inline_invite: bool,
    actions: &mut Actions,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let multi_peer = work_node.members.len() > 1;
    let default_target = || -> String {
        if multi_peer {
            "*".to_owned()
        } else {
            work_node.members.first().cloned().unwrap_or_default()
        }
    };

    if state.msg_work != context_key {
        state.msg_work = context_key.to_owned();
        state.msg_target = default_target();
    }
    let target_valid = if state.msg_target == "*" {
        multi_peer
    } else {
        !state.msg_target.is_empty() && work_node.members.iter().any(|m| m == &state.msg_target)
    };
    if !target_valid {
        state.msg_target = default_target();
    }

    let has_invitable = work_has_invitable(view, work_node);

    let card_tone = if state.msg_target.is_empty() || state.msg_target == "*" {
        p.accent
    } else {
        view.color(&state.msg_target)
    };

    editorial_card(ui, Some(card_tone), |ui| {
        // Shared room draft slot preserves typed text & cursor across addressee chip retargeting.
        let draft_key = (ROOM_DRAFT_SLOT.to_owned(), work_node.id.clone());
        if state.msg_drafts.len() > 32 {
            state
                .msg_drafts
                .retain(|k, v| k == &draft_key || !v.trim().is_empty());
        }
        let edit_id = ui.make_persistent_id(("drawer-composer", context_key));
        let mut retargeted = false;
        let member_presence = |pid: &str| -> Option<NowState> {
            view.model
                .persona_in_work(pid, &work_node.id)
                .or_else(|| view.model.persona(pid))
                .map(|pr| pr.state)
        };

        if work_node.members.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.5_f32, 4.0_f32);
                paint_to_label(ui, p);
                let empty_msg = if work_node.invited_members.is_empty() {
                    "No active colleagues yet"
                } else {
                    "Waiting on invited colleagues"
                };
                ui.label(RichText::new(empty_msg).size(11.0_f32).color(p.muted));
                if has_invitable
                    && compact_action_button(ui, "Invite colleagues…", p.accent, !view.busy)
                        .on_hover_text("Invite colleagues from the studio into this room")
                        .clicked()
                {
                    actions.push(Action::InviteToWork {
                        work: Some(work_node.id.clone()),
                        persona: None,
                    });
                }
            });
        } else if !multi_peer && show_inline_invite && has_invitable {
            egui::Sides::new()
                .height(22.0_f32)
                .shrink_left()
                .spacing(5.0_f32)
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        paint_to_label(ui, p);
                        if let Some(m) = work_node.members.first() {
                            let sel = state.msg_target == *m;
                            let member_label = view.model.label(m);
                            let st = member_presence(m);
                            let tip = match st {
                                Some(s) => format!("{member_label} · {}", s.label()),
                                None => format!("Address {member_label}"),
                            };
                            if composer_recipient_chip(
                                ui,
                                view,
                                Some(m.as_str()),
                                st,
                                member_label,
                                view.color(m),
                                sel,
                                p,
                                dark,
                            )
                            .on_hover_text(tip)
                            .clicked()
                            {
                                if state.msg_target != *m {
                                    state.msg_target = m.clone();
                                    retargeted = true;
                                }
                            }
                        }
                    },
                    |ui| {
                        if composer_invite_pill(ui, !view.busy, p, dark)
                            .on_hover_text(
                                "Invite another colleague from the studio into this room",
                            )
                            .clicked()
                        {
                            actions.push(Action::InviteToWork {
                                work: Some(work_node.id.clone()),
                                persona: None,
                            });
                        }
                    },
                );
        } else if work_node.members.len() > 4 {
            // Sleek single-row recipient selector for large teams (>4 personas):
            // [Everyone (N)] toggle pill + compact ComboBox ("To: Everyone" / "To: <Persona>")
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                let all_sel = state.msg_target == "*";
                let all_lbl = format!("Everyone ({})", work_node.members.len());
                let all_tip = format!(
                    "Share with everyone ({} colleagues in this room)",
                    work_node.members.len()
                );
                if composer_recipient_chip(
                    ui,
                    view,
                    None,
                    None,
                    &all_lbl,
                    p.accent,
                    all_sel,
                    p,
                    dark,
                )
                .on_hover_text(all_tip)
                .clicked()
                {
                    if state.msg_target != "*" {
                        state.msg_target = "*".to_owned();
                        retargeted = true;
                    }
                }

                let selected_text = if state.msg_target == "*" {
                    "To: Everyone".to_owned()
                } else {
                    format!("To: {}", clip(view.model.label(&state.msg_target), 18))
                };
                let invite_reserve = if show_inline_invite && has_invitable {
                    64.0_f32
                } else {
                    0.0_f32
                };
                let avail_combo = (ui
                    .available_width()
                    .min((ui.clip_rect().right() - ui.cursor().left()).max(64.0_f32))
                    - invite_reserve)
                    .max(80.0_f32);
                let combo_w = avail_combo.min(188.0_f32);
                egui::ComboBox::from_id_salt(("drawer-composer-recipient", context_key))
                    .width(combo_w)
                    .truncate()
                    .selected_text(
                        design::medium(&selected_text, 11.0_f32).color(if all_sel {
                            p.text
                        } else {
                            p.ink(view.color(&state.msg_target))
                        }),
                    )
                    .show_ui(ui, |ui| {
                        ui.set_min_width(180.0_f32);
                        let all_item = format!("Everyone ({})", work_node.members.len());
                        if ui
                            .selectable_label(
                                state.msg_target == "*",
                                design::semibold(&all_item, 11.5_f32).color(p.ink(p.accent)),
                            )
                            .clicked()
                            && state.msg_target != "*"
                        {
                            state.msg_target = "*".to_owned();
                            retargeted = true;
                        }
                        ui.separator();
                        for m in &work_node.members {
                            let sel = state.msg_target == *m;
                            let member_label = view.model.label(m);
                            let st = member_presence(m);
                            let row_text = match st {
                                Some(s) => format!("{member_label} · {}", s.label()),
                                None => member_label.to_owned(),
                            };
                            let col = p.ink(view.color(m));
                            if ui
                                .selectable_label(
                                    sel,
                                    design::medium(&row_text, 11.5_f32).color(col),
                                )
                                .clicked()
                                && state.msg_target != *m
                            {
                                state.msg_target = m.clone();
                                retargeted = true;
                            }
                        }
                    });

                if show_inline_invite && has_invitable {
                    if composer_invite_pill(ui, !view.busy, p, dark)
                        .on_hover_text("Invite another colleague from the studio into this room")
                        .clicked()
                    {
                        actions.push(Action::InviteToWork {
                            work: Some(work_node.id.clone()),
                            persona: None,
                        });
                    }
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(3.0_f32, 3.5_f32);
                paint_to_label(ui, p);
                if multi_peer {
                    let all_sel = state.msg_target == "*";
                    let all_tip = format!(
                        "Share with everyone ({} colleagues in this room)",
                        work_node.members.len()
                    );
                    if composer_recipient_chip(
                        ui,
                        view,
                        None,
                        None,
                        "Everyone",
                        p.accent,
                        all_sel,
                        p,
                        dark,
                    )
                    .on_hover_text(all_tip)
                    .clicked()
                    {
                        if state.msg_target != "*" {
                            state.msg_target = "*".to_owned();
                            retargeted = true;
                        }
                    }
                }
                for m in &work_node.members {
                    let sel = state.msg_target == *m;
                    let member_label = view.model.label(m);
                    let st = member_presence(m);
                    let chip_tip = match st {
                        Some(s) => format!("{member_label} · {}", s.label()),
                        None => member_label.to_owned(),
                    };
                    if composer_recipient_chip(
                        ui,
                        view,
                        Some(m.as_str()),
                        st,
                        member_label,
                        view.color(m),
                        sel,
                        p,
                        dark,
                    )
                    .on_hover_text(chip_tip)
                    .clicked()
                    {
                        if state.msg_target != *m {
                            state.msg_target = m.clone();
                            retargeted = true;
                        }
                    }
                }
                if show_inline_invite && has_invitable {
                    if composer_invite_pill(ui, !view.busy, p, dark)
                        .on_hover_text("Invite another colleague from the studio into this room")
                        .clicked()
                    {
                        actions.push(Action::InviteToWork {
                            work: Some(work_node.id.clone()),
                            persona: None,
                        });
                    }
                }
            });
        }

        if retargeted
            && state
                .msg_drafts
                .get(&draft_key)
                .is_some_and(|d| !d.is_empty())
        {
            ui.memory_mut(|m| m.request_focus(edit_id));
        }

        let is_broadcast = state.msg_target == "*";
        let recipient_tone = if state.msg_target.is_empty() || is_broadcast {
            p.accent
        } else {
            view.color(&state.msg_target)
        };

        let has_focus = ui.memory(|m| m.has_focus(edit_id));
        let send_shortcut =
            egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Enter);
        let shortcut_pressed = has_focus && ui.input_mut(|i| i.consume_shortcut(&send_shortcut));

        let hint = if state.msg_target.is_empty() {
            "No active colleagues in this room yet…".to_owned()
        } else if is_broadcast {
            format!("Share a thought with everyone ({})…", work_node.members.len())
        } else {
            format!("Share a thought with {}…", view.model.label(&state.msg_target))
        };

        let draft_len_and_lines = state
            .msg_drafts
            .get(&draft_key)
            .map(|d| (d.trim().len(), d.lines().count()))
            .unwrap_or((0, 0));
        let draft_non_empty = draft_len_and_lines.0 > 0;
        let desired_rows = if !draft_non_empty {
            1
        } else if draft_len_and_lines.1 > 2 || draft_len_and_lines.0 > 96 {
            3
        } else if draft_len_and_lines.1 > 1 || draft_len_and_lines.0 > 42 {
            2
        } else {
            1
        };
        let can_send = !view.busy && !state.msg_target.is_empty() && draft_non_empty;
        let mut trigger_send = shortcut_pressed && can_send;
        ui.add_space(5.0_f32);

        let shell_stroke = if has_focus {
            Stroke::new(1.3_f32, p.ink(recipient_tone))
        } else {
            Stroke::new(0.85_f32, p.border)
        };
        let shell_resp = egui::Frame::new()
            .fill(p.field)
            .stroke(shell_stroke)
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(9, 6))
            .show(ui, |ui| {
                let shell_w = ui
                    .available_width()
                    .min((ui.clip_rect().right() - ui.cursor().left()).max(60.0_f32))
                    .max(60.0_f32);
                ui.set_width(shell_w);
                ui.set_max_width(shell_w);
                ui.scope(|ui| {
                    ui.style_mut()
                        .text_styles
                        .insert(egui::TextStyle::Body, FontId::proportional(13.0_f32));
                    let draft = state.msg_drafts.entry(draft_key.clone()).or_default();
                    ui.add(
                        egui::TextEdit::multiline(draft)
                            .id(edit_id)
                            .frame(false)
                            .font(FontId::proportional(13.0_f32))
                            .desired_rows(desired_rows)
                            .desired_width(f32::INFINITY)
                            .hint_text(RichText::new(hint).size(13.0_f32)),
                    );
                });
                ui.add_space(4.0_f32);
                let (div_r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 1.0_f32), Sense::hover());
                ui.painter().line_segment(
                    [
                        pos2(div_r.left(), div_r.center().y),
                        pos2(div_r.right(), div_r.center().y),
                    ],
                    Stroke::new(0.75_f32, if dark { p.hairline } else { p.border }),
                );
                ui.add_space(4.0_f32);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    design::paint_keycap(
                        ui,
                        if cfg!(target_os = "macos") {
                            "⌘↵"
                        } else {
                            "Ctrl+↵"
                        },
                        p,
                    );
                    ui.label(RichText::new("send").size(10.5_f32).color(p.muted));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let send_tip = if state.msg_target.is_empty() {
                            "No active colleagues in this room yet".to_owned()
                        } else if is_broadcast {
                            format!(
                                "Send to all {} colleagues in this room",
                                work_node.members.len()
                            )
                        } else {
                            format!("Send to {}", view.model.label(&state.msg_target))
                        };
                        ui.add_enabled_ui(can_send, |ui| {
                            if theme::primary_btn(ui, "Send")
                                .on_hover_text(send_tip)
                                .clicked()
                            {
                                trigger_send = true;
                            }
                        });
                    });
                });
            })
            .response;
        if has_focus {
            ui.painter().rect_stroke(
                shell_resp.rect.expand(1.5_f32),
                egui::CornerRadius::same(10),
                Stroke::new(2.0_f32, p.ink(recipient_tone).gamma_multiply(0.16_f32)),
                egui::StrokeKind::Outside,
            );
        }

        if trigger_send && !state.msg_target.is_empty() {
            let text = state
                .msg_drafts
                .get(&draft_key)
                .map(|d| d.trim().to_owned())
                .unwrap_or_default();
            if !text.is_empty() {
                actions.push(Action::SendMessage {
                    work: work_node.id.clone(),
                    persona: state.msg_target.clone(),
                    text,
                });
            }
        }

        // Concise Paused vs Stopped recipient notices (distinct semantics!)
        if !state.msg_target.is_empty() && is_broadcast {
            let total_members = work_node.members.len();
            let stopped_members = work_node
                .members
                .iter()
                .filter(|m| {
                    view.model
                        .persona_in_work(m, &work_node.id)
                        .is_some_and(|pr| pr.state == NowState::Stopped)
                })
                .count();
            let paused_members = work_node
                .members
                .iter()
                .filter(|m| {
                    view.model
                        .persona_in_work(m, &work_node.id)
                        .is_some_and(|pr| matches!(pr.state, NowState::Paused | NowState::Canceled))
                })
                .count();
            if stopped_members > 0 {
                let message = format!(
                    "Stopped · {stopped_members} of {total_members} cleanly asleep — messages alone won't wake them"
                );
                let work_id = work_node.id.clone();
                paint_stopped_recipient_notice(
                    ui,
                    &message,
                    "Resume all…",
                    |ui| {
                        ui.label(
                            "Review stopped colleagues and request fresh decisions in this room",
                        );
                    },
                    !view.busy,
                    || Action::ResumeAllIn(work_id),
                    actions,
                );
            } else if paused_members > 0 {
                let work_scope = format!("work:{}", work_node.id);
                let resume_scope = if view
                    .model
                    .need(&work_scope)
                    .is_some_and(|n| n.kind == super::super::model::NeedKind::Paused)
                {
                    work_scope
                } else {
                    "global".to_owned()
                };
                paint_paused_queue_notice(ui, resume_scope, !view.busy, actions);
            }
        } else if !state.msg_target.is_empty() {
            let target_state = view
                .model
                .persona_in_work(&state.msg_target, &work_node.id)
                .map(|pr| pr.state);
            if target_state == Some(NowState::Stopped) {
                let recipient_label = view.model.label(&state.msg_target);
                let message = format!(
                    "Stopped · {recipient_label} is cleanly asleep — messages alone won't wake them"
                );
                let target_id = state.msg_target.clone();
                paint_stopped_recipient_notice(
                    ui,
                    &message,
                    "Wake / Resume…",
                    |ui| {
                        ui.label(format!(
                            "Review stop and request a fresh decision from {recipient_label}"
                        ));
                    },
                    !view.busy,
                    || Action::ResumePersonaIn {
                        work: work_node.id.clone(),
                        persona: target_id,
                    },
                    actions,
                );
            } else if matches!(target_state, Some(NowState::Paused | NowState::Canceled)) {
                let persona_scope = format!("persona:{}", state.msg_target);
                let work_scope = format!("work:{}", work_node.id);
                let resume_scope = if view
                    .model
                    .need(&persona_scope)
                    .is_some_and(|n| n.kind == super::super::model::NeedKind::Paused)
                {
                    persona_scope
                } else if view
                    .model
                    .need(&work_scope)
                    .is_some_and(|n| n.kind == super::super::model::NeedKind::Paused)
                {
                    work_scope
                } else {
                    "global".to_owned()
                };
                paint_paused_queue_notice(ui, resume_scope, !view.busy, actions);
            }
        }
    });
}

/// Compact above-the-fold direct inline `Message <Persona>… [Send]` bar for
/// `Focus::Persona`'s `Voice & Now` tab (matching `10dac3c` with `13.5pt` text).
#[allow(clippy::too_many_arguments)]
pub(super) fn direct_inline_composer(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    work_id: &str,
    persona_id: &str,
    persona_label: &str,
    persona_state: NowState,
    actions: &mut Actions,
) {
    let draft_key = (persona_id.to_owned(), work_id.to_owned());
    if state.msg_drafts.len() > 32 {
        state.msg_drafts.retain(|k, v| k == &draft_key || !v.trim().is_empty());
    }
    let multi_peer = view
        .model
        .work(work_id)
        .is_some_and(|w| w.members.len() > 1);
    editorial_card(ui, None, |ui| {
        let can_send = !view.busy
            && state
                .msg_drafts
                .get(&draft_key)
                .is_some_and(|d| !d.trim().is_empty());
        let mut trigger_send = false;
        let row_h = ui.spacing().interact_size.y.max(28.0_f32);
        let row = vec2(ui.available_width(), row_h);
        let send_tip = if multi_peer {
            format!("Addressed to {persona_label}")
        } else {
            format!("Send to {persona_label}")
        };
        ui.allocate_ui_with_layout(
            row,
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if secondary_link(ui, "↗")
                    .on_hover_text("Open full composer in Activity board")
                    .clicked()
                {
                    actions.push(Action::Message {
                        work: work_id.to_owned(),
                        persona: persona_id.to_owned(),
                    });
                }
                ui.add_enabled_ui(can_send, |ui| {
                    if theme::primary_btn(ui, "Send")
                        .on_hover_text(send_tip.as_str())
                        .clicked()
                    {
                        trigger_send = true;
                    }
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.scope(|ui| {
                        ui.style_mut()
                            .text_styles
                            .insert(egui::TextStyle::Body, FontId::proportional(13.0_f32));
                        let hint = format!("Share a thought with {persona_label}…");
                        let draft = state.msg_drafts.entry(draft_key.clone()).or_default();
                        let mut resp = ui.add(
                            egui::TextEdit::singleline(draft)
                                .id(ui.make_persistent_id(("persona-dm", persona_id, work_id)))
                                .font(FontId::proportional(13.0_f32))
                                .hint_text(RichText::new(hint).size(13.0_f32))
                                .margin(egui::Margin::symmetric(8, 5))
                                .desired_width(f32::INFINITY),
                        );
                        if multi_peer {
                            resp = resp.on_hover_text(send_tip.as_str());
                        }
                        if resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            && can_send
                        {
                            trigger_send = true;
                        }
                    });
                });
            },
        );
        if trigger_send {
            let text = state
                .msg_drafts
                .get(&draft_key)
                .map(|d| d.trim().to_owned())
                .unwrap_or_default();
            if !text.is_empty() {
                actions.push(Action::SendMessage {
                    work: work_id.to_owned(),
                    persona: persona_id.to_owned(),
                    text,
                });
            }
        }
        if persona_state == NowState::Stopped {
            let message = format!(
                "Stopped · {persona_label} is cleanly asleep — messages alone won't wake them"
            );
            paint_stopped_recipient_notice(
                ui,
                &message,
                "Wake / Resume…",
                |ui| {
                    ui.label(format!(
                        "Review stop and request a fresh decision from {persona_label}"
                    ));
                },
                !view.busy,
                || Action::ResumePersonaIn {
                    work: work_id.to_owned(),
                    persona: persona_id.to_owned(),
                },
                actions,
            );
        } else if matches!(persona_state, NowState::Paused | NowState::Canceled) {
            let p = theme::palette(ui);
            ui.add_space(3.0_f32);
            let note = if persona_state == NowState::Canceled {
                "Messages queue while canceled"
            } else {
                "Messages queue while paused"
            };
            ui.add(
                egui::Label::new(RichText::new(note).size(10.5_f32).color(p.muted))
                    .truncate()
                    .selectable(false),
            );
        }
    });
}

fn paint_agreement_hover_ui(
    ui: &mut Ui,
    view: &View,
    w: &WorkNode,
    ag: &AgreementSummary,
    multi_work: bool,
    withdrawn: bool,
) {
    if let Some(full_title) = non_empty(&ag.title) {
        ui.label(full_title);
    } else {
        ui.label(&ag.reference);
    }
    if multi_work && !w.title.trim().is_empty() {
        ui.label(format!("Work: {}", w.title.trim()));
    }
    let author_part = non_empty(&ag.author).map(|a| format!("By {}", view.model.label(a)));
    let scope_part = non_empty(&ag.scope).map(humanize_token);
    match (author_part, scope_part) {
        (Some(a), Some(s)) => {
            ui.label(format!("{a} · {s}"));
        }
        (Some(a), None) => {
            ui.label(a);
        }
        (None, Some(s)) => {
            ui.label(s);
        }
        (None, None) => {}
    }
    if withdrawn {
        if ag.withdrew > 0 {
            ui.label(format!("Withdrawn · {} withdrew", ag.withdrew));
        } else {
            ui.label("Withdrawn");
        }
    } else {
        let signed = ag
            .endorsed
            .saturating_add(ag.dissented)
            .saturating_add(ag.withdrew);
        let denom = ag.participants.max(signed);
        let unsigned = denom.saturating_sub(signed);
        ui.label(format!(
            "{} endorsed · {} dissented · {} withdrew · {} unsigned (of {} seats)",
            ag.endorsed, ag.dissented, ag.withdrew, unsigned, denom
        ));
    }
    if !ag.current_brief {
        ui.label("Recorded under an earlier brief edition");
    }
}

fn paint_agreement_consensus_bar(
    ui: &mut Ui,
    ag: &AgreementSummary,
    on_hover: impl FnOnce(&mut Ui),
    p: theme::Palette,
    dark: bool,
) {
    let width = ui.available_width().max(48.0_f32);
    let height = 6.0_f32;
    let (bar, resp) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let radius = 3u8;
    let painter = ui.painter();
    painter.rect(
        bar,
        radius,
        p.plinth,
        Stroke::new(0.75_f32, p.border),
        egui::StrokeKind::Inside,
    );

    let inner = bar.shrink(1.0_f32);
    let signed = ag
        .endorsed
        .saturating_add(ag.dissented)
        .saturating_add(ag.withdrew);
    let denom = ag.participants.max(signed);
    let unsigned = denom.saturating_sub(signed);

    if denom > 0 && inner.width() > 2.0_f32 && inner.height() > 1.0_f32 {
        let mut segments = [(0usize, Color32::TRANSPARENT); 3];
        let mut seg_len = 0usize;
        for (count, col) in [
            (ag.endorsed, p.ink(theme::GREEN)),
            (ag.dissented, p.ink(CORAL)),
            (ag.withdrew, p.muted.gamma_multiply(0.70_f32)),
        ] {
            if count > 0 {
                segments[seg_len] = (count, col);
                seg_len += 1;
            }
        }
        let gap = if seg_len > 1 && inner.width() > 36.0_f32 {
            1.0_f32
        } else {
            0.0_f32
        };
        let usable = (inner.width() - gap * (seg_len.saturating_sub(1) as f32)).max(0.0_f32);
        let seg_r = radius.saturating_sub(1).max(1);
        let mut x = inner.left();
        for (idx, &(count, col)) in segments[..seg_len].iter().enumerate() {
            let is_last_filled = idx + 1 == seg_len && unsigned == 0;
            let seg_w = if is_last_filled {
                (inner.right() - x).max(0.0_f32)
            } else {
                (usable * (count as f32 / denom as f32)).max(2.0_f32)
            };
            if x < inner.right() && seg_w > 0.0_f32 {
                let x_end = (x + seg_w).min(inner.right());
                let seg_rect = egui::Rect::from_min_max(
                    pos2(x, inner.top()),
                    pos2(x_end, inner.bottom()),
                );
                let corners = egui::CornerRadius {
                    nw: if idx == 0 { seg_r } else { 1 },
                    sw: if idx == 0 { seg_r } else { 1 },
                    ne: if is_last_filled { seg_r } else { 1 },
                    se: if is_last_filled { seg_r } else { 1 },
                };
                painter.rect_filled(seg_rect, corners, col);
            }
            x += seg_w + gap;
        }
        if unsigned > 0 && x < inner.right() - 2.0_f32 {
            let hatch_col = if dark {
                p.hairline.gamma_multiply(0.95_f32)
            } else {
                p.muted.gamma_multiply(0.70_f32)
            };
            let mut hx = x + 3.0_f32;
            let dy = inner.height();
            while hx < inner.right() - 1.0_f32 {
                let x0 = hx.min(inner.right() - 0.8_f32);
                let x1 = (hx - dy * 0.65_f32).max(x + 0.8_f32);
                painter.line_segment(
                    [
                        pos2(x0, inner.top() + 0.4_f32),
                        pos2(x1, inner.bottom() - 0.4_f32),
                    ],
                    Stroke::new(0.65_f32, hatch_col),
                );
                hx += 5.0_f32;
            }
        }
        if denom > 1 && denom <= 12 {
            let tick_col = if dark {
                p.canvas.gamma_multiply(0.65_f32)
            } else {
                p.text.gamma_multiply(0.22_f32)
            };
            for seat in 1..denom {
                let tx = inner.left() + inner.width() * (seat as f32 / denom as f32);
                painter.line_segment(
                    [pos2(tx, inner.top()), pos2(tx, inner.bottom())],
                    Stroke::new(0.75_f32, tick_col),
                );
            }
        }
    }

    resp.on_hover_ui(on_hover);
}

fn paint_agreement_position_chip(
    ui: &mut Ui,
    text: &str,
    tone: Color32,
    tooltip: &str,
    p: theme::Palette,
    dark: bool,
) {
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let rich = design::semibold(text, 10.5_f32).color(ink);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let size = vec2(
        (galley.size().x + 10.0_f32).ceil(),
        (galley.size().y + 3.0_f32).ceil().max(17.0_f32),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(8),
            fill,
            Stroke::new(0.75_f32, border),
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(
            pos2(
                rect.left() + 5.0_f32,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
    resp.on_hover_text(tooltip);
}

pub(super) fn paint_team_agreements_section(
    ui: &mut Ui,
    view: &View,
    works: &[&WorkNode],
    max_visible: usize,
    actions: &mut Actions,
) {
    let items: Vec<(&WorkNode, &AgreementSummary)> = works
        .iter()
        .flat_map(|&w| w.agreements.iter().map(move |ag| (w, ag)))
        .collect();
    if items.is_empty() {
        return;
    }

    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let multi_work = works.len() > 1;
    let (active_items, withdrawn_items): (
        Vec<(&WorkNode, &AgreementSummary)>,
        Vec<(&WorkNode, &AgreementSummary)>,
    ) = items.into_iter().partition(|(_, ag)| !ag.is_withdrawn());

    let active_total = active_items.len();
    let withdrawn_total = withdrawn_items.len();
    let dissented_agreements = active_items
        .iter()
        .filter(|(_, ag)| ag.dissented > 0)
        .count();
    let consensus_agreements = active_items
        .iter()
        .filter(|(_, ag)| ag.has_consensus())
        .count();
    let quorum_agreements = active_items
        .iter()
        .filter(|(_, ag)| ag.has_quorum())
        .count();

    let (primary_meta, primary_meta_col, card_tone) = if active_total == 0 {
        (format!("{withdrawn_total} withdrawn"), p.muted, None)
    } else if dissented_agreements > 0 {
        (
            format!("{active_total} · ! {dissented_agreements} dissent"),
            p.ink(CORAL),
            Some(CORAL),
        )
    } else if consensus_agreements == active_total {
        (
            format!("✓ {active_total} consensus"),
            p.ink(theme::GREEN),
            Some(theme::GREEN),
        )
    } else if quorum_agreements == active_total {
        (
            format!("✓ {active_total} quorum"),
            p.ink(p.accent),
            Some(p.accent),
        )
    } else if quorum_agreements > consensus_agreements {
        (
            format!("{quorum_agreements}/{active_total} quorum"),
            p.ink(p.accent),
            None,
        )
    } else {
        (
            format!("{consensus_agreements}/{active_total} consensus"),
            p.muted,
            None,
        )
    };

    ui.add_space(12.0_f32);
    ui.horizontal(|ui| {
        design::quiet_section_label(ui, "Team agreements");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut job = egui::text::LayoutJob::default();
            job.append(
                &primary_meta,
                0.0_f32,
                egui::TextFormat {
                    font_id: FontId::monospace(10.0_f32),
                    color: primary_meta_col,
                    ..Default::default()
                },
            );
            if active_total > 0 && withdrawn_total > 0 {
                job.append(
                    &format!(" · {withdrawn_total} withdrawn"),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::monospace(10.0_f32),
                        color: p.muted,
                        ..Default::default()
                    },
                );
            }
            ui.label(job);
        });
    });
    ui.add_space(4.0_f32);

    editorial_card(ui, card_tone, |ui| {
        let shown_count = active_total.min(max_visible);
        for (idx, &(w, ag)) in active_items.iter().take(shown_count).enumerate() {
            if idx > 0 {
                hairline_divider(ui);
            }
            let signed = ag
                .endorsed
                .saturating_add(ag.dissented)
                .saturating_add(ag.withdrew);
            let denom = ag.participants.max(signed);
            let ratio_denom = if ag.participants > 0 {
                ag.participants
            } else {
                denom
            };
            let has_consensus = ag.has_consensus();
            let has_quorum = ag.has_quorum();
            let title = non_empty(&ag.title)
                .map(|t| clip(t, 64))
                .unwrap_or_else(|| clip(&ag.reference, 40));

            if multi_work && !w.title.trim().is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(clip(&w.title, 38))
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    )
                    .truncate(),
                );
            }

            ui.add(egui::Label::new(design::semibold(&title, 12.0_f32).color(p.text)).wrap())
                .on_hover_ui(|ui| paint_agreement_hover_ui(ui, view, w, ag, multi_work, false));

            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                let ratio_col = if ag.dissented > 0 {
                    p.ink(CORAL)
                } else if has_consensus {
                    p.ink(theme::GREEN)
                } else if has_quorum {
                    p.ink(p.accent)
                } else {
                    p.muted
                };
                ui.label(
                    design::mono_bold(format!("{}/{ratio_denom}", ag.endorsed), 10.5_f32)
                        .color(ratio_col),
                )
                .on_hover_ui(|ui| paint_agreement_hover_ui(ui, view, w, ag, multi_work, false));

                if ag.dissented > 0 {
                    status_pill(ui, &format!("! {} dissent", ag.dissented), CORAL, false);
                } else if has_consensus {
                    status_pill(ui, "✓ consensus", theme::GREEN, false);
                } else if has_quorum {
                    status_pill(ui, "✓ quorum", p.accent, false);
                }
                if ag.withdrew > 0 {
                    mono_badge(ui, &format!("{} withdrew", ag.withdrew), p.muted);
                }
                if !ag.current_brief {
                    mono_badge(ui, "prior brief", p.amber);
                }
            });

            ui.add_space(4.0_f32);
            paint_agreement_consensus_bar(
                ui,
                ag,
                |ui| paint_agreement_hover_ui(ui, view, w, ag, multi_work, false),
                p,
                dark,
            );
            if !ag.member_positions.is_empty() {
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
                    for (pid, pos) in &ag.member_positions {
                        let full_name = view.model.label(pid);
                        let short_name = clip(full_name, 14);
                        let pos_trimmed = pos.trim();
                        let (glyph, tone, pos_label) =
                            if pos_trimmed.eq_ignore_ascii_case("endorse") {
                                ("✓", theme::GREEN, "Endorsed")
                            } else if pos_trimmed.eq_ignore_ascii_case("dissent") {
                                ("!", CORAL, "Dissented")
                            } else if pos_trimmed.eq_ignore_ascii_case("withdraw") {
                                ("·", p.muted, "Withdrew")
                            } else {
                                ("·", p.muted, pos_trimmed)
                            };
                        paint_agreement_position_chip(
                            ui,
                            &format!("{glyph} {short_name}"),
                            tone,
                            &format!("{full_name} · {pos_label}"),
                            p,
                            dark,
                        );
                    }
                });
            }
        }

        if !withdrawn_items.is_empty() {
            if shown_count > 0 {
                hairline_divider(ui);
            }
            let withdrawn_scope_id = if works.len() == 1 {
                works[0].id.clone()
            } else if let Some(wid) = view.scope_work {
                wid.to_owned()
            } else {
                let mut ids: Vec<&str> = works.iter().map(|w| w.id.as_str()).collect();
                ids.sort_unstable();
                ids.join(",")
            };
            egui::CollapsingHeader::new(
                RichText::new(format!("Withdrawn proposals ({withdrawn_total})"))
                    .size(11.5_f32)
                    .color(p.muted),
            )
            .id_salt(("team-agreements-withdrawn", withdrawn_scope_id))
            .default_open(active_items.is_empty())
            .show(ui, |ui| {
                for (idx, &(w, ag)) in withdrawn_items.iter().enumerate() {
                    if idx > 0 {
                        hairline_divider(ui);
                    }
                    let title = non_empty(&ag.title)
                        .map(|t| clip(t, 64))
                        .unwrap_or_else(|| clip(&ag.reference, 40));

                    if multi_work && !w.title.trim().is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(clip(&w.title, 38))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            )
                            .truncate(),
                        );
                    }

                    ui.add(
                        egui::Label::new(RichText::new(&title).size(11.5_f32).color(p.muted))
                            .wrap(),
                    )
                    .on_hover_ui(|ui| paint_agreement_hover_ui(ui, view, w, ag, multi_work, true));

                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                        status_pill(ui, "withdrawn", p.muted, false);
                        if let Some(author) = non_empty(&ag.author) {
                            ui.label(
                                RichText::new(view.model.label(author))
                                    .size(10.5_f32)
                                    .color(p.muted),
                            )
                            .on_hover_ui(|ui| {
                                paint_agreement_hover_ui(ui, view, w, ag, multi_work, true)
                            });
                        }
                        if ag.withdrew > 0 {
                            mono_badge(ui, &format!("{} withdrew", ag.withdrew), p.muted);
                        }
                        if !ag.current_brief {
                            mono_badge(ui, "prior brief", p.muted);
                        }
                    });
                }
            });
        }

        hairline_divider(ui);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
            if compact_action_button(ui, "Agreement book ↗", p.accent, true)
                .on_hover_text("Open Agreement book to inspect terms and positions")
                .clicked()
            {
                actions.push(Action::OpenTool(Tool::Agreements));
            }
            if active_total > shown_count {
                let rem = active_total - shown_count;
                ui.label(
                    RichText::new(format!("+{rem} more"))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.muted),
                );
            }
        });
    });
}
