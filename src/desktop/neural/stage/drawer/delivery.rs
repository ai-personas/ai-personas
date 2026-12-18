//! `Focus::Delivery` delivery inspection, inline review controls, and artifact
//! rows for the right Focus drawer.
use super::{
    compact_action_button, count_label, delivery_verdict, drawer_message_markdown, editorial_card,
    hairline_divider, heading, humanize_token, mono_badge, non_empty, persona_chip,
    quick_peek::paint_quick_peek_card, secondary_link, section, section_with_meta, status_pill,
    timeline_section_if_any, work_chip, State, CORAL, TEAL,
};
use super::super::{
    canvas::StageDeltaView,
    clock,
    model::{DeliveryArtifact, Node},
    Action, Actions, Focus, Tool, View,
};
use super::super::super::widgets::{dual_border, dual_wash, palette_is_dark};
use crate::desktop::{
    delta::{service::DeltaService, FileRevisionLedger},
    design, document,
    fmt::format_bytes,
    theme,
};
use eframe::egui::{self, pos2, vec2, Color32, FontId, RichText, Sense, Stroke, Ui};

// ---------------------------------------------------------------------------
// Shared Non-Overlapping Drawer Scroll Body (with reserved `▾ More` footer)
// ---------------------------------------------------------------------------

/// Strictly bounded vertical scroll body with a dedicated, non-overlapping
/// bottom `▾ More` footer row whenever additional content exists below the fold.
/// Reserving a separate footer strip below the clipped `ScrollArea` guarantees
/// `▾ More` never paints over text inside Timeline, Persona, or Work drawers,
/// and clamping to `avail.height()` prevents overflowing bottom-pinned composers.
pub(super) fn scroll_body_with_footer(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    top_margin: i8,
    bottom_margin: i8,
    add_contents: impl FnOnce(&mut Ui),
) {
    let avail = ui.available_rect_before_wrap().intersect(ui.clip_rect());
    if avail.height() <= 1.0_f32 || avail.width() <= 1.0_f32 {
        return;
    }
    let body_w = avail.width();
    let body_h = avail.height();
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let nudge_id = ui.id().with(("drawer-scroll-nudge", &id_salt));
    let has_more_id = ui.id().with(("drawer-scroll-has-more", &id_salt));

    const FOOTER_H: f32 = 28.0_f32;
    let can_show_footer = body_w >= 72.0_f32 && body_h >= 96.0_f32;
    let footer_reserved = can_show_footer
        && ui
            .ctx()
            .data(|d| d.get_temp::<bool>(has_more_id))
            .unwrap_or(false);
    let scroll_h = if footer_reserved {
        (body_h - FOOTER_H).max(40.0_f32)
    } else {
        body_h
    };

    let outer_spacing = ui.spacing().item_spacing;
    ui.allocate_ui_with_layout(
        vec2(body_w, body_h),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(body_w);
            ui.set_max_width(body_w);
            ui.set_max_height(body_h);
            ui.spacing_mut().item_spacing.y = 0.0_f32;
            ui.visuals_mut().clip_rect_margin = 0.0_f32;
            let outer_clip = ui.max_rect().intersect(ui.clip_rect());
            ui.set_clip_rect(outer_clip);

            // Strictly clipped ScrollArea occupies ONLY `scroll_h` above any footer.
            let mut real_content_h = 0.0_f32;
            let mut scroll_clip = outer_clip;
            let scroll_out = ui
                .allocate_ui_with_layout(
                    vec2(body_w, scroll_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(body_w);
                        ui.set_max_width(body_w);
                        ui.set_max_height(scroll_h);
                        ui.spacing_mut().item_spacing = outer_spacing;
                        ui.visuals_mut().clip_rect_margin = 0.0_f32;
                        scroll_clip = ui.max_rect().intersect(outer_clip);
                        ui.set_clip_rect(scroll_clip);

                        let mut scroll = egui::ScrollArea::vertical()
                            .id_salt(id_salt)
                            .max_width(body_w)
                            .max_height(scroll_h)
                            .auto_shrink([false, false]);
                        if let Some(off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
                            scroll = scroll.vertical_scroll_offset(off);
                        }
                        scroll.show(ui, |ui| {
                            let content_top = ui.cursor().top();
                            let inner_w = (body_w - 14.0_f32)
                                .max(120.0_f32)
                                .min((body_w - 10.0_f32).max(40.0_f32));
                            egui::Frame::new()
                                .inner_margin(egui::Margin {
                                    left: 0,
                                    right: 10,
                                    top: top_margin,
                                    bottom: 0,
                                })
                                .show(ui, |ui| {
                                    ui.set_width(inner_w);
                                    ui.set_max_width(inner_w);
                                    add_contents(ui);
                                    let real_content_bottom = ui.min_rect().bottom();
                                    real_content_h =
                                        (real_content_bottom - content_top).max(0.0_f32);
                                    let trailing = f32::from(bottom_margin.max(0)) + 8.0_f32;
                                    if trailing > 0.0_f32 {
                                        ui.add_space(trailing);
                                    }
                                });
                        })
                    },
                )
                .inner;

            let real_max_offset =
                (real_content_h - scroll_out.inner_rect.height()).max(0.0_f32);
            let scroll_max_offset =
                (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
            let overflows_full = real_content_h > body_h + 4.0_f32;
            let next_has_more = can_show_footer
                && overflows_full
                && real_max_offset > 4.0_f32
                && scroll_out.state.offset.y < real_max_offset - 4.0_f32;

            if next_has_more != footer_reserved {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(has_more_id, next_has_more));
                ui.ctx().request_repaint();
            }

            let panel_bg = Color32::from_rgb(p.panel.r(), p.panel.g(), p.panel.b());

            // Subtle 8px internal fade inside `scroll_clip` right above the footer divider
            if footer_reserved && next_has_more {
                let fade_h = 8.0_f32.min(scroll_clip.height());
                if fade_h > 0.5_f32 && scroll_clip.width() > 0.5_f32 {
                    let fade_rect = egui::Rect::from_min_max(
                        pos2(scroll_clip.left(), scroll_clip.bottom() - fade_h),
                        scroll_clip.max,
                    );
                    let top_col = Color32::TRANSPARENT;
                    let bot_col = Color32::from_rgba_unmultiplied(
                        panel_bg.r(),
                        panel_bg.g(),
                        panel_bg.b(),
                        if dark { 184 } else { 196 },
                    );
                    let mut mesh = egui::Mesh::default();
                    mesh.colored_vertex(fade_rect.left_top(), top_col);
                    mesh.colored_vertex(fade_rect.right_top(), top_col);
                    mesh.colored_vertex(fade_rect.right_bottom(), bot_col);
                    mesh.colored_vertex(fade_rect.left_bottom(), bot_col);
                    mesh.add_triangle(0, 1, 2);
                    mesh.add_triangle(0, 2, 3);
                    ui.painter()
                        .with_clip_rect(scroll_clip)
                        .add(egui::Shape::mesh(mesh));
                }
            }

            // Dedicated non-overlapping solid 28px footer bar strictly below the ScrollArea.
            if footer_reserved {
                let (_, footer_rect) = ui.allocate_space(vec2(body_w, FOOTER_H));
                let footer_clip = footer_rect.intersect(outer_clip);
                if footer_clip.height() >= 1.0_f32 {
                    let painter = ui.painter().with_clip_rect(footer_clip);
                    painter.rect_filled(footer_rect, egui::CornerRadius::ZERO, panel_bg);
                    if next_has_more && footer_clip.height() >= 18.0_f32 {
                        painter.line_segment(
                            [
                                pos2(footer_rect.left(), footer_rect.top() + 0.5_f32),
                                pos2(footer_rect.right(), footer_rect.top() + 0.5_f32),
                            ],
                            Stroke::new(1.0_f32, p.border),
                        );

                        let galley = egui::WidgetText::from(design::mono_bold("▾ More", 9.5_f32))
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Small,
                            );
                        let gsz = galley.size();
                        let pill_w = (gsz.x + 14.0_f32)
                            .ceil()
                            .min((footer_rect.width() - 8.0_f32).max(24.0_f32));
                        let pill_h = 18.0_f32;
                        let pill_rect = egui::Rect::from_center_size(
                            pos2(footer_rect.center().x, footer_rect.center().y + 0.5_f32),
                            vec2(pill_w, pill_h),
                        );
                        let hit_h = 24.0_f32.min((footer_rect.height() - 2.0_f32).max(22.0_f32));
                        let hit_rect = egui::Rect::from_center_size(
                            pill_rect.center(),
                            vec2((pill_w + 10.0_f32).min(footer_rect.width()), hit_h),
                        )
                        .intersect(footer_clip);
                        let resp = ui
                            .interact(hit_rect, nudge_id.with("more-btn"), Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Scroll down to see more");
                        let hovered = resp.hovered() || resp.has_focus();
                        let fill = if hovered {
                            dual_wash(p, dark, p.accent)
                        } else {
                            p.field
                        };
                        let fill = Color32::from_rgb(fill.r(), fill.g(), fill.b());
                        let ink = if hovered {
                            p.ink_on(p.accent, fill)
                        } else {
                            p.ink_on(p.muted, fill)
                        };
                        let border = if hovered {
                            dual_border(p, dark, p.accent)
                        } else {
                            p.border
                        };
                        painter.rect(
                            pill_rect,
                            egui::CornerRadius::same(9),
                            fill,
                            Stroke::new(0.8_f32, border),
                            egui::StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(
                                pill_rect.center().x - gsz.x * 0.5_f32,
                                pill_rect.center().y - gsz.y * 0.5_f32,
                            ),
                            galley,
                            ink,
                        );
                        if resp.clicked() {
                            let step = (scroll_h * 0.65_f32).max(110.0_f32);
                            let raw = scroll_out.state.offset.y + step;
                            let next = if real_max_offset - raw < 24.0_f32 {
                                scroll_max_offset
                            } else {
                                raw.min(scroll_max_offset)
                            };
                            ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
                            ui.ctx().request_repaint();
                        }
                    }
                }
            }
        },
    );
}

