//! Inline Needs-you strip with smart signal-to-noise:
//! - Shows urgent operator blockers (open requests, paused controls, complete
//!   deliveries awaiting review) in a warm-tinted inline strip with direct
//!   in-place actions.
//! - When urgent items are empty and the workspace is quiet, shows a single
//!   calm 28px strip for unreviewed partial deliveries.
//! - When actively running with no urgent blockers, renders nothing (0px).
use super::{
    model::{clip, DeliveryNode, Need, NeedKind},
    Action, Actions, Focus, Tool, View,
};
use crate::desktop::{design, fmt::counted, theme};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind,
    TextStyle, TextWrapMode, WidgetText,
};
use std::{borrow::Cow, sync::Arc};

const MAX_VISIBLE: usize = 24;
const ITEM_GAP: f32 = 5.0_f32;
const SEP_W: f32 = 5.0_f32;
const PILL_LEFT_PAD: f32 = 7.0_f32;
const PILL_SIGIL_ZONE: f32 = 19.0_f32;
const PILL_DOT_ZONE: f32 = 12.0_f32;
const PILL_DIV_PAD: f32 = 7.0_f32;
const PILL_RIGHT_PAD: f32 = 9.0_f32;

fn need_urgency_rank(kind: NeedKind) -> u8 {
    match kind {
        NeedKind::UncertainEffect => 0,
        NeedKind::Paused => 1,
        NeedKind::RejectionLoop { .. } => 2,
        NeedKind::Request => 3,
        NeedKind::UnownedOutcome => 4,
        NeedKind::Review => 5,
    }
}

fn is_critical_need(kind: NeedKind) -> bool {
    matches!(
        kind,
        NeedKind::UncertainEffect | NeedKind::RejectionLoop { .. }
    )
}

/// 4-stop horizontal alpha gradient fade `Mesh` ramping to **100% opaque `solid_bg`**
/// so pill text never bleeds through or hard-slices under `‹` / `+N more ›` badges.
fn paint_horizontal_scroll_fade_mesh(
    painter: &egui::Painter,
    rect: Rect,
    solid_bg: Color32,
    fade_to_right: bool,
) {
    if !rect.is_finite() || !rect.is_positive() {
        return;
    }
    let w = rect.width();
    let h = rect.height();
    if w <= 0.5_f32 || h <= 0.5_f32 {
        return;
    }
    let (r, g, b) = (solid_bg.r(), solid_bg.g(), solid_bg.b());
    const STOPS: [(f32, u8); 4] = [
        (0.00_f32, 0),
        (0.38_f32, 64),
        (0.74_f32, 204),
        (1.00_f32, 255),
    ];
    design::paint_pooled_mesh(painter, 8, 6, |mesh| {
        mesh.reserve_vertices(8);
        mesh.reserve_triangles(6);
        for (idx, &(t, alpha)) in STOPS.iter().enumerate() {
            let x = if fade_to_right {
                rect.left() + w * t
            } else {
                rect.right() - w * t
            };
            let col = if alpha == 0 {
                Color32::TRANSPARENT
            } else if alpha == 255 {
                Color32::from_rgb(r, g, b)
            } else {
                Color32::from_rgba_unmultiplied(r, g, b, alpha)
            };
            mesh.colored_vertex(pos2(x, rect.top()), col);
            mesh.colored_vertex(pos2(x, rect.bottom()), col);
            if idx > 0 {
                let prev = ((idx - 1) * 2) as u32;
                let curr = (idx * 2) as u32;
                mesh.add_triangle(prev, prev + 1, curr + 1);
                mesh.add_triangle(prev, curr + 1, curr);
            }
        }
    });
}

struct OverflowLayout {
    overflow_right: bool,
    hidden_total: usize,
    badge: Option<(Arc<egui::Galley>, f32)>,
    clean_cut_x: Option<f32>,
}

struct PreparedNeed<'a> {
    need: &'a Need,
    persona_id: Option<&'a str>,
    tone: Color32,
    is_critical: bool,
    target: Focus,
    selected: bool,
    split_cta: bool,
    is_paused: bool,
    cta_disabled: bool,
    hover: Cow<'a, str>,
    summary_galley: Arc<egui::Galley>,
    cta_galley: Arc<egui::Galley>,
    lead_zone_w: f32,
    pill_w: f32,
    pill_h: f32,
    x0: f32,
    x1: f32,
}