// ---------------------------------------------------------------------------
// 5. Focus::Delivery(ref) — Delivery Inspection & Direct Review
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn delivery(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    reference: &str,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(d) = model.delivery(reference) else {
        let p = theme::palette(ui);
        heading(ui, "Delivery", None, None, reference, focus, actions, true);
        hairline_divider(ui);
        ui.add_space(4.0_f32);
        editorial_card(ui, None, |ui| {
            let msg = if model.deliveries.is_empty() {
                "No deliveries yet."
            } else {
                "Delivery not found."
            };
            ui.label(RichText::new(msg).size(12.0_f32).color(p.muted));
        });
        return;
    };
    let p = theme::palette(ui);

    // Reset transient inline return state & auto-peek primary artifact when switching deliveries
    if state.return_delivery != reference {
        state.return_delivery = reference.to_owned();
        state.return_open = false;
        state.return_note.clear();
        state.peek_ref = d.artifacts.first().map(|a| a.reference.clone());
    }

    let (verdict_label, verdict_tone) = delivery_verdict(d, p);
    let ts_crumb = d
        .issued_created
        .filter(|&ts| ts > 0)
        .map(|ts| format!("{} UTC", clock(ts)));

    let scope_label = humanize_token(&d.scope);
    let eyebrow = if scope_label.is_empty() {
        "Delivery".to_owned()
    } else {
        format!("Delivery · {scope_label}")
    };
    let header_w = ui.available_width().max(80.0_f32);
    ui.allocate_ui_with_layout(
        vec2(header_w, 0.0_f32),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(header_w);
            ui.set_max_width(header_w);
            heading(
                ui,
                &eyebrow,
                None,
                ts_crumb.as_deref(),
                &d.title,
                focus,
                actions,
                true,
            );
            hairline_divider(ui);
        },
    );

    scroll_body_with_footer(ui, ("stage-drawer-delivery", reference), 4, 16, |ui| {
    // Owner + Work chips + compact verdict stamp
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
        status_pill(ui, verdict_label, verdict_tone, false);
        if !d.owner.is_empty() {
            ui.label(RichText::new("by").size(11.5_f32).color(p.muted));
            persona_chip(ui, view, &d.owner, focus);
        }
        if !d.work.is_empty() {
            ui.label(RichText::new("for").size(11.5_f32).color(p.muted));
            work_chip(ui, model, &d.work, focus);
        }
    });

    // Summary / Supported Use (rendered markdown — surfaced first so results are immediately readable)
    if let Some(su) = non_empty(&d.supported_use) {
        section(ui, "Summary & supported use");
        editorial_card(ui, None, |ui| {
            drawer_message_markdown(ui, su, 12.5_f32);
        });
    }

    // Files & Artifacts ({count}) with inline quick-peek preview
    section_with_meta(ui, &format!("Files & artifacts ({})", d.artifacts.len()), None);
    if d.artifacts.is_empty() {
        editorial_card(ui, None, |ui| {
            ui.label(
                RichText::new("No artifacts attached.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
        });
    } else {
        editorial_card(ui, None, |ui| {
            for (idx, artifact) in d.artifacts.iter().enumerate() {
                if idx > 0 {
                    hairline_divider(ui);
                }
                let badge = non_empty(artifact.badge).unwrap_or("FILE");
                let badge_col =
                    Color32::from_rgb(artifact.color[0], artifact.color[1], artifact.color[2]);
                let name = non_empty(&artifact.name)
                    .or_else(|| non_empty(&artifact.path))
                    .unwrap_or(&artifact.reference);
                let hover_path = non_empty(&artifact.path).unwrap_or(&artifact.reference);
                let meta = artifact_meta_label(artifact);
                let expanded = state.peek_ref.as_deref() == Some(artifact.reference.as_str());

                match artifact_row(
                    ui,
                    &artifact.reference,
                    badge,
                    badge_col,
                    name,
                    meta.as_deref(),
                    hover_path,
                    expanded,
                ) {
                    ArtifactRowAction::OpenFull => {
                        actions.push(Action::OpenResource(artifact.reference.clone()));
                    }
                    ArtifactRowAction::TogglePeek => {
                        if expanded {
                            state.peek_ref = None;
                        } else {
                            state.peek_ref = Some(artifact.reference.clone());
                        }
                    }
                    ArtifactRowAction::None => {}
                }

                if state.peek_ref.as_deref() == Some(artifact.reference.as_str()) {
                    ui.add_space(4.0_f32);
                    paint_quick_peek_card(
                        ui,
                        view,
                        state,
                        ledger,
                        delta_service,
                        delta_view,
                        artifact,
                    );
                    ui.add_space(2.0_f32);
                }
            }
        });
    }

    // Checks & Review Card
    section(ui, "Checks & review");
    let current_brief = model
        .work(&d.work)
        .map(|w| w.brief.trim())
        .unwrap_or("");
    let mandate = d.mandate.trim();
    let brief = if !mandate.is_empty() {
        mandate
    } else {
        current_brief
    };
    let brief_amended =
        !mandate.is_empty() && !current_brief.is_empty() && mandate != current_brief;
    let inline_guard = if brief_amended {
        Some("The work brief was amended after this edition was issued. Open Delivery desk to confirm brief terms before recording your review.")
    } else if brief.is_empty() {
        Some("Brief reference unavailable for inline review.")
    } else {
        None
    };
    let inline_review_allowed = inline_guard.is_none();
    if !inline_review_allowed {
        state.return_open = false;
    }

    let card_tone = if (d.checks_failed > 0 || d.peer_concern > 0) && d.accepted != Some(true) {
        CORAL
    } else {
        verdict_tone
    };
    editorial_card(ui, Some(card_tone), |ui| {
        // Status stamp + checks summary
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
            status_pill(ui, verdict_label, verdict_tone, false);
            if d.checks > 0 {
                if d.checks_passed > 0 {
                    status_pill(ui, &format!("✓ {} passed", d.checks_passed), theme::GREEN, false);
                }
                if d.checks_failed > 0 {
                    status_pill(ui, &format!("! {} failed", d.checks_failed), CORAL, false);
                }
                if d.checks_passed == 0 && d.checks_failed == 0 {
                    status_pill(ui, &count_label(d.checks, "check", "checks"), p.muted, false);
                }
            } else {
                ui.label(
                    RichText::new("No automated checks recorded")
                        .size(11.5_f32)
                        .color(p.muted),
                );
            }
        });

        // Peer review summary strip (visible inline without opening Delivery Desk)
        if d.peer_supported > 0 || d.peer_concern > 0 || d.peer_inconclusive > 0 {
            ui.add_space(6.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
                ui.label(design::caption("Peer reviews", p.muted));
                if d.peer_supported > 0 {
                    status_pill(
                        ui,
                        &format!("✓ {} supported", d.peer_supported),
                        theme::GREEN,
                        false,
                    );
                }
                if d.peer_concern > 0 {
                    status_pill(
                        ui,
                        &format!("! {}", count_label(d.peer_concern, "concern", "concerns")),
                        CORAL,
                        false,
                    );
                }
                if d.peer_inconclusive > 0 {
                    status_pill(
                        ui,
                        &format!("? {} inconclusive", d.peer_inconclusive),
                        p.amber,
                        false,
                    );
                }
            });
        }

        // Individual peer review findings (reviewer + verdict + criterion + finding preview)
        if !d.peer_review_items.is_empty() {
            ui.add_space(6.0_f32);
            if d.peer_supported == 0 && d.peer_concern == 0 && d.peer_inconclusive == 0 {
                ui.label(design::caption("Peer reviews", p.muted));
                ui.add_space(4.0_f32);
            }
            for (idx, (reviewer_id, verdict, criterion, finding)) in
                d.peer_review_items.iter().enumerate()
            {
                if idx > 0 {
                    hairline_divider(ui);
                }
                let verdict_trimmed = verdict.trim();
                let (verdict_label, verdict_col): (std::borrow::Cow<'static, str>, Color32) =
                    if verdict_trimmed.eq_ignore_ascii_case("supported") {
                        ("Supported".into(), theme::GREEN)
                    } else if verdict_trimmed.eq_ignore_ascii_case("concern") {
                        ("Concern".into(), CORAL)
                    } else if verdict_trimmed.eq_ignore_ascii_case("inconclusive") {
                        ("Inconclusive".into(), p.amber)
                    } else if verdict_trimmed.is_empty() {
                        ("Reviewed".into(), p.muted)
                    } else {
                        (humanize_token(verdict_trimmed).into(), p.muted)
                    };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                    status_pill(ui, &verdict_label, verdict_col, false);
                    if !reviewer_id.trim().is_empty() {
                        if model.persona(reviewer_id).is_some() {
                            persona_chip(ui, view, reviewer_id, focus);
                        } else {
                            ui.label(
                                design::semibold(model.label(reviewer_id), 11.5_f32)
                                    .color(p.ink(view.color(reviewer_id))),
                            );
                        }
                    }
                    if let Some(crit) = non_empty(criterion) {
                        let crit_excerpt = document::excerpt(crit, 96);
                        if !crit_excerpt.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    design::semibold(crit_excerpt, 11.5_f32).color(p.text),
                                )
                                .wrap(),
                            );
                        }
                    }
                });
                if let Some(find) = non_empty(finding) {
                    let preview = document::excerpt(find, 220);
                    if !preview.is_empty() {
                        ui.add_space(2.0_f32);
                        let resp = ui.add(
                            egui::Label::new(
                                RichText::new(&preview).size(11.5_f32).color(p.muted),
                            )
                            .wrap(),
                        );
                        if preview != find {
                            resp.on_hover_text(find);
                        }
                    }
                }
            }
        }

        // Expandable individual checks_list
        if !d.checks_list.is_empty() {
            ui.add_space(6.0_f32);
            egui::CollapsingHeader::new(
                RichText::new(format!("Recorded checks ({})", d.checks_list.len()))
                    .size(11.5_f32)
                    .color(p.muted),
            )
            .id_salt(("delivery-checks", reference))
            .default_open(d.checks_failed > 0)
            .show(ui, |ui| {
                for (idx, chk) in d.checks_list.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(3.0_f32);
                    }
                    let (mark, mark_col) = if chk.passed {
                        ("✓", p.ink(theme::GREEN))
                    } else {
                        ("!", p.ink(CORAL))
                    };
                    let inner = ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
                        ui.label(design::mono_bold(mark, 12.0_f32).color(mark_col));
                        if let Some(purpose) = non_empty(&chk.purpose) {
                            let purpose_text = document::excerpt(purpose, 180);
                            if !purpose_text.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(purpose_text).size(12.0_f32).color(p.text),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                        if let Some(prog) = non_empty(&chk.program) {
                            mono_badge(ui, prog, if chk.passed { TEAL } else { CORAL });
                        }
                    });
                    if chk.seq > 0 {
                        let rect = inner.response.rect.expand2(vec2(2.0_f32, 1.0_f32));
                        let chk_seq = chk.seq;
                        let resp = ui
                            .interact(
                                rect,
                                ui.make_persistent_id(("delivery-chk", reference, idx)),
                                Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                ui.label(format!("Inspect check event #{chk_seq}"));
                            });
                        if resp.hovered() {
                            ui.painter().rect_stroke(
                                rect,
                                4,
                                Stroke::new(0.75_f32, p.border),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if resp.clicked() {
                            *focus = Focus::Event(chk.seq);
                        }
                    }
                }
            });
        }

        // Direct Inline Accept / Return Controls
        ui.add_space(8.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
            let accept_label = if d.accepted == Some(true) {
                "Accepted ✓"
            } else {
                "Accept"
            };
            let can_accept = !view.busy && inline_review_allowed && d.accepted != Some(true);
            let accept_resp = ui
                .add_enabled_ui(can_accept, |ui| theme::primary_btn(ui, accept_label))
                .inner;
            let accept_resp = if let Some(msg) = inline_guard.filter(|_| d.accepted != Some(true)) {
                accept_resp.on_disabled_hover_text(msg)
            } else {
                accept_resp
            };
            if accept_resp.clicked() {
                actions.push(Action::ReviewDelivery {
                    delivery: reference.to_owned(),
                    brief: brief.to_owned(),
                    reject: false,
                    reason: "Accepted from Stage".to_owned(),
                });
                state.return_open = false;
                state.return_note.clear();
            }

            let can_return_toggle = !view.busy && inline_review_allowed;
            let return_label = if state.return_open && inline_review_allowed {
                "Return ▾"
            } else {
                "Return…"
            };
            let return_resp = ui
                .add_enabled_ui(can_return_toggle, |ui| {
                    theme::tinted_btn(ui, return_label, CORAL)
                })
                .inner;
            let return_resp = if let Some(msg) = inline_guard {
                return_resp.on_disabled_hover_text(msg)
            } else {
                return_resp
            };
            if return_resp.clicked() {
                state.return_open = !state.return_open;
            }
        });

        if let Some(msg) = inline_guard {
            ui.add_space(5.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(msg)
                        .size(11.0_f32)
                        .color(if brief_amended { p.ink(p.amber) } else { p.muted }),
                )
                .wrap(),
            );
        }

        if state.return_open && inline_review_allowed {
            ui.add_space(6.0_f32);
            let edit_id = ui.make_persistent_id(("delivery-return-note", reference));
            let has_focus = ui.memory(|m| m.has_focus(edit_id));
            let shortcut =
                egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Enter);
            let shortcut_send =
                has_focus && ui.input_mut(|i| i.consume_shortcut(&shortcut));
            ui.add(
                egui::TextEdit::multiline(&mut state.return_note)
                    .id(edit_id)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .margin(egui::Margin::symmetric(8, 6))
                    .hint_text("Note what should change before accepting…"),
            );
            ui.add_space(5.0_f32);
            let can_return =
                !view.busy && inline_review_allowed && !state.return_note.trim().is_empty();
            let mut do_return = shortcut_send && can_return;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                if compact_action_button(ui, "Send return", CORAL, can_return).clicked() {
                    do_return = true;
                }
                if secondary_link(ui, "Cancel").clicked() {
                    state.return_open = false;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} to send",
                            ui.ctx().format_shortcut(&shortcut)
                        ))
                        .monospace()
                        .size(10.0_f32)
                        .color(p.muted),
                    );
                });
            });
            if do_return {
                actions.push(Action::ReviewDelivery {
                    delivery: reference.to_owned(),
                    brief: brief.to_owned(),
                    reject: true,
                    reason: state.return_note.trim().to_owned(),
                });
                state.return_note.clear();
                state.return_open = false;
            }
        }

        hairline_divider(ui);
        ui.add_space(2.0_f32);
        if compact_action_button(ui, "Delivery desk & export ↗", p.accent, true)
            .on_hover_text("Open full Delivery desk to inspect all files and export package")
            .clicked()
        {
            actions.push(Action::OpenTool(Tool::Delivery));
        }
    });

    // Remaining Items (rendered markdown bullet list)
    if !d.remaining.is_empty() {
        section_with_meta(ui, "Remaining", Some(&format!("{}", d.remaining.len())));
        editorial_card(ui, None, |ui| {
            let list = d
                .remaining
                .iter()
                .map(|item| format!("- {}", item.trim()))
                .collect::<Vec<_>>()
                .join("\n");
            drawer_message_markdown(ui, &list, 12.2_f32);
        });
    }

    // Delivery Timeline (omitted when no events are recorded)
    timeline_section_if_any(
        ui,
        view,
        state,
        "Timeline",
        &Node::Delivery(reference.to_owned()),
        focus,
        25,
    );
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArtifactRowAction {
    None,
    TogglePeek,
    OpenFull,
}

fn artifact_meta_label(artifact: &DeliveryArtifact) -> Option<String> {
    match (artifact.revision, artifact.size) {
        (Some(v), Some(sz)) => Some(format!("v{v} · {}", format_bytes(sz))),
        (Some(v), None) => Some(format!("v{v}")),
        (None, Some(sz)) => Some(format_bytes(sz)),
        (None, None) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn artifact_row(
    ui: &mut Ui,
    reference: &str,
    badge: &str,
    badge_color: Color32,
    name: &str,
    meta: Option<&str>,
    hover_path: &str,
    expanded: bool,
) -> ArtifactRowAction {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let row_w = ui.available_width().max(80.0_f32);
    let row_h = 28.0_f32;
    let (rect, _) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());

    let open_size = 22.0_f32;
    let open_rect = egui::Rect::from_min_size(
        pos2(rect.right() - open_size - 2.0_f32, rect.center().y - open_size * 0.5_f32),
        vec2(open_size, open_size),
    );
    let toggle_rect = egui::Rect::from_min_max(
        rect.min,
        pos2((open_rect.left() - 3.0_f32).max(rect.left() + 12.0_f32), rect.bottom()),
    );

    let toggle_resp = ui
        .interact(
            toggle_rect,
            ui.make_persistent_id(("drawer-artifact-peek", reference)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            if expanded {
                ui.label(format!("{hover_path}\nClick to hide quick preview"));
            } else {
                ui.label(format!("{hover_path}\nClick to quick-peek preview"));
            }
        });
    let open_resp = ui
        .interact(
            open_rect,
            ui.make_persistent_id(("drawer-artifact-open", reference)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Open in full file viewer");

    let row_hovered = toggle_resp.hovered() || toggle_resp.has_focus();
    let open_hovered = open_resp.hovered() || open_resp.has_focus();
    let painter = ui.painter();

    if expanded {
        let tint = p.canvas.lerp_to_gamma(badge_color, if dark { 0.10_f32 } else { 0.06_f32 });
        painter.rect_filled(rect, 5, tint);
    } else if row_hovered {
        painter.rect_filled(rect, 5, p.hover);
    }

    // Subtle expand chevron
    painter.text(
        pos2(rect.left() + 7.0_f32, rect.center().y),
        egui::Align2::CENTER_CENTER,
        if expanded { "▾" } else { "▸" },
        FontId::monospace(9.5_f32),
        if expanded || row_hovered { p.text } else { p.muted },
    );

    // Auto-sized colored format badge pill (WCAG AA ink_on; handles GERBER/IPYNB cleanly)
    let fill = dual_wash(p, dark, badge_color);
    let ink = p.ink_on(badge_color, fill);
    let badge_galley = egui::WidgetText::from(design::mono_bold(badge, 9.5_f32).color(ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
    let badge_w = (badge_galley.size().x + 10.0_f32).max(40.0_f32);
    let badge_h = 18.0_f32;
    let badge_rect = egui::Rect::from_min_size(
        pos2(rect.left() + 14.0_f32, rect.center().y - badge_h * 0.5_f32),
        vec2(badge_w, badge_h),
    );
    painter.rect(
        badge_rect,
        4,
        fill,
        Stroke::new(0.75_f32, dual_border(p, dark, badge_color)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            badge_rect.center().x - badge_galley.size().x * 0.5_f32,
            badge_rect.center().y - badge_galley.size().y * 0.5_f32,
        ),
        badge_galley,
        ink,
    );

    // Optional right-aligned muted vN · size metadata
    let name_x = badge_rect.right() + 7.0_f32;
    let avail_mid = (open_rect.left() - name_x - 6.0_f32).max(24.0_f32);
    let meta_galley = meta.and_then(|m| {
        let g = egui::WidgetText::from(
            RichText::new(m).monospace().size(10.0_f32).color(p.muted),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        (avail_mid - g.size().x - 8.0_f32 >= 64.0_f32).then_some(g)
    });
    let meta_w = meta_galley.as_ref().map_or(0.0_f32, |g| g.size().x + 8.0_f32);
    let max_name_w = (avail_mid - meta_w).max(24.0_f32);

    // Truncated file name
    let name_rt = if expanded {
        design::semibold(name, 12.5_f32).color(p.text)
    } else {
        RichText::new(name).size(12.5_f32).color(p.text)
    };
    let galley = egui::WidgetText::from(name_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_name_w,
        egui::FontSelection::Default,
    );
    painter.galley(
        pos2(name_x, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        p.text,
    );

    if let Some(mg) = meta_galley {
        painter.galley(
            pos2(open_rect.left() - 6.0_f32 - mg.size().x, rect.center().y - mg.size().y * 0.5_f32),
            mg,
            p.muted,
        );
    }

    // Dedicated direct-open `↗` icon button on right
    if open_hovered {
        painter.rect(
            open_rect,
            4,
            p.panel,
            Stroke::new(0.8_f32, p.border),
            egui::StrokeKind::Inside,
        );
    }
    painter.text(
        open_rect.center(),
        egui::Align2::CENTER_CENTER,
        "↗",
        FontId::proportional(11.5_f32),
        if open_hovered { p.ink(TEAL) } else { p.muted },
    );

    if open_resp.clicked() {
        ArtifactRowAction::OpenFull
    } else if toggle_resp.clicked() {
        ArtifactRowAction::TogglePeek
    } else {
        ArtifactRowAction::None
    }
}