/// Paint the strip as a bottom panel (sits above the timeline).
pub(super) fn show(ctx: &egui::Context, view: &View, focus: &mut Focus, actions: &mut Actions) {
    let scope_work = view.scope_work;
    let any_live = view.model.pulse.live > 0;
    let mut visible: Vec<&Need> = view
        .model
        .urgent_needs()
        .filter(|need| match scope_work {
            Some(w) => need.work.as_deref() == Some(w) || need.work.is_none(),
            None => true,
        })
        .collect();

    if !visible.is_empty() {
        visible.sort_by_key(|n| need_urgency_rank(n.kind));
        let urgent_count = visible.len();
        let partial_included = if !any_live {
            let mut partial_reviews: Vec<&Need> = view
                .model
                .needs
                .iter()
                .filter(|need| {
                    !need.urgent
                        && need.kind == NeedKind::Review
                        && match scope_work {
                            Some(w) => need.work.as_deref() == Some(w),
                            None => true,
                        }
                })
                .collect();
            partial_reviews.sort_by_key(|n| std::cmp::Reverse(n.seq));
            let count = partial_reviews.len();
            visible.extend(partial_reviews);
            count
        } else {
            0
        };
        let total_needs = visible.len();
        visible.truncate(MAX_VISIBLE);

        let dark = ctx.style().visuals.dark_mode;
        let p = theme::Palette::new(dark);
        let allow_tooltips = !view.dialog_open
            && !view.overlay_open
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none());
        let has_critical = visible.iter().any(|n| is_critical_need(n.kind));
        let strip_tone = if has_critical { p.coral } else { p.amber };
        let bg = p.panel.lerp_to_gamma(
            strip_tone,
            if dark {
                if has_critical { 0.085_f32 } else { 0.072_f32 }
            } else {
                0.055_f32
            },
        );
        let strip_ink = p.ink_on(strip_tone, bg);
        let bar = egui::TopBottomPanel::bottom("stage-needs")
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(bg)
                    .inner_margin(egui::Margin::symmetric(14, 5)),
            )
            .show(ctx, |ui| {
                let avail_w = ui.available_width();
                let compact_needs = avail_w < 680.0_f32;
                let mut scroll_nudge_left = false;
                let mut scroll_nudge_right = false;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;

                    // Clickable `• NEEDS YOU · N ↗` header opening Tool::Inbox
                    let heading_txt = if compact_needs {
                        format!("NEEDS · {total_needs} ↗")
                    } else {
                        format!("NEEDS YOU · {total_needs} ↗")
                    };
                    let hdr_galley = WidgetText::from(
                        design::semibold(&heading_txt, 10.5_f32)
                            .color(strip_ink)
                            .extra_letter_spacing(0.85_f32),
                    )
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                    let hdr_w = (12.0_f32 + hdr_galley.size().x + 8.0_f32).ceil();
                    let hdr_h = (hdr_galley.size().y + 6.0_f32).ceil().max(22.0_f32);
                    let (hdr_rect, mut hdr_resp) =
                        ui.allocate_exact_size(vec2(hdr_w, hdr_h), Sense::click());
                    let hdr_hovered = hdr_resp.hovered() || hdr_resp.has_focus();
                    if hdr_hovered {
                        let hfill = bg.lerp_to_gamma(
                            strip_tone,
                            if dark { 0.22_f32 } else { 0.14_f32 },
                        );
                        ui.painter().rect_filled(hdr_rect, CornerRadius::same(6), hfill);
                        ui.painter().rect_stroke(
                            hdr_rect,
                            CornerRadius::same(6),
                            Stroke::new(0.8_f32, p.border_for(strip_tone)),
                            StrokeKind::Inside,
                        );
                    }
                    let dot_c = pos2(hdr_rect.left() + 6.0_f32, hdr_rect.center().y);
                    ui.painter()
                        .circle_filled(dot_c, 4.6_f32, strip_ink.gamma_multiply(0.24_f32));
                    ui.painter().circle_filled(dot_c, 2.8_f32, strip_ink);
                    ui.painter().galley(
                        pos2(
                            hdr_rect.left() + 14.0_f32,
                            hdr_rect.center().y - hdr_galley.size().y * 0.5_f32,
                        ),
                        hdr_galley,
                        strip_ink,
                    );
                    hdr_resp = hdr_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if allow_tooltips && hdr_resp.hovered() {
                        let tip = if partial_included > 0 {
                            format!(
                                "Open Needs you inbox ({urgent_count} urgent + {partial_included} partial awaiting review)"
                            )
                        } else {
                            "Open Needs you inbox".to_owned()
                        };
                        hdr_resp = hdr_resp.on_hover_text(tip);
                    }
                    if hdr_resp.clicked() {
                        actions.push(Action::OpenTool(Tool::Inbox));
                    }

                    let mut scroll_area = egui::ScrollArea::horizontal()
                        .id_salt("stage-needs-scroll")
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        );
                    let nudge_id = egui::Id::new("stage-needs-scroll-nudge");
                    let pending_offset = ctx.data_mut(|d| d.remove_temp::<f32>(nudge_id));
                    if let Some(off) = pending_offset {
                        scroll_area = scroll_area.horizontal_scroll_offset(off);
                    }
                    let scroll_out = scroll_area.show_viewport(ui, |ui, viewport| {
                        let strip_clip = ui.clip_rect();
                        let origin_x = ui.cursor().min.x;
                        let scroll_x = viewport.min.x.max(0.0_f32);
                        let view_w = viewport.width().max(strip_clip.width());
                        let max_pill_w = if visible.len() == 1 {
                            (view_w - 4.0_f32).clamp(150.0_f32, 520.0_f32)
                        } else if view_w >= 680.0_f32 {
                            ((view_w - 118.0_f32) * 0.5_f32).clamp(240.0_f32, 360.0_f32)
                        } else {
                            (view_w - 28.0_f32).clamp(160.0_f32, 360.0_f32)
                        };

                        // Deterministic single-pass measurement: shape each visible pill once,
                        // compute exact local/screen extents, and derive the overflow reserve &
                        // clean clip boundary on THIS frame with zero 1-frame-lagged repaints.
                        let mut prepared: Vec<PreparedNeed<'_>> =
                            Vec::with_capacity(visible.len());
                        let mut local_x = 0.0_f32;
                        for (idx, &need) in visible.iter().enumerate() {
                            if idx > 0 {
                                local_x += ITEM_GAP + SEP_W + ITEM_GAP;
                            }
                            let item_p = prepare_item(
                                ui,
                                view,
                                need,
                                focus,
                                compact_needs,
                                max_pill_w,
                                origin_x + local_x,
                                p,
                            );
                            local_x += item_p.pill_w;
                            prepared.push(item_p);
                        }
                        let overflow = total_needs.saturating_sub(MAX_VISIBLE);
                        let more_galley = (overflow > 0).then(|| {
                            let more_ink = p.ink_on(p.muted, bg);
                            WidgetText::from(
                                design::medium(format!("+{overflow} more"), 11.5_f32)
                                    .color(more_ink),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Body,
                            )
                        });
                        let total_content_w = if let Some(ref g) = more_galley {
                            local_x + ITEM_GAP + SEP_W + ITEM_GAP + g.size().x
                        } else {
                            local_x
                        };

                        let overflow_right = total_content_w > view_w + 2.0_f32
                            && scroll_x + view_w < total_content_w - 2.0_f32;
                        let mut hidden_total = overflow.max(1);
                        let mut badge: Option<(Arc<egui::Galley>, f32)> = None;
                        let mut clean_cut_x: Option<f32> = None;

                        if overflow_right {
                            let mut vis_right = strip_clip.right();
                            let mut last_clean_right: Option<f32> = None;
                            let mut has_clipped_chip = false;
                            for _ in 0..3 {
                                let badge_txt = format!("+{hidden_total} more ›");
                                let galley = WidgetText::from(design::semibold(
                                    &badge_txt,
                                    10.5_f32,
                                ))
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Extend),
                                    f32::INFINITY,
                                    TextStyle::Small,
                                );
                                let badge_w = (galley.size().x + 14.0_f32).ceil();
                                let reserve = if strip_clip.width() >= badge_w + 14.0_f32 {
                                    badge_w + 10.0_f32
                                } else {
                                    0.0_f32
                                };
                                vis_right = (strip_clip.right() - reserve).max(strip_clip.left());
                                let mut offscreen_count = 0usize;
                                last_clean_right = None;
                                has_clipped_chip = false;
                                for item_p in &prepared {
                                    if item_p.x1 <= vis_right - 2.0_f32 {
                                        if item_p.x1 > strip_clip.left() {
                                            last_clean_right = Some(item_p.x1);
                                        }
                                    } else {
                                        has_clipped_chip = true;
                                        if item_p.x0 >= vis_right - 4.0_f32
                                            || item_p.x1 > vis_right - 2.0_f32
                                        {
                                            offscreen_count += 1;
                                        }
                                    }
                                }
                                let next_hidden = offscreen_count.saturating_add(overflow).max(1);
                                badge = Some((galley, badge_w));
                                if next_hidden == hidden_total {
                                    break;
                                }
                                hidden_total = next_hidden;
                            }
                            if scroll_x < 1.0_f32 && has_clipped_chip {
                                clean_cut_x = last_clean_right.map(|x| x + 2.0_f32);
                            }
                            let clip_right = match clean_cut_x {
                                Some(cut) if cut > strip_clip.left() && cut < vis_right => cut,
                                _ => vis_right,
                            };
                            if clip_right < strip_clip.right() {
                                ui.set_clip_rect(Rect::from_min_max(
                                    strip_clip.min,
                                    pos2(clip_right, strip_clip.bottom()),
                                ));
                            }
                        }

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = ITEM_GAP;
                            ui.spacing_mut().button_padding = egui::vec2(8.0_f32, 3.0_f32);
                            for (idx, item_p) in prepared.into_iter().enumerate() {
                                if idx > 0 {
                                    separator(ui, p);
                                }
                                paint_prepared_item(
                                    ui,
                                    view,
                                    item_p,
                                    focus,
                                    actions,
                                    allow_tooltips,
                                    p,
                                    bg,
                                    dark,
                                );
                            }
                            if let Some(galley) = more_galley {
                                separator(ui, p);
                                ui.add(egui::Label::new(galley).selectable(false));
                            }
                        });

                        OverflowLayout {
                            overflow_right,
                            hidden_total,
                            badge,
                            clean_cut_x,
                        }
                    });
                    let overflow_left = scroll_out.state.offset.x > 2.0_f32;
                    if overflow_left
                        && paint_left_overflow_fade(
                            ui,
                            scroll_out.inner_rect,
                            bg,
                            strip_tone,
                            allow_tooltips,
                            p,
                            dark,
                        )
                    {
                        scroll_nudge_left = true;
                    }
                    let layout = scroll_out.inner;
                    if layout.overflow_right
                        && paint_overflow_fade(
                            ui,
                            scroll_out.inner_rect,
                            bg,
                            strip_tone,
                            layout.hidden_total,
                            layout.badge,
                            layout.clean_cut_x,
                            allow_tooltips,
                            p,
                            dark,
                        )
                    {
                        scroll_nudge_right = true;
                    }
                    if scroll_nudge_left {
                        let raw_next =
                            scroll_out.state.offset.x - scroll_out.inner_rect.width() * 0.65_f32;
                        let next_off = if raw_next < 8.0_f32 { 0.0_f32 } else { raw_next };
                        ctx.data_mut(|d| d.insert_temp(nudge_id, next_off));
                        ctx.request_repaint();
                    } else if scroll_nudge_right {
                        let next_off = (scroll_out.state.offset.x
                            + scroll_out.inner_rect.width() * 0.65_f32)
                            .min(
                                (scroll_out.content_size.x - scroll_out.inner_rect.width())
                                    .max(0.0_f32),
                            );
                        ctx.data_mut(|d| d.insert_temp(nudge_id, next_off));
                        ctx.request_repaint();
                    }
                });
            });
        let r = bar.response.rect;
        let strip_painter = ctx.layer_painter(bar.response.layer_id);
        strip_painter.rect_filled(
            Rect::from_min_max(pos2(r.left(), r.top()), pos2(r.left() + 3.0_f32, r.bottom())),
            CornerRadius::ZERO,
            strip_ink,
        );
        strip_painter.line_segment(
            [
                Pos2::new(r.left(), r.top() + 0.5_f32),
                Pos2::new(r.right(), r.top() + 0.5_f32),
            ],
            Stroke::new(
                1.0_f32,
                strip_tone.gamma_multiply(if dark { 0.40_f32 } else { 0.28_f32 }),
            ),
        );
        return;
    }

    // No urgent blockers: stay completely silent (0px) while the ensemble is active.
    let is_quiet = !view.model.pulse.runner && view.model.pulse.live == 0;
    if !is_quiet {
        return;
    }

    let partial_count = match scope_work {
        Some(sw) => view
            .model
            .deliveries
            .iter()
            .filter(|d| is_unreviewed_partial(d) && d.work == sw)
            .count(),
        None => view.model.unreviewed_partial_count(),
    };
    if partial_count == 0 {
        return;
    }

    let dark = ctx.style().visuals.dark_mode;
    let p = theme::Palette::new(dark);
    let bg = p
        .panel
        .lerp_to_gamma(p.header, if dark { 0.28_f32 } else { 0.22_f32 });
    let bar = egui::TopBottomPanel::bottom("stage-needs-quiet")
        .resizable(false)
        .exact_height(28.0_f32)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(bg)
                .inner_margin(egui::Margin::symmetric(14, 4)),
        )
        .show(ctx, |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                let link_ink = p.ink_on(p.accent, bg);
                let link = ui
                    .add(
                        egui::Button::new(
                            design::semibold("Review latest →", 11.5_f32).color(link_ink),
                        )
                        .frame(false)
                        .wrap_mode(TextWrapMode::Extend),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if link.clicked() {
                    let latest = view.model.deliveries.iter().find(|d| {
                        is_unreviewed_partial(d) && view.scope_work.is_none_or(|sw| d.work == sw)
                    });
                    if let Some(d) = latest {
                        *focus = Focus::Delivery(d.reference.clone());
                        actions.push(Action::OpenDeliveryReader {
                            reference: d.reference.clone(),
                            artifact: None,
                        });
                    }
                    actions.push(Action::FilterDeliveriesReview);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    let muted_ink = p.ink_on(p.muted, bg);
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(5.0_f32, 5.0_f32), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), 2.5_f32, muted_ink.gamma_multiply(0.8_f32));
                    let summary = format!(
                        "{} available to review",
                        counted(partial_count as u64, "partial delivery", "partial deliveries")
                    );
                    ui.add(
                        egui::Label::new(design::medium(summary, 11.5_f32).color(muted_ink))
                            .truncate()
                            .selectable(false),
                    );
                });
            });
        });
    let r = bar.response.rect;
    ctx.layer_painter(bar.response.layer_id).line_segment(
        [
            Pos2::new(r.left(), r.top() + 0.5_f32),
            Pos2::new(r.right(), r.top() + 0.5_f32),
        ],
        Stroke::new(
            1.0_f32,
            if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
    );
}

fn is_unreviewed_partial(d: &DeliveryNode) -> bool {
    !d.reviewed
        && d.accepted.is_none()
        && !matches!(d.scope.as_str(), "complete" | "claimed_complete")
}

fn paint_left_overflow_fade(
    ui: &mut egui::Ui,
    rect: Rect,
    bg: Color32,
    strip_tone: Color32,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    if !rect.is_finite() || !rect.is_positive() {
        return false;
    }
    let galley = WidgetText::from(design::semibold("‹", 12.0_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let badge_w = (galley.size().x + 12.0_f32).ceil().max(22.0_f32);
    let badge_h = (galley.size().y + 4.0_f32).clamp(18.0_f32, rect.height().max(18.0_f32));
    if rect.width() < badge_w + 48.0_f32 {
        return false;
    }

    let solid_bg = Color32::from_rgb(bg.r(), bg.g(), bg.b());
    let solid_right = (rect.left() + badge_w + 8.0_f32).min(rect.right());
    let solid_rect = Rect::from_min_max(
        pos2(rect.left() - 4.0_f32, rect.top() - 2.0_f32),
        pos2(solid_right, rect.bottom() + 2.0_f32),
    );
    let painter = ui.painter().with_clip_rect(ui.clip_rect().union(solid_rect));
    painter.rect_filled(solid_rect, CornerRadius::ZERO, solid_bg);

    let fade_w = 28.0_f32.min((rect.right() - solid_right).max(0.0_f32));
    if fade_w >= 4.0_f32 {
        let fade_rect = Rect::from_min_max(
            pos2(solid_right, rect.top() - 1.0_f32),
            pos2(solid_right + fade_w, rect.bottom() + 1.0_f32),
        );
        paint_horizontal_scroll_fade_mesh(&painter, fade_rect, solid_bg, false);
    }

    let badge_rect = Rect::from_min_size(
        pos2(rect.left() + 2.0_f32, rect.center().y - badge_h * 0.5_f32),
        vec2(badge_w, badge_h),
    );
    let mut resp = ui
        .interact(
            badge_rect,
            ui.id().with("stage-needs-prev-badge"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if allow_tooltips {
        resp = resp.on_hover_ui(|ui| {
            ui.label("Scroll left to view earlier items");
        });
    }
    let badge_fill = bg.lerp_to_gamma(
        strip_tone,
        if resp.hovered() {
            if dark { 0.28_f32 } else { 0.18_f32 }
        } else if dark {
            0.18_f32
        } else {
            0.12_f32
        },
    );
    let ink = p.ink_on(strip_tone, badge_fill);
    painter.rect_filled(badge_rect, CornerRadius::same(9), badge_fill);
    painter.rect_stroke(
        badge_rect,
        CornerRadius::same(9),
        Stroke::new(0.85_f32, p.border_for(strip_tone)),
        StrokeKind::Inside,
    );
    let gsz = galley.size();
    painter.galley(
        pos2(
            badge_rect.center().x - gsz.x * 0.5_f32,
            badge_rect.center().y - gsz.y * 0.5_f32 - 0.5_f32,
        ),
        galley,
        ink,
    );
    resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn paint_overflow_fade(
    ui: &mut egui::Ui,
    rect: Rect,
    bg: Color32,
    strip_tone: Color32,
    hidden_count: usize,
    precomputed_badge: Option<(Arc<egui::Galley>, f32)>,
    clean_cut_x: Option<f32>,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    if !rect.is_finite() || !rect.is_positive() {
        return false;
    }
    let (galley, badge_w) = match precomputed_badge {
        Some(b) => b,
        None => {
            let badge_txt = format!("+{hidden_count} more ›");
            let g = WidgetText::from(design::semibold(&badge_txt, 10.5_f32)).into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            );
            let w = (g.size().x + 14.0_f32).ceil();
            (g, w)
        }
    };
    let badge_h = (galley.size().y + 5.0_f32).clamp(18.0_f32, rect.height().max(18.0_f32));
    if rect.width() < badge_w + 14.0_f32 {
        return false;
    }
    // Paint a solid opaque panel backing across the right overflow zone. When unscrolled and
    // a chip would otherwise leave a ~25px stub peeking beside `+N more ›`, extend the solid
    // backing cleanly to the right edge of the last fully fitting chip so zero stub peeks.
    let solid_bg = Color32::from_rgb(bg.r(), bg.g(), bg.b());
    let default_solid_left = (rect.right() - badge_w - 10.0_f32).max(rect.left());
    let applied_cut = clean_cut_x.filter(|&x| x > rect.left() && x < default_solid_left);
    let solid_left = applied_cut.unwrap_or(default_solid_left);
    let solid_rect = Rect::from_min_max(
        pos2(solid_left, rect.top() - 2.0_f32),
        pos2(rect.right() + 4.0_f32, rect.bottom() + 2.0_f32),
    );
    let painter = ui.painter().with_clip_rect(ui.clip_rect().union(solid_rect));
    painter.rect_filled(solid_rect, CornerRadius::ZERO, solid_bg);

    // 28px 4-stop 100%-opaque horizontal fade strictly before the overflow badge.
    if applied_cut.is_none() {
        let fade_w = 28.0_f32.min((solid_left - rect.left()).max(0.0_f32));
        if fade_w >= 4.0_f32 {
            let fade_rect = Rect::from_min_max(
                pos2(solid_left - fade_w, rect.top() - 1.0_f32),
                pos2(solid_left, rect.bottom() + 1.0_f32),
            );
            paint_horizontal_scroll_fade_mesh(&painter, fade_rect, solid_bg, true);
        }
    }

    let badge_rect = Rect::from_min_size(
        pos2(
            (rect.right() - badge_w - 2.0_f32).max(solid_left + 2.0_f32),
            rect.center().y - badge_h * 0.5_f32,
        ),
        vec2(badge_w.min((rect.width() - 4.0_f32).max(1.0_f32)), badge_h),
    );
    let mut resp = ui
        .interact(badge_rect, ui.id().with("stage-needs-more-badge"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if allow_tooltips {
        resp = resp.on_hover_ui(|ui| {
            ui.label("Scroll to view more items needing your attention");
        });
    }
    let badge_fill = bg.lerp_to_gamma(
        strip_tone,
        if resp.hovered() {
            if dark { 0.28_f32 } else { 0.18_f32 }
        } else if dark {
            0.18_f32
        } else {
            0.12_f32
        },
    );
    let ink = p.ink_on(strip_tone, badge_fill);
    painter.rect_filled(badge_rect, CornerRadius::same(9), badge_fill);
    painter.rect_stroke(
        badge_rect,
        CornerRadius::same(9),
        Stroke::new(0.85_f32, p.border_for(strip_tone)),
        StrokeKind::Inside,
    );
    let gsz = galley.size();
    painter.galley(
        pos2(badge_rect.center().x - gsz.x * 0.5_f32, badge_rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
    resp.clicked()
}

fn separator(ui: &mut egui::Ui, p: theme::Palette) {
    let (sep, _) = ui.allocate_exact_size(egui::vec2(SEP_W, 16.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(sep.center().x, sep.top() + 2.0_f32),
            Pos2::new(sep.center().x, sep.bottom() - 2.0_f32),
        ],
        Stroke::new(
            0.75_f32,
            if p.dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
    );
}

fn paused_label(view: &View, need: &Need) -> String {
    let verb = if need.title.ends_with("canceled") {
        "canceled"
    } else {
        "paused"
    };
    if need.reference == "global" {
        format!("All scheduling {verb}")
    } else if need.reference == "admission" {
        if verb == "canceled" {
            "New calls canceled".to_owned()
        } else {
            "Draining (new calls paused)".to_owned()
        }
    } else if let Some(id) = need.persona.as_deref().filter(|id| !id.is_empty()) {
        format!("{} {verb}", view.model.label(id))
    } else if let Some(w) = need.work.as_deref().filter(|w| !w.is_empty()) {
        format!("{} {verb}", clip(view.model.work_title(w), 36))
    } else {
        capitalize(&clip(&need.title, 44))
    }
}

fn capitalize(text: &str) -> String {
    let mut out = text.trim().to_owned();
    if let Some(first) = out.chars().next() {
        let upper = first.to_uppercase().to_string();
        out.replace_range(..first.len_utf8(), &upper);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn prepare_item<'a>(
    ui: &egui::Ui,
    view: &View,
    need: &'a Need,
    focus: &Focus,
    compact: bool,
    max_pill_w: f32,
    x0: f32,
    p: theme::Palette,
) -> PreparedNeed<'a> {
    let (tone, cta_label, target) = match need.kind {
        NeedKind::Request => (p.amber, "Reply →", Focus::Request(need.reference.clone())),
        NeedKind::Paused => (
            p.amber,
            "Resume →",
            if let Some(id) = need.persona.as_deref().filter(|id| !id.is_empty()) {
                Focus::Persona(id.to_owned())
            } else if let Some(w) = need.work.as_deref().filter(|w| !w.is_empty()) {
                Focus::Work(w.to_owned())
            } else {
                Focus::None
            },
        ),
        NeedKind::UncertainEffect => (
            p.coral,
            "Inspect →",
            if let Some(id) = need.persona.as_deref().filter(|id| !id.is_empty()) {
                Focus::Persona(id.to_owned())
            } else if let Some(w) = need.work.as_deref().filter(|w| !w.is_empty()) {
                Focus::Work(w.to_owned())
            } else {
                Focus::None
            },
        ),
        NeedKind::RejectionLoop { seq, .. } => (
            p.coral,
            if seq.is_some() { "Inspect →" } else { "Focus →" },
            need.persona
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| Focus::Persona(id.to_owned()))
                .unwrap_or(Focus::None),
        ),
        NeedKind::UnownedOutcome => (
            p.amber,
            "Assign →",
            Focus::Outcome(need.reference.clone()),
        ),
        NeedKind::Review => (p.teal, "Review →", Focus::Delivery(need.reference.clone())),
    };

    let persona_id = need
        .persona
        .as_deref()
        .filter(|id| view.model.persona(id).is_some());
    let who = persona_id.map(|id| view.model.label(id));
    let title_cap = if compact { 26 } else { 52 };
    let text = match need.kind {
        NeedKind::Paused => paused_label(view, need),
        NeedKind::UncertainEffect => match who {
            Some(who) => format!("{who} · uncertain · {}", clip(&need.title, title_cap)),
            None => format!("Uncertain · {}", clip(&need.title, title_cap)),
        },
        NeedKind::RejectionLoop { count, .. } => match who {
            Some(who) => format!("{who} · {count} rejected"),
            None => clip(&need.title, title_cap),
        },
        NeedKind::UnownedOutcome => format!("Unowned · {}", clip(&need.title, title_cap)),
        NeedKind::Request => match who {
            Some(who) => format!("{who} asks · {}", clip(&need.title, title_cap)),
            None => clip(&need.title, title_cap + 4),
        },
        NeedKind::Review => match who {
            Some(who) => format!(
                "{who} {} · {}",
                if need.urgent { "delivered" } else { "partial" },
                clip(&need.title, title_cap.saturating_sub(4).max(20))
            ),
            None => clip(&need.title, title_cap + 4),
        },
    };
    let cta_galley = WidgetText::from(design::semibold(cta_label, 11.5_f32))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);

    let lead_zone_w = if persona_id.is_some() {
        PILL_SIGIL_ZONE
    } else {
        PILL_DOT_ZONE
    };
    let fixed_chrome_w = PILL_LEFT_PAD
        + lead_zone_w
        + PILL_DIV_PAD * 2.0_f32
        + 1.0_f32
        + cta_galley.size().x
        + PILL_RIGHT_PAD;
    let max_summary_w = (max_pill_w - fixed_chrome_w).max(64.0_f32);
    let summary_galley = WidgetText::from(design::medium(&text, 11.5_f32)).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        max_summary_w,
        TextStyle::Small,
    );

    let hover: Cow<'a, str> = if !need.detail.is_empty() {
        Cow::Borrowed(need.detail.as_str())
    } else if matches!(need.kind, NeedKind::Paused | NeedKind::RejectionLoop { .. }) {
        Cow::Owned(text)
    } else {
        Cow::Borrowed(need.title.as_str())
    };

    let raw_pill_w = fixed_chrome_w + summary_galley.size().x.min(max_summary_w);
    let raw_pill_h = summary_galley
        .size()
        .y
        .max(cta_galley.size().y)
        .max(14.0_f32)
        + 7.0_f32;
    let pill_w = raw_pill_w.ceil();
    let pill_h = raw_pill_h.ceil().max(24.0_f32);

    let selected = target != Focus::None && *focus == target;
    let is_paused = matches!(need.kind, NeedKind::Paused);
    let split_cta = is_paused && target != Focus::None;
    let cta_disabled = is_paused && view.busy;
    let is_critical = is_critical_need(need.kind);

    PreparedNeed {
        need,
        persona_id,
        tone,
        is_critical,
        target,
        selected,
        split_cta,
        is_paused,
        cta_disabled,
        hover,
        summary_galley,
        cta_galley,
        lead_zone_w,
        pill_w,
        pill_h,
        x0,
        x1: x0 + pill_w,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_prepared_item(
    ui: &mut egui::Ui,
    view: &View,
    item: PreparedNeed<'_>,
    focus: &mut Focus,
    actions: &mut Actions,
    allow_tooltips: bool,
    p: theme::Palette,
    strip_bg: Color32,
    dark: bool,
) {
    let PreparedNeed {
        need,
        persona_id,
        tone,
        is_critical,
        target,
        selected,
        split_cta,
        is_paused,
        cta_disabled,
        hover,
        summary_galley,
        cta_galley,
        lead_zone_w,
        pill_w,
        pill_h,
        ..
    } = item;

    let click = paint_compound_need_pill(
        ui,
        view,
        persona_id,
        summary_galley,
        cta_galley,
        lead_zone_w,
        pill_w,
        pill_h,
        tone,
        is_critical,
        selected,
        split_cta,
        is_paused || matches!(need.kind, NeedKind::Request | NeedKind::Review),
        cta_disabled,
        hover.as_ref(),
        allow_tooltips,
        p,
        strip_bg,
        dark,
    );

    match need.kind {
        NeedKind::RejectionLoop { seq, .. } => {
            if click != CompoundPillClick::None {
                if target != Focus::None {
                    *focus = target;
                }
                if let Some(rej_seq) = seq {
                    actions.push(Action::OpenRejection(rej_seq));
                }
            }
        }
        NeedKind::Review => {
            if click != CompoundPillClick::None {
                if target != Focus::None {
                    *focus = target;
                }
                actions.push(Action::OpenDeliveryReader {
                    reference: need.reference.clone(),
                    artifact: None,
                });
            }
        }
        NeedKind::Request
        | NeedKind::UncertainEffect
        | NeedKind::UnownedOutcome => {
            if click != CompoundPillClick::None && target != Focus::None {
                *focus = target;
            }
        }
        NeedKind::Paused => match click {
            CompoundPillClick::Action => {
                if !view.busy {
                    actions.push(Action::Enable(need.reference.clone()));
                }
            }
            CompoundPillClick::Summary => {
                if target != Focus::None {
                    *focus = target;
                } else if !view.busy {
                    actions.push(Action::Enable(need.reference.clone()));
                }
            }
            CompoundPillClick::None => {}
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompoundPillClick {
    None,
    Summary,
    Action,
}

#[allow(clippy::too_many_arguments)]
fn paint_compound_need_pill(
    ui: &mut egui::Ui,
    view: &View,
    persona_id: Option<&str>,
    summary_galley: Arc<egui::Galley>,
    cta_galley: Arc<egui::Galley>,
    lead_zone_w: f32,
    pill_w: f32,
    pill_h: f32,
    tone: Color32,
    is_critical: bool,
    selected: bool,
    split_cta: bool,
    rich_cta: bool,
    cta_disabled: bool,
    hover: &str,
    allow_tooltips: bool,
    p: theme::Palette,
    strip_bg: Color32,
    dark: bool,
) -> CompoundPillClick {
    let base_fill = if selected {
        p.selection
    } else {
        strip_bg.lerp_to_gamma(
            tone,
            if is_critical {
                if dark { 0.18_f32 } else { 0.11_f32 }
            } else if dark {
                0.12_f32
            } else {
                0.08_f32
            },
        )
    };

    let (rect, resp) = ui.allocate_exact_size(vec2(pill_w, pill_h), Sense::click());
    let divider_x = (rect.left()
        + PILL_LEFT_PAD
        + lead_zone_w
        + summary_galley.size().x
        + PILL_DIV_PAD)
        .min(rect.right() - cta_galley.size().x - PILL_RIGHT_PAD - PILL_DIV_PAD - 1.0_f32);
    let cta_rect = Rect::from_min_max(pos2(divider_x, rect.top()), rect.max);
    let hovered = resp.hovered() || resp.has_focus();
    let pointer_on_cta = hovered && ui.rect_contains_pointer(cta_rect);
    let cta_hovered = pointer_on_cta || (!split_cta && hovered);

    let fill = if selected {
        p.selection
    } else if hovered && !(split_cta && pointer_on_cta) {
        strip_bg.lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.16_f32 })
    } else {
        base_fill
    };
    let cta_fill = if rich_cta && !cta_disabled {
        if selected {
            p.selection.lerp_to_gamma(
                tone,
                if cta_hovered {
                    if dark { 0.40_f32 } else { 0.30_f32 }
                } else if dark {
                    0.26_f32
                } else {
                    0.20_f32
                },
            )
        } else {
            strip_bg.lerp_to_gamma(
                tone,
                if cta_hovered {
                    if dark { 0.42_f32 } else { 0.32_f32 }
                } else if is_critical {
                    if dark { 0.32_f32 } else { 0.24_f32 }
                } else if dark {
                    0.24_f32
                } else {
                    0.16_f32
                },
            )
        }
    } else if split_cta && pointer_on_cta && !cta_disabled {
        strip_bg.lerp_to_gamma(tone, if dark { 0.30_f32 } else { 0.20_f32 })
    } else {
        fill
    };

    let ink = p.ink_on(tone, fill);
    let summary_col = if selected {
        p.ink_on(p.text, fill)
    } else {
        p.text.lerp_to_gamma(ink, if dark { 0.35_f32 } else { 0.42_f32 })
    };
    let cta_ink = if cta_disabled {
        p.ink_on(p.muted_subtle(), cta_fill)
    } else {
        p.ink_on(tone, cta_fill)
    };
    let border_col = if selected {
        ink.gamma_multiply(0.92_f32)
    } else if hovered {
        ink.gamma_multiply(0.78_f32)
    } else if is_critical {
        ink.gamma_multiply(0.58_f32)
    } else {
        ink.gamma_multiply(0.42_f32)
    };

    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(12), fill);
    if cta_fill != fill {
        painter.rect_filled(
            cta_rect,
            CornerRadius {
                nw: 0,
                ne: 12,
                sw: 0,
                se: 12,
            },
            cta_fill,
        );
    }
    painter.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(if selected { 1.4_f32 } else { 0.85_f32 }, border_col),
        StrokeKind::Inside,
    );

    let cy = rect.center().y;
    let mut x = rect.left() + PILL_LEFT_PAD;
    if let Some(pid) = persona_id {
        let sig_rect = Rect::from_center_size(pos2(x + 7.0_f32, cy), vec2(14.0_f32, 14.0_f32));
        view.paint_sigil(ui, sig_rect, pid);
    } else {
        let dot_c = pos2(x + 3.2_f32, cy);
        if is_critical {
            painter.circle_filled(dot_c, 4.2_f32, ink.gamma_multiply(0.24_f32));
        }
        painter.circle_filled(dot_c, 2.7_f32, ink);
    }
    x += lead_zone_w;

    let s_sz = summary_galley.size();
    let summary_clip = Rect::from_min_max(
        pos2(x, rect.top()),
        pos2((divider_x - PILL_DIV_PAD + 1.0_f32).max(x), rect.bottom()),
    );
    painter
        .with_clip_rect(summary_clip.intersect(ui.clip_rect()))
        .galley(pos2(x, cy - s_sz.y * 0.5_f32), summary_galley, summary_col);

    let (div_top, div_bot, div_col) = if rich_cta && !cta_disabled {
        (
            rect.top() + 2.0_f32,
            rect.bottom() - 2.0_f32,
            ink.gamma_multiply(0.45_f32),
        )
    } else {
        (
            rect.top() + 4.5_f32,
            rect.bottom() - 4.5_f32,
            ink.gamma_multiply(0.32_f32),
        )
    };
    painter.line_segment(
        [pos2(divider_x, div_top), pos2(divider_x, div_bot)],
        Stroke::new(0.8_f32, div_col),
    );

    let c_sz = cta_galley.size();
    painter.galley(
        pos2(divider_x + 1.0_f32 + PILL_DIV_PAD, cy - c_sz.y * 0.5_f32),
        cta_galley,
        cta_ink,
    );

    let cursor = if cta_disabled && (!split_cta || pointer_on_cta) {
        egui::CursorIcon::Default
    } else {
        egui::CursorIcon::PointingHand
    };
    let mut resp = resp.on_hover_cursor(cursor);
    if allow_tooltips {
        let tip = if split_cta && pointer_on_cta {
            "Resume paused scheduling"
        } else {
            hover
        };
        resp = resp.on_hover_ui(|ui| {
            ui.label(tip);
        });
    }
    if !resp.clicked() {
        return CompoundPillClick::None;
    }
    if resp
        .interact_pointer_pos()
        .is_some_and(|pt| pt.x >= divider_x)
    {
        CompoundPillClick::Action
    } else {
        CompoundPillClick::Summary
    }
}
