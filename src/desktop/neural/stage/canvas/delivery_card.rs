//! Stage Canvas Column 3: Deliverables stream, filter tabs, delivery cards,
//! visual-only preview gating, and artifact decision metadata.
use super::super::super::widgets;
use super::super::{
    clock,
    model::{clip, DeliveryNode, Entry, Node, WorkNode},
    Action, Actions, Focus, Tool, View,
};
use super::{
    delta_stage::{
        compact_bytes, delta_is_visual, match_delivery_revision, revision_format_badge,
        revision_headline,
    },
    lit_opacity, stage_hover_text, tooltips_allowed, DeliveryFilter, DeliveryListCache, LitSet,
    StageDeltaView, State, COL_INSET_X,
};
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui as delta_ui, DeltaResult, FileRevision, FileRevisionLedger,
    },
    design, document, theme,
};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect, RichText, Sense,
    Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{collections::BTreeMap, sync::Arc};

const DELIVERY_CARD_H: f32 = 128.0_f32;

#[derive(Clone, Copy)]
struct DeliveryCardMetrics {
    card_h: f32,
    header_h: f32,
    title_h: f32,
    summary_h: f32,
    footer_h: f32,
}

impl DeliveryCardMetrics {
    fn compute(ui: &Ui) -> Self {
        let body_line = ui
            .ctx()
            .fonts_mut(|f| f.row_height(&FontId::new(12.5_f32, theme::font_semibold())))
            .max(15.5_f32);
        let small_line = ui
            .ctx()
            .fonts_mut(|f| f.row_height(&FontId::proportional(11.5_f32)))
            .max(14.0_f32);
        let header_h = (small_line + 7.0_f32).max(22.0_f32);
        let title_h = (body_line * 2.0_f32 + 4.0_f32).max(35.0_f32);
        let summary_h = (small_line + 1.0_f32).max(15.0_f32);
        let footer_h = (small_line + 6.0_f32).max(22.0_f32);
        // 7px top + 7px bottom padding + inter-row breathing room
        let card_h = (14.0_f32 + header_h + 3.0_f32 + title_h + 3.0_f32 + summary_h + 4.0_f32 + footer_h)
            .ceil()
            .max(DELIVERY_CARD_H);
        Self {
            card_h,
            header_h,
            title_h,
            summary_h,
            footer_h,
        }
    }
}

fn delivery_has_issue(d: &DeliveryNode) -> bool {
    d.checks_failed > 0
}

fn delivery_is_verified(d: &DeliveryNode) -> bool {
    d.checks > 0 && d.checks_failed == 0
}

fn delivery_is_unreviewed(d: &DeliveryNode) -> bool {
    !d.reviewed && d.accepted.is_none()
}

fn ensure_delivery_list_cache(
    state: &mut State,
    view: &View,
    focus: &Focus,
) -> (usize, usize, usize, usize, Arc<Vec<usize>>) {
    let rec_gen = view.model.records_generation;
    if let Some(cache) = &state.delivery_cache {
        if cache.records_generation == rec_gen
            && cache.scope_work.as_deref() == view.scope_work
            && cache.delivery_filter == state.delivery_filter
            && cache.focus == *focus
        {
            return (
                cache.total,
                cache.verified,
                cache.issues,
                cache.unreviewed,
                Arc::clone(&cache.ordered_indices),
            );
        }
    }

    let focus_target = match focus {
        Focus::Delivery(r) => DeliveryFocusTarget::Delivery {
            reference: r.as_str(),
            owner: view.model.delivery(r).map(|sel| sel.owner.as_str()),
        },
        Focus::Persona(pid) => DeliveryFocusTarget::Persona(pid.as_str()),
        Focus::Work(wid) => DeliveryFocusTarget::Work(wid.as_str()),
        Focus::Outcome(oref) => match view.model.outcome(oref) {
            Some(o) => DeliveryFocusTarget::Outcome {
                owner: o.owner.as_str(),
                work: o.work.as_str(),
            },
            None => DeliveryFocusTarget::OutcomeMissing,
        },
        _ => DeliveryFocusTarget::None,
    };

    let mut total = 0usize;
    let mut verified = 0usize;
    let mut issues = 0usize;
    let mut unreviewed = 0usize;
    let mut items: Vec<(u8, usize)> = Vec::new();
    let needs_sort = !matches!(focus_target, DeliveryFocusTarget::None);

    for (idx, d) in view.model.deliveries.iter().enumerate() {
        if let Some(wid) = view.scope_work {
            if d.work != wid {
                continue;
            }
        }
        total += 1;
        let is_ver = delivery_is_verified(d);
        let has_iss = delivery_has_issue(d);
        let is_unrev = delivery_is_unreviewed(d);
        if is_ver {
            verified += 1;
        }
        if has_iss {
            issues += 1;
        }
        if is_unrev {
            unreviewed += 1;
        }
        let matches_filter = match state.delivery_filter {
            DeliveryFilter::All => true,
            DeliveryFilter::Verified => is_ver,
            DeliveryFilter::Issues => has_iss,
            DeliveryFilter::Unreviewed => is_unrev,
        };
        if matches_filter {
            let prio = if needs_sort {
                delivery_focus_priority(d, &focus_target)
            } else {
                0
            };
            items.push((prio, idx));
        }
    }

    if needs_sort {
        items.sort_by_key(|&(prio, idx)| (prio, idx));
    }
    let ordered_indices = Arc::new(items.into_iter().map(|(_, idx)| idx).collect::<Vec<usize>>());

    state.delivery_cache = Some(DeliveryListCache {
        records_generation: rec_gen,
        scope_work: view.scope_work.map(str::to_owned),
        delivery_filter: state.delivery_filter,
        focus: focus.clone(),
        total,
        verified,
        issues,
        unreviewed,
        ordered_indices: Arc::clone(&ordered_indices),
    });
    (total, verified, issues, unreviewed, ordered_indices)
}

#[allow(clippy::too_many_arguments)]
fn paint_delivery_filters(
    ui: &mut Ui,
    total_n: usize,
    verified_n: usize,
    issues_n: usize,
    unrev_n: usize,
    col_w: f32,
    allow_tooltips: bool,
    state: &mut State,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let avail_w = col_w.min(ui.available_width());
    let active = state.delivery_filter;
    let shape_tab = |ui: &Ui, lbl: &str, selected: bool| {
        let rt = if selected {
            design::semibold(lbl, 11.2_f32)
        } else {
            design::medium(lbl, 11.2_f32)
        };
        WidgetText::from(rt).into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    };

    let shape_compact = |ui: &Ui| {
        let unrev_lbl = if unrev_n > 0 {
            format!("Review {unrev_n}")
        } else {
            "Review".to_owned()
        };
        [
            shape_tab(ui, &format!("All {total_n}"), active == DeliveryFilter::All),
            shape_tab(ui, &format!("✓ {verified_n}"), active == DeliveryFilter::Verified),
            shape_tab(ui, &format!("! {issues_n}"), active == DeliveryFilter::Issues),
            shape_tab(ui, &unrev_lbl, active == DeliveryFilter::Unreviewed),
        ]
    };

    let galleys = if col_w < 330.0_f32 {
        shape_compact(ui)
    } else {
        let verbose_labels = [
            format!("All ({total_n})"),
            if verified_n > 0 {
                format!("✓ Checked ({verified_n})")
            } else {
                "✓ Checked".into()
            },
            if issues_n > 0 {
                format!("! Issues ({issues_n})")
            } else {
                "! Issues".into()
            },
            if unrev_n > 0 {
                format!("Review ({unrev_n})")
            } else {
                "Review".into()
            },
        ];
        let verbose_galleys = [
            shape_tab(ui, &verbose_labels[0], active == DeliveryFilter::All),
            shape_tab(ui, &verbose_labels[1], active == DeliveryFilter::Verified),
            shape_tab(ui, &verbose_labels[2], active == DeliveryFilter::Issues),
            shape_tab(ui, &verbose_labels[3], active == DeliveryFilter::Unreviewed),
        ];
        let verbose_total_w: f32 = verbose_galleys
            .iter()
            .map(|g| g.size().x + 12.0_f32)
            .sum::<f32>()
            + 12.0_f32;
        if verbose_total_w > avail_w - 2.0_f32 {
            shape_compact(ui)
        } else {
            verbose_galleys
        }
    };

    let [g_all, g_ver, g_iss, g_unrev] = galleys;
    let filters = [
        (DeliveryFilter::All, g_all, p.accent, "All deliveries"),
        (DeliveryFilter::Verified, g_ver, p.green, "Checks passed"),
        (DeliveryFilter::Issues, g_iss, p.coral, "Check issues"),
        (DeliveryFilter::Unreviewed, g_unrev, p.amber, "Awaiting operator review"),
    ];

    let mut changed = false;
    let bar_resp = ui
        .scope(|ui| {
            ui.spacing_mut().interact_size.y = 22.0_f32;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0_f32, 2.0_f32);
                for (kind, galley, tone, tip) in filters {
                    if paint_filter_tab_galley(
                        ui,
                        galley,
                        tip,
                        tone,
                        kind == DeliveryFilter::All,
                        state.delivery_filter == kind,
                        allow_tooltips,
                        p,
                        dark,
                    ) {
                        if state.delivery_filter != kind {
                            state.delivery_filter = kind;
                            changed = true;
                        }
                    }
                }
            });
        })
        .response;
    // Whisper-quiet studio baseline hairline directly beneath the underline tab strip
    let base_y = bar_resp.rect.bottom() - 0.5_f32;
    ui.painter().hline(
        bar_resp.rect.left()..=(bar_resp.rect.left() + avail_w).max(bar_resp.rect.right()),
        base_y,
        Stroke::new(
            0.75_f32,
            p.hairline
                .gamma_multiply(if dark { 0.65_f32 } else { 0.80_f32 }),
        ),
    );
    changed
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_deliveries_column<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    scoped_persona_count: usize,
    col_rect: Rect,
    state: &mut State,
    active_lit: &LitSet,
    has_focus: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    delivery_rects: &mut Vec<(&'a str, &'a str, &'a str, Rect)>,
    p: theme::Palette,
    dark: bool,
) {
    let card_w = (col_rect.width() - COL_INSET_X * 2.0_f32).max(80.0_f32);
    ui.spacing_mut().item_spacing.y = 6.0_f32;
    let allow_tooltips = tooltips_allowed(ui, view);

    if let Some(social_works) = super::social_room_mode_works(view) {
        paint_social_room_exchanges_column(
            ui,
            view,
            &social_works,
            card_w,
            allow_tooltips,
            focus,
            next_hovered,
            p,
            dark,
        );
        return;
    }

    let (total_n, verified_n, issues_n, unrev_n, mut ordered_indices) =
        ensure_delivery_list_cache(state, view, focus);

    // Inline borderless underline filter tabs (shown when scoped deliveries > 5 or an explicit filter is active)
    let show_filters = total_n > 5 || state.delivery_filter != DeliveryFilter::All;
    if show_filters {
        let mut filter_changed = false;
        egui::Frame::new()
            .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
            .show(ui, |ui| {
                ui.set_width(card_w);
                filter_changed = paint_delivery_filters(
                    ui,
                    total_n,
                    verified_n,
                    issues_n,
                    unrev_n,
                    card_w,
                    allow_tooltips,
                    state,
                    p,
                    dark,
                );
            });
        if filter_changed {
            ordered_indices = ensure_delivery_list_cache(state, view, focus).4;
        }
    }

    // Reset deliveries scroll position to top whenever Focus, Filter, or Scope changes
    let reset_scroll = state.last_delivery_scroll_key.0 != *focus
        || state.last_delivery_scroll_key.1 != state.delivery_filter
        || state.last_delivery_scroll_key.2.as_deref() != view.scope_work;
    if reset_scroll {
        state.last_delivery_scroll_key = (
            focus.clone(),
            state.delivery_filter,
            view.scope_work.map(str::to_owned),
        );
    }

    // Calm inline borderless caption when a Persona is focused (only when deliveries exist & >1 persona)
    if total_n > 0 && scoped_persona_count > 1 {
        if let Focus::Persona(pid) = &*focus {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                .show(ui, |ui| {
                    let owner_col = view.color(pid);
                    let dot_ink = p.ink(owner_col);
                    let label = format!("{}'s deliveries first", view.model.label(pid));
                    let galley = WidgetText::from(design::medium(label, 11.0_f32).color(p.muted))
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            (card_w - 14.0_f32).max(60.0_f32),
                            TextStyle::Small,
                        );
                    let sz = galley.size();
                    let (rect, _) = ui.allocate_exact_size(
                        vec2((sz.x + 12.0_f32).min(card_w), (sz.y + 2.0_f32).max(16.0_f32)),
                        Sense::hover(),
                    );
                    ui.painter()
                        .circle_filled(pos2(rect.left() + 3.0_f32, rect.center().y), 2.8_f32, dot_ink);
                    ui.painter().galley(
                        pos2(rect.left() + 10.0_f32, rect.center().y - sz.y * 0.5_f32),
                        galley,
                        p.muted,
                    );
                });
        }
    }

    let list_viewport = Rect::from_min_max(
        pos2(col_rect.left(), ui.cursor().min.y),
        pos2(col_rect.right(), col_rect.bottom().max(ui.cursor().min.y + 20.0_f32)),
    );

    if ordered_indices.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt("stage-deliveries-empty")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                    .show(ui, |ui| {
                        ui.set_min_width(card_w);
                        ui.set_max_width(card_w);
                        ui.add_space(10.0_f32);
                        let msg = if total_n == 0 {
                            "No deliverables yet."
                        } else {
                            "No deliverables match this filter."
                        };
                        ui.label(RichText::new(msg).size(12.0_f32).color(p.muted));
                        if state.delivery_filter != DeliveryFilter::All {
                            ui.add_space(4.0_f32);
                            if ui
                                .small_button("Show all")
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                state.delivery_filter = DeliveryFilter::All;
                            }
                        } else if total_n == 0 {
                            paint_empty_deliveries_workspace_drafts(
                                ui,
                                view,
                                ledger,
                                delta_view,
                                card_w,
                                allow_tooltips,
                                actions,
                                p,
                                dark,
                            );
                        }
                        ui.add_space(12.0_f32);
                    });
            });
        return;
    }

    let hovered_node = state.hovered.as_ref();
    let card_metrics = DeliveryCardMetrics::compute(ui);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0_f32;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("stage-deliveries")
            .auto_shrink([false, false]);
        if reset_scroll {
            scroll = scroll.vertical_scroll_offset(0.0_f32);
        }
        scroll.show_rows(ui, card_metrics.card_h, ordered_indices.len(), |ui, row_range| {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                .show(ui, |ui| {
                    ui.set_min_width(card_w);
                    let start = row_range.start.min(ordered_indices.len());
                    let end = row_range.end.min(ordered_indices.len()).max(start);
                    for &del_idx in &ordered_indices[start..end] {
                        let Some(d) = view.model.deliveries.get(del_idx) else {
                            continue;
                        };
                        let card_rect = paint_delivery_card(
                            ui,
                            view,
                            ledger,
                            delta_service,
                            delta_view,
                            d,
                            card_w,
                            card_metrics,
                            active_lit,
                            has_focus,
                            hovered_node,
                            focus,
                            next_hovered,
                            p,
                            dark,
                        );
                        let cy = card_rect.center().y;
                        if cy >= list_viewport.top() && cy <= list_viewport.bottom() {
                            delivery_rects.push((
                                d.reference.as_str(),
                                d.work.as_str(),
                                d.owner.as_str(),
                                card_rect,
                            ));
                        }
                    }
                });
        });
    });
}

enum DeliveryFocusTarget<'a> {
    None,
    Delivery { reference: &'a str, owner: Option<&'a str> },
    Persona(&'a str),
    Work(&'a str),
    Outcome { owner: &'a str, work: &'a str },
    OutcomeMissing,
}

fn delivery_focus_priority(d: &DeliveryNode, target: &DeliveryFocusTarget<'_>) -> u8 {
    match *target {
        DeliveryFocusTarget::Delivery { reference, owner } => {
            if d.reference == reference {
                0
            } else if owner.is_some_and(|sel_owner| !sel_owner.is_empty() && sel_owner == d.owner) {
                1
            } else {
                2
            }
        }
        DeliveryFocusTarget::Persona(pid) => {
            if d.owner == pid { 0 } else { 1 }
        }
        DeliveryFocusTarget::Work(wid) => {
            if d.work == wid { 0 } else { 1 }
        }
        DeliveryFocusTarget::Outcome { owner, work } => {
            if !owner.is_empty() && d.owner == owner && d.work == work {
                0
            } else if d.work == work {
                1
            } else {
                2
            }
        }
        DeliveryFocusTarget::OutcomeMissing => 1,
        DeliveryFocusTarget::None => 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_filter_tab_galley(
    ui: &mut Ui,
    galley: Arc<egui::Galley>,
    tip: &str,
    tone: Color32,
    is_neutral: bool,
    selected: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let sz = galley.size();
    let (rect, resp) = ui.allocate_exact_size(
        vec2(sz.x + 10.0_f32, (sz.y + 7.0_f32).max(22.0_f32)),
        Sense::click(),
    );
    let hovered = resp.hovered();
    let painter = ui.painter();
    if hovered && !selected {
        painter.rect_filled(
            rect.shrink2(vec2(0.0_f32, 2.0_f32)),
            CornerRadius::same(4),
            p.hover.gamma_multiply(if dark { 0.45_f32 } else { 0.55_f32 }),
        );
    }
    let underline_col = p.ink(tone);
    let draw_ink = if selected {
        if is_neutral { p.text } else { underline_col }
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    painter.galley(
        pos2(
            rect.center().x - sz.x * 0.5_f32,
            rect.center().y - sz.y * 0.5_f32 - 1.0_f32,
        ),
        galley,
        draw_ink,
    );
    if selected {
        let bar_rect = Rect::from_min_max(
            pos2(rect.left() + 3.0_f32, rect.bottom() - 2.0_f32),
            pos2(rect.right() - 3.0_f32, rect.bottom()),
        );
        painter.rect_filled(bar_rect, CornerRadius::same(1), underline_col);
    }
    stage_hover_text(
        resp.on_hover_cursor(CursorIcon::PointingHand),
        allow_tooltips,
        tip,
    )
    .clicked()
}

#[allow(clippy::too_many_arguments)]
fn paint_delivery_card(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    d: &DeliveryNode,
    card_w: f32,
    metrics: DeliveryCardMetrics,
    active_lit: &LitSet,
    has_focus: bool,
    hovered_node: Option<&Node>,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> Rect {
    let selected = matches!(focus, Focus::Delivery(r) if r == &d.reference);
    let hovered = matches!(hovered_node, Some(Node::Delivery(r)) if r == &d.reference);
    let is_lit = active_lit.has_delivery(&d.reference);
    let alpha = lit_opacity(dark, is_lit, active_lit.is_empty(), has_focus);
    let owner_col = if d.owner.is_empty() {
        p.muted
    } else {
        view.color(&d.owner)
    };

    let is_unreviewed = delivery_is_unreviewed(d);
    let fill = if selected {
        p.panel.lerp_to_gamma(owner_col, if dark { 0.14_f32 } else { 0.08_f32 })
    } else if hovered {
        p.panel.lerp_to_gamma(p.hover, if dark { 0.55_f32 } else { 0.45_f32 })
    } else if is_unreviewed {
        p.panel.lerp_to_gamma(p.amber, if dark { 0.036_f32 } else { 0.024_f32 })
    } else {
        p.panel
    };

    let card_stroke = if selected {
        Stroke::new(1.5_f32, p.ink_on(owner_col, fill))
    } else if hovered {
        let col = p.ink_on(owner_col, fill);
        Stroke::new(1.35_f32, col.gamma_multiply(0.82_f32))
    } else if is_lit && !active_lit.is_empty() {
        Stroke::new(1.2_f32, widgets::dual_border(p, dark, owner_col))
    } else if is_unreviewed {
        let col = p.border.lerp_to_gamma(
            p.ink_on(p.amber, fill),
            if dark { 0.48_f32 } else { 0.42_f32 },
        );
        Stroke::new(1.15_f32, col)
    } else {
        Stroke::new(1.0_f32, p.border)
    };

    let mut card_rect = Rect::NOTHING;
    ui.scope(|ui| {
        if alpha < 0.99_f32 {
            ui.multiply_opacity(alpha);
        }
        let (_, rect) = ui.allocate_space(vec2(card_w, metrics.card_h));
        card_rect = rect;
        if !ui.is_rect_visible(rect) {
            return;
        }

        let corner = CornerRadius::same(9);
        {
            let painter = ui.painter();
            painter.add(Shape::from(widgets::folio_shadow(dark).as_shape(rect, corner)));
            painter.rect_filled(rect, corner, fill);
            painter.rect_stroke(rect, corner, card_stroke, StrokeKind::Inside);

            design::specimen_card_chrome(
                painter,
                rect,
                9.0_f32,
                selected.then_some(owner_col),
                p,
                dark,
            );
        }

        let inner_rect = Rect::from_min_max(
            pos2(rect.left() + 11.0_f32, rect.top() + 7.0_f32),
            pos2((rect.right() - 11.0_f32).max(rect.left() + 12.0_f32), rect.bottom() - 7.0_f32),
        );
        let inner_w = inner_rect.width().max(56.0_f32);

        // Row 1: Owner dot + owner name · check/scope & peer review badges | right review stamp / time
        let header_rect = Rect::from_min_size(inner_rect.min, vec2(inner_w, metrics.header_h));
        let peer_pill_rect =
            paint_delivery_header(ui, view, d, header_rect, owner_col, fill, p, dark);

        // Visual-only preview gating: render right-pinned 72×60px thumbnail ONLY when
        // `matched_rev` resolves to genuine visual media (Image, Kicad, or `thumb_rgba`).
        // All non-visual deliveries (ZIP, MD, JSON, CSV, record-only) get full `inner_w` width!
        let matched_rev = if inner_w >= 215.0_f32 {
            match_delivery_revision(d, ledger)
        } else {
            None
        };
        let matched_delta = matched_rev
            .and_then(|rev| delta_service.get_or_request_for_rev(rev, Priority::Visible));
        let show_visual_thumb = matched_rev.is_some() && delta_is_visual(matched_delta.as_deref());
        let thumb_w = 72.0_f32;
        let thumb_gap = 8.0_f32;
        let left_w = if show_visual_thumb {
            (inner_w - thumb_w - thumb_gap).max(120.0_f32)
        } else {
            inner_w
        };

        // Row 2: Crisp single-pass 2-line wrapped Delivery Title
        let title_rect = Rect::from_min_size(
            pos2(inner_rect.left(), inner_rect.top() + metrics.header_h + 3.0_f32),
            vec2(left_w, metrics.title_h),
        );
        let title_clip = title_rect.intersect(ui.clip_rect());
        if title_clip.is_positive() {
            let title_galley =
                layout_delivery_title_two_lines(ui, &d.title, 12.5_f32, left_w, p.text);
            ui.painter()
                .with_clip_rect(title_clip)
                .galley(title_rect.min, title_galley, p.text);
        }

        // Row 2.5: Clean 1-line readable summary preview from `supported_use`
        let summary_top = title_rect.bottom() + 3.0_f32;
        let summary_rect = Rect::from_min_size(
            pos2(inner_rect.left(), summary_top),
            vec2(left_w, metrics.summary_h),
        );
        let summary_clip = summary_rect.intersect(ui.clip_rect());
        if summary_clip.is_positive() {
            let summary_line = if !d.supported_use.trim().is_empty() {
                Some(document::excerpt(&d.supported_use, 150))
            } else if let Some(rem) = d.remaining.first().filter(|r| !r.trim().is_empty()) {
                Some(format!("Remaining: {}", clip(rem, 110)))
            } else {
                None
            };
            if let Some(summary_txt) = summary_line.filter(|s| !s.is_empty()) {
                let sum_galley = WidgetText::from(
                    RichText::new(summary_txt).size(11.0_f32).color(p.muted),
                )
                .into_galley(ui, Some(TextWrapMode::Truncate), left_w, TextStyle::Small);
                ui.painter().with_clip_rect(summary_clip).galley(
                    pos2(
                        summary_rect.left(),
                        summary_rect.center().y - sum_galley.size().y * 0.5_f32,
                    ),
                    sum_galley,
                    p.muted,
                );
            }
        }

        // Row 3: Bottom-pinned primary artifact filename + byte size (or record-only metadata)
        let footer_rect = Rect::from_min_size(
            pos2(inner_rect.left(), inner_rect.bottom() - metrics.footer_h),
            vec2(left_w, metrics.footer_h),
        );
        paint_delivery_artifacts_row(ui, d, footer_rect, p, dark);

        // Paint right-pinned 72×60px genuine visual thumbnail ONLY when `show_visual_thumb` is true
        let mut thumb_hit: Option<(Rect, u64, &FileRevision, Option<Arc<DeltaResult>>)> = None;
        if show_visual_thumb {
            if let Some(rev) = matched_rev {
                let body_top = inner_rect.top() + metrics.header_h + 4.0_f32;
                let body_h = (inner_rect.bottom() - body_top).max(24.0_f32);
                let thumb_h = 60.0_f32.min(body_h);
                let thumb_rect = Rect::from_min_size(
                    pos2(
                        inner_rect.right() - thumb_w,
                        body_top + ((body_h - thumb_h) * 0.5_f32).max(0.0_f32),
                    ),
                    vec2(thumb_w, thumb_h),
                );
                delta_ui::paint_delta_mini_thumb(
                    ui,
                    thumb_rect,
                    rev,
                    matched_delta.as_deref(),
                    delta_service,
                    owner_col,
                    p,
                    dark,
                );

                if ui.rect_contains_pointer(thumb_rect) {
                    ui.painter().rect_stroke(
                        thumb_rect,
                        CornerRadius::same(4),
                        Stroke::new(1.25_f32, p.ink_on(owner_col, fill)),
                        StrokeKind::Inside,
                    );
                }

                thumb_hit = Some((thumb_rect, rev.id, rev, matched_delta));
            }
        }

        // Register parent card FIRST, then child widgets AFTER so child pills/thumbnails hit-test cleanly on top
        let resp = ui
            .interact(rect, ui.id().with(("del-card", &d.reference)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);

        let allow_tooltips = tooltips_allowed(ui, view);
        let mut peer_clicked = false;
        let mut peer_hovered = false;
        if let Some(pill_rect) = peer_pill_rect {
            let presp = ui
                .interact(
                    pill_rect,
                    ui.id().with(("del-card-peer", &d.reference)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let presp = if presp.hovered() {
                peer_hovered = true;
                if allow_tooltips {
                    presp.on_hover_text(format_delivery_peer_tooltip(view, d))
                } else {
                    presp
                }
            } else {
                presp
            };
            if presp.clicked() {
                peer_clicked = true;
            }
        }

        let mut thumb_acted = false;
        let mut thumb_hovered = false;
        if let Some((thumb_rect, rev_id, rev, delta)) = thumb_hit {
            let tresp = ui
                .interact(
                    thumb_rect,
                    ui.id().with(("del-card-thumb", &d.reference, rev_id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let tresp = if tresp.hovered() {
                thumb_hovered = true;
                if allow_tooltips {
                    let headline = revision_headline(rev, delta.as_deref());
                    let tip = format!(
                        "{} · {}\n{}\nClick to inspect delivery · Double-click to expand diff",
                        rev.short_name(),
                        rev.rev_badge(),
                        headline,
                    );
                    tresp.on_hover_text(tip)
                } else {
                    tresp
                }
            } else {
                tresp
            };
            if tresp.double_clicked() {
                *focus = Focus::Delivery(d.reference.clone());
                let owner_opt = (!d.owner.is_empty()).then(|| d.owner.clone());
                delta_view.open_revision(rev_id, owner_opt, true);
                thumb_acted = true;
            } else if tresp.clicked() {
                *focus = Focus::Delivery(d.reference.clone());
                delta_view.selected_rev_id = Some(rev_id);
                delta_view.follow_live = false;
                thumb_acted = true;
            }
        }

        let resp = if resp.hovered() && !peer_hovered && !thumb_hovered && allow_tooltips {
            let mut tip = d.title.clone();
            if !d.supported_use.trim().is_empty() {
                tip.push_str(&format!("\n{}", document::excerpt(&d.supported_use, 240)));
            }
            if !d.artifacts.is_empty() {
                let names: Vec<&str> = d
                    .artifacts
                    .iter()
                    .take(4)
                    .map(|a| {
                        if !a.name.trim().is_empty() {
                            a.name.as_str()
                        } else {
                            a.path.as_str()
                        }
                    })
                    .collect();
                let suffix = if d.artifacts.len() > 4 {
                    format!(" (+{} more)", d.artifacts.len() - 4)
                } else {
                    String::new()
                };
                tip.push_str(&format!("\nFiles: {}{suffix}", names.join(", ")));
            }
            tip.push_str("\nClick to inspect summary & preview files");
            resp.on_hover_text(tip)
        } else {
            resp
        };

        if resp.hovered() || thumb_hovered || peer_hovered {
            *next_hovered = Some(Node::Delivery(d.reference.clone()));
        }
        if !thumb_acted && (resp.clicked() || peer_clicked) {
            if selected {
                *focus = Focus::None;
            } else {
                *focus = Focus::Delivery(d.reference.clone());
            }
        }
    });

    card_rect
}

fn social_excerpt(text: &str, max_chars: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    let joined = lines.join("\n");
    let count = joined.chars().count();
    if count <= max_chars {
        return joined;
    }
    let keep = max_chars.saturating_sub(1);
    let end = joined
        .char_indices()
        .nth(keep)
        .map_or(joined.len(), |(i, _)| i);
    format!("{}…", joined[..end].trim_end())
}

#[allow(clippy::too_many_arguments)]
fn paint_social_room_exchanges_column(
    ui: &mut Ui,
    view: &View,
    social_works: &[&WorkNode],
    card_w: f32,
    allow_tooltips: bool,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) {
    let exchanges = super::collect_social_room_exchanges(view.model, social_works, 24);
    let show_work_tag = social_works.len() > 1;
    if exchanges.is_empty() {
        egui::ScrollArea::vertical()
            .id_salt("stage-social-exchanges-empty")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                    .show(ui, |ui| {
                        ui.set_min_width(card_w);
                        ui.set_max_width(card_w);
                        ui.add_space(10.0_f32);
                        let inner_w = (card_w - 22.0_f32).max(80.0_f32);
                        let card_fill = p
                            .panel
                            .lerp_to_gamma(p.amber, if dark { 0.045_f32 } else { 0.03_f32 });
                        egui::Frame::new()
                            .fill(card_fill)
                            .stroke(Stroke::new(0.9_f32, widgets::dual_border(p, dark, p.amber)))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(11, 10))
                            .show(ui, |ui| {
                                ui.set_min_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.spacing_mut().item_spacing.y = 5.0_f32;
                                ui.add(
                                    egui::Label::new(
                                        design::mono_bold("EVENING TEA TABLE", 9.6_f32)
                                            .extra_letter_spacing(0.8_f32)
                                            .color(p.ink_on(p.amber, card_fill)),
                                    )
                                    .selectable(false),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Open Evening Tea table — peer exchanges appear here as colleagues converse.",
                                        )
                                        .size(11.8_f32)
                                        .color(p.muted),
                                    )
                                    .wrap()
                                    .selectable(false),
                                );
                            });
                        ui.add_space(12.0_f32);
                    });
            });
        return;
    }

    egui::ScrollArea::vertical()
        .id_salt("stage-social-exchanges")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                .show(ui, |ui| {
                    ui.set_min_width(card_w);
                    ui.set_max_width(card_w);
                    ui.add_space(2.0_f32);
                    ui.spacing_mut().item_spacing.y = 7.0_f32;
                    for entry in exchanges {
                        paint_social_exchange_card(
                            ui,
                            view,
                            entry,
                            show_work_tag,
                            card_w,
                            allow_tooltips,
                            focus,
                            next_hovered,
                            p,
                            dark,
                        );
                    }
                    ui.add_space(12.0_f32);
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_social_exchange_card(
    ui: &mut Ui,
    view: &View,
    entry: &Entry,
    show_work_tag: bool,
    card_w: f32,
    allow_tooltips: bool,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;
    let selected = matches!(focus, Focus::Event(seq) if *seq == entry.seq);
    let actor_is_persona = model.persona(&entry.actor).is_some();
    let actor_col = if actor_is_persona {
        view.color(&entry.actor)
    } else if entry.actor.eq_ignore_ascii_case("user") {
        p.teal
    } else {
        p.amber
    };
    let is_invite_resp = entry.kind == "invitation_response";
    let base_fill = if selected {
        p.panel
            .lerp_to_gamma(actor_col, if dark { 0.14_f32 } else { 0.08_f32 })
    } else {
        p.panel
            .lerp_to_gamma(p.amber, if dark { 0.025_f32 } else { 0.015_f32 })
    };
    let border = if selected {
        Stroke::new(1.3_f32, p.ink_on(actor_col, base_fill))
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    let inner_w = (card_w - 22.0_f32).max(60.0_f32);

    let frame_resp = egui::Frame::new()
        .fill(base_fill)
        .stroke(border)
        .corner_radius(CornerRadius::same(9))
        .shadow(widgets::folio_shadow(dark))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = 4.0_f32;

            let from_label = model.label(&entry.actor);
            let to_label = (!entry.target.is_empty() && entry.target != entry.actor)
                .then(|| model.label(&entry.target));
            let actor_ink = p.ink_on(actor_col, base_fill);

            egui::Sides::new()
                .height(16.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            let (dot_r, _) =
                                ui.allocate_exact_size(vec2(7.0_f32, 14.0_f32), Sense::hover());
                            ui.painter().circle_filled(dot_r.center(), 2.8_f32, actor_ink);

                            let mut hdr_job = egui::text::LayoutJob::default();
                            hdr_job.append(
                                from_label,
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: FontId::proportional(11.5_f32),
                                    color: actor_ink,
                                    ..Default::default()
                                },
                            );
                            if let Some(to) = to_label {
                                hdr_job.append(
                                    " → ",
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::proportional(11.0_f32),
                                        color: p.muted,
                                        ..Default::default()
                                    },
                                );
                                hdr_job.append(
                                    to,
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::proportional(11.5_f32),
                                        color: p.text,
                                        ..Default::default()
                                    },
                                );
                            } else if is_invite_resp {
                                hdr_job.append(
                                    " · room",
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: FontId::monospace(9.8_f32),
                                        color: p.muted,
                                        ..Default::default()
                                    },
                                );
                            }
                            ui.add(egui::Label::new(hdr_job).truncate().selectable(false));
                        });
                    },
                    |ui| {
                        if entry.created > 0 {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(clock(entry.created))
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                )
                                .wrap_mode(TextWrapMode::Extend)
                                .selectable(false),
                            );
                        }
                    },
                );

            let raw_body = if !entry.full_text.trim().is_empty() {
                entry.full_text.trim()
            } else {
                entry.summary.trim()
            };
            if !raw_body.is_empty() {
                let body_col = if is_invite_resp {
                    p.muted
                } else {
                    p.text.lerp_to_gamma(p.muted, 0.14_f32)
                };
                let mut body_job = egui::text::LayoutJob::simple(
                    social_excerpt(raw_body, 260),
                    FontId::proportional(11.6_f32),
                    body_col,
                    inner_w,
                );
                body_job.wrap.max_rows = 4;
                body_job.wrap.overflow_character = Some('…');
                let galley = ui.painter().layout_job(body_job);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(inner_w, galley.size().y), Sense::hover());
                ui.painter().galley(rect.min, galley, body_col);
            }

            if show_work_tag && !entry.work.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(clip(model.work_title(&entry.work), 36))
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted_subtle()),
                    )
                    .truncate()
                    .selectable(false),
                );
            }
        });

    let resp = stage_hover_text(
        frame_resp
            .response
            .interact(Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand),
        allow_tooltips,
        "Click to inspect full exchange",
    );
    if resp.hovered() {
        if actor_is_persona {
            *next_hovered = Some(Node::Persona(entry.actor.clone()));
        } else if !entry.work.is_empty() {
            *next_hovered = Some(Node::Work(entry.work.clone()));
        }
    }
    if resp.clicked() {
        if selected {
            *focus = Focus::None;
        } else {
            *focus = Focus::Event(entry.seq);
        }
    }
}

struct DraftFileRow<'a> {
    latest: &'a FileRevision,
    edit_count: usize,
}

fn collect_scoped_draft_files<'a>(
    ledger: &'a FileRevisionLedger,
    scope_work: Option<&str>,
    max_rows: usize,
) -> (Vec<DraftFileRow<'a>>, usize) {
    let raw: Vec<&FileRevision> = match scope_work {
        Some(wid) => ledger.latest_for_work(wid, 96),
        None => ledger.latest_revisions(96),
    };
    let mut rows: Vec<DraftFileRow<'a>> = Vec::new();
    let mut by_path: BTreeMap<String, usize> = BTreeMap::new();
    for rev in raw {
        let key = {
            let trimmed = rev
                .current
                .path
                .trim()
                .trim_start_matches("./")
                .trim_start_matches('/');
            if !trimmed.is_empty() {
                trimmed.to_ascii_lowercase()
            } else {
                rev.short_name().to_ascii_lowercase()
            }
        };
        if let Some(&idx) = by_path.get(&key) {
            rows[idx].edit_count = rows[idx].edit_count.saturating_add(1);
        } else {
            let idx = rows.len();
            by_path.insert(key, idx);
            rows.push(DraftFileRow {
                latest: rev,
                edit_count: 1,
            });
        }
    }
    let total_unique = rows.len();
    rows.truncate(max_rows);
    (rows, total_unique)
}

#[allow(clippy::too_many_arguments)]
fn paint_empty_deliveries_workspace_drafts(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    card_w: f32,
    allow_tooltips: bool,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let (draft_files, total_unique) = collect_scoped_draft_files(ledger, view.scope_work, 4);
    if draft_files.is_empty() {
        ui.add_space(4.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new("Formal packages appear here when a persona delivers results.")
                    .size(11.2_f32)
                    .color(p.muted_subtle()),
            )
            .wrap(),
        );
        ui.add_space(6.0_f32);
        if ui
            .add(
                egui::Button::new(
                    design::medium("Browse Files ↗", 11.2_f32).color(p.ink(p.teal)),
                )
                .fill(widgets::dual_wash(p, dark, p.teal))
                .stroke(Stroke::new(0.8_f32, widgets::dual_border(p, dark, p.teal)))
                .corner_radius(6),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Browse workspace files & artifacts")
            .clicked()
        {
            actions.push(Action::OpenTool(Tool::Artifacts));
        }
        return;
    }

    ui.add_space(8.0_f32);
    let inner_w = (card_w - 20.0_f32).max(80.0_f32);
    let card_fill = p
        .panel
        .lerp_to_gamma(p.teal, if dark { 0.038_f32 } else { 0.025_f32 });
    egui::Frame::new()
        .fill(card_fill)
        .stroke(Stroke::new(0.9_f32, widgets::dual_border(p, dark, p.teal)))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(10, 9))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = 5.0_f32;

            let heading_lbl = if inner_w < 210.0_f32 {
                "DRAFT FILES"
            } else {
                "IN-PROGRESS WORKSPACE FILES"
            };
            let count_txt = if total_unique == 1 {
                "1 file".to_owned()
            } else {
                format!("{total_unique} files")
            };
            egui::Sides::new()
                .height(16.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(heading_lbl, 9.6_f32)
                                    .extra_letter_spacing(0.8_f32)
                                    .color(p.ink_on(p.teal, card_fill)),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    },
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&count_txt)
                                    .monospace()
                                    .size(9.8_f32)
                                    .color(p.muted),
                            )
                            .wrap_mode(TextWrapMode::Extend)
                            .selectable(false),
                        );
                    },
                );

            ui.add(
                egui::Label::new(
                    RichText::new("Saved in workspace — not formally delivered yet.")
                        .size(11.0_f32)
                        .color(p.muted),
                )
                .wrap()
                .selectable(false),
            );

            ui.add_space(1.0_f32);
            for row in &draft_files {
                let rev = row.latest;
                let (fmt_tag, fmt_col) = revision_format_badge(rev, None);
                let author_name = view.model.label(&rev.persona_id);
                let author_hue = view.color(&rev.persona_id);
                let edits_txt = if row.edit_count > 1 {
                    if inner_w < 215.0_f32 {
                        format!("{}×", row.edit_count)
                    } else {
                        format!("{} edits", row.edit_count)
                    }
                } else {
                    rev.rev_badge()
                };

                let row_h = 26.0_f32;
                let (rect, resp) = ui.allocate_exact_size(vec2(inner_w, row_h), Sense::click());
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                let hovered = resp.hovered() || resp.has_focus();
                let row_fill = if hovered {
                    p.hover
                } else {
                    p.canvas
                        .lerp_to_gamma(p.panel, if dark { 0.55_f32 } else { 0.65_f32 })
                };
                let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
                painter.rect(
                    rect,
                    CornerRadius::same(6),
                    row_fill,
                    Stroke::new(
                        0.75_f32,
                        if hovered {
                            widgets::dual_border(p, dark, p.teal)
                        } else {
                            p.hairline
                        },
                    ),
                    StrokeKind::Inside,
                );

                let cy = rect.center().y;
                let mut left_x = rect.left() + 6.0_f32;
                let mut right_x = rect.right() - 7.0_f32;

                // Format tag pill
                let badge_fill = widgets::dual_wash(p, dark, fmt_col);
                let badge_ink = p.ink_on(fmt_col, badge_fill);
                let bg = WidgetText::from(design::mono_bold(fmt_tag, 8.8_f32).color(badge_ink))
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let bw = bg.size().x.ceil() + 10.0_f32;
                let bh = 16.0_f32;
                let brect = Rect::from_min_size(pos2(left_x, cy - bh * 0.5_f32), vec2(bw, bh));
                painter.rect(
                    brect,
                    CornerRadius::same(4),
                    badge_fill,
                    Stroke::new(0.65_f32, badge_ink.gamma_multiply(0.35_f32)),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(
                        brect.center().x - bg.size().x * 0.5_f32,
                        brect.center().y - bg.size().y * 0.5_f32,
                    ),
                    bg,
                    badge_ink,
                );
                left_x = brect.right() + 6.0_f32;

                // Author dot + edit count on right
                let dot_ink = p.ink_on(author_hue, row_fill);
                painter.circle_filled(pos2(right_x - 3.0_f32, cy), 2.8_f32, dot_ink);
                right_x -= 10.0_f32;

                let ed_g = WidgetText::from(
                    RichText::new(&edits_txt)
                        .monospace()
                        .size(9.5_f32)
                        .color(p.muted),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let ed_sz = ed_g.size();
                if right_x - ed_sz.x - left_x >= 44.0_f32 {
                    painter.galley(pos2(right_x - ed_sz.x, cy - ed_sz.y * 0.5_f32), ed_g, p.muted);
                    right_x -= ed_sz.x + 6.0_f32;
                }

                // Middle-elided filename preserving extension
                let name_w = (right_x - left_x).max(20.0_f32);
                let fitted_draft = theme::elide_filename_to_width(
                    ui,
                    rev.short_name(),
                    name_w,
                    |s| design::semibold(s, 11.5_f32).color(p.text),
                );
                let name_g = WidgetText::from(
                    design::semibold(fitted_draft.as_ref(), 11.5_f32).color(p.text),
                )
                .into_galley(ui, Some(TextWrapMode::Truncate), name_w, TextStyle::Small);
                painter.galley(
                    pos2(left_x, cy - name_g.size().y * 0.5_f32),
                    name_g,
                    p.text,
                );

                let resp = stage_hover_text(
                    resp,
                    allow_tooltips,
                    format!(
                        "{} · {}\nBy {author_name}\nClick to inspect file & diffs on Stage",
                        rev.current.path,
                        if row.edit_count > 1 {
                            format!("{} edits", row.edit_count)
                        } else {
                            rev.rev_badge()
                        }
                    ),
                );
                if resp.clicked() {
                    delta_view.open_revision(rev.id, None, true);
                }
            }

            if total_unique > draft_files.len() {
                let more = total_unique - draft_files.len();
                ui.label(
                    RichText::new(format!(
                        "+{more} more {} in workspace",
                        if more == 1 { "file" } else { "files" }
                    ))
                    .size(10.5_f32)
                    .color(p.muted),
                );
            }

            ui.add_space(2.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0_f32, 4.0_f32);
                let files_fill = widgets::dual_wash(p, dark, p.teal);
                let files_ink = p.ink_on(p.teal, files_fill);
                if ui
                    .add(
                        egui::Button::new(design::semibold("Open Files ↗", 11.0_f32).color(files_ink))
                            .fill(files_fill)
                            .stroke(Stroke::new(0.8_f32, widgets::dual_border(p, dark, p.teal)))
                            .corner_radius(6),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Browse & read all workspace files")
                    .clicked()
                {
                    actions.push(Action::OpenTool(Tool::Artifacts));
                }
                if ui
                    .add(
                        egui::Button::new(design::medium("View diffs ↗", 11.0_f32).color(p.text))
                            .fill(p.panel)
                            .stroke(Stroke::new(0.8_f32, p.border))
                            .corner_radius(6),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Open In-Place Visual Delta Stage")
                    .clicked()
                {
                    delta_view.persona_filter = None;
                    delta_view.file_filter = None;
                    delta_view.follow_live = true;
                    delta_view.playing = false;
                    delta_view.expanded = true;
                }
            });
        });
}

/// Single-pass 2-line wrapped layout for a Deliverable card title (zero binary-search shaping).
fn layout_delivery_title_two_lines(
    ui: &Ui,
    raw_title: &str,
    font_size: f32,
    max_width: f32,
    color: Color32,
) -> Arc<egui::Galley> {
    let clipped = clip(raw_title, 240);
    let title = if clipped.is_empty() {
        "Untitled delivery".to_owned()
    } else {
        clipped
    };
    let mut job = egui::text::LayoutJob::simple(
        title,
        FontId::new(font_size, theme::font_semibold()),
        color,
        max_width.max(1.0_f32),
    );
    job.wrap.max_rows = 2;
    job.wrap.overflow_character = Some('…');
    ui.painter().layout_job(job)
}

#[inline]
fn delivery_is_self_review(d: &DeliveryNode, reviewer: &str) -> bool {
    let owner = d.owner.trim();
    !owner.is_empty() && reviewer.trim().eq_ignore_ascii_case(owner)
}

/// Independent peer-review verdict counts `(supported, concern, inconclusive)`
/// for a delivery card, defensively excluding any self-review (`reviewer == d.owner`)
/// so a persona reviewing its own delivery is never mislabeled as `✓ 1 peer`.
fn independent_peer_verdict_counts(d: &DeliveryNode) -> (usize, usize, usize) {
    if d.peer_review_items.is_empty() {
        return (d.peer_supported, d.peer_concern, d.peer_inconclusive);
    }
    let mut indep_sup = 0usize;
    let mut indep_con = 0usize;
    let mut indep_inc = 0usize;
    let mut self_sup = 0usize;
    let mut self_con = 0usize;
    let mut self_inc = 0usize;
    for (reviewer, verdict, _, _) in &d.peer_review_items {
        let is_self = delivery_is_self_review(d, reviewer);
        match verdict.trim().to_ascii_lowercase().as_str() {
            "concern" | "concerning" => {
                if is_self {
                    self_con += 1;
                } else {
                    indep_con += 1;
                }
            }
            "supported" => {
                if is_self {
                    self_sup += 1;
                } else {
                    indep_sup += 1;
                }
            }
            "inconclusive" => {
                if is_self {
                    self_inc += 1;
                } else {
                    indep_inc += 1;
                }
            }
            _ => {}
        }
    }
    let reconcile = |raw: usize, indep: usize, self_cnt: usize| -> usize {
        if self_cnt == 0 {
            raw.max(indep)
        } else if raw >= indep.saturating_add(self_cnt) {
            raw - self_cnt
        } else {
            raw.min(indep)
        }
    };
    (
        reconcile(d.peer_supported, indep_sup, self_sup),
        reconcile(d.peer_concern, indep_con, self_con),
        reconcile(d.peer_inconclusive, indep_inc, self_inc),
    )
}

enum HeaderStamp {
    Text {
        galley: Arc<egui::Galley>,
        color: Color32,
    },
    Pill {
        galley: Arc<egui::Galley>,
        pill_w: f32,
        fill: Color32,
        ink: Color32,
    },
}

impl HeaderStamp {
    fn reserve_w(&self) -> f32 {
        match self {
            Self::Text { galley, .. } => galley.size().x + 6.0_f32,
            Self::Pill { pill_w, .. } => pill_w + 6.0_f32,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_delivery_header(
    ui: &Ui,
    view: &View,
    d: &DeliveryNode,
    header_rect: Rect,
    owner_col: Color32,
    card_fill: Color32,
    p: theme::Palette,
    dark: bool,
) -> Option<Rect> {
    let header_clip = header_rect.intersect(ui.clip_rect());
    if !header_clip.is_positive() {
        return None;
    }
    let inner_w = header_rect.width();
    let cy = header_rect.center().y;
    let owner_ink = p.ink_on(owner_col, card_fill);
    let owner_name = if d.owner.is_empty() {
        "Unassigned"
    } else {
        view.model.label(&d.owner)
    };

    let right_stamp: Option<HeaderStamp> = match d.accepted {
        Some(true) => {
            let col = p.ink_on(p.green, card_fill);
            let galley = WidgetText::from(design::semibold("✓ Accepted", 10.8_f32).color(col))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            Some(HeaderStamp::Text { galley, color: col })
        }
        Some(false) => {
            let col = p.ink_on(p.coral, card_fill);
            let galley = WidgetText::from(design::semibold("↩ Returned", 10.8_f32).color(col))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            Some(HeaderStamp::Text { galley, color: col })
        }
        None if delivery_is_unreviewed(d) => {
            let fill = widgets::dual_wash(p, dark, p.amber);
            let ink = p.ink_on(p.amber, fill);
            let label = if inner_w < 192.0_f32 {
                "Review"
            } else {
                "Awaiting review"
            };
            let galley = WidgetText::from(design::semibold(label, 9.8_f32).color(ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let pill_w = galley.size().x.ceil() + 14.0_f32;
            Some(HeaderStamp::Pill {
                galley,
                pill_w,
                fill,
                ink,
            })
        }
        None => {
            let text = match d.issued_created {
                Some(ts) => Some(clock(ts)),
                None if d.reviewed => Some("Reviewed".to_owned()),
                None => None,
            };
            text.map(|txt| {
                let galley = WidgetText::from(
                    RichText::new(txt).monospace().size(10.0_f32).color(p.muted),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                HeaderStamp::Text {
                    galley,
                    color: p.muted,
                }
            })
        }
    };

    let (badge_text, badge_tone): (Option<String>, Color32) = if d.checks_failed > 0 {
        (Some(format!("! {} failed", d.checks_failed)), p.coral)
    } else if d.checks_passed > 0 {
        let noun = if d.checks_passed == 1 { "check" } else { "checks" };
        (Some(format!("✓ {} {noun}", d.checks_passed)), p.green)
    } else if d.checks > 0 {
        let noun = if d.checks == 1 { "check" } else { "checks" };
        (Some(format!("✓ {} {noun}", d.checks)), p.green)
    } else if !d.scope.trim().is_empty() {
        let label = match d.scope.as_str() {
            "claimed_complete" => "Claimed".to_owned(),
            other => other.replace('_', " "),
        };
        (Some(label), p.muted)
    } else {
        (None, p.muted)
    };

    let neutral_pill_fill = if dark {
        p.field
    } else {
        p.plinth.lerp_to_gamma(p.field, 0.45_f32)
    };

    let (peer_supported, peer_concern, peer_inconclusive) = independent_peer_verdict_counts(d);
    let has_peer_review = peer_supported > 0 || peer_concern > 0 || peer_inconclusive > 0;
    let peer_prepared = has_peer_review.then(|| {
        let (txt, tone) = if peer_concern > 0 {
            (format!("! {peer_concern} peer"), p.amber)
        } else if peer_supported > 0 {
            (format!("✓ {peer_supported} peer"), p.teal)
        } else {
            (format!("? {peer_inconclusive} peer"), p.muted)
        };
        let fill = if tone == p.muted {
            neutral_pill_fill
        } else {
            widgets::dual_wash(p, dark, tone)
        };
        let ink = p.ink_on(tone, fill);
        let galley = WidgetText::from(design::mono_bold(txt, 9.5_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let pill_w = galley.size().x.ceil() + 14.0_f32;
        (galley, pill_w, fill, ink, tone)
    });

    let stamp_w = right_stamp.as_ref().map_or(0.0_f32, HeaderStamp::reserve_w);

    let badge_prepared = badge_text.as_deref().map(|txt| {
        let fill = if badge_tone == p.muted {
            neutral_pill_fill
        } else {
            widgets::dual_wash(p, dark, badge_tone)
        };
        let ink = p.ink_on(badge_tone, fill);
        let galley = WidgetText::from(design::mono_bold(txt, 9.5_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let pill_w = galley.size().x.ceil() + 14.0_f32;
        (galley, pill_w, fill, ink)
    });
    let badge_w = badge_prepared.as_ref().map_or(0.0_f32, |(_, pw, _, _)| pw + 5.0_f32);
    let peer_w = peer_prepared.as_ref().map_or(0.0_f32, |(_, pw, _, _, _)| pw + 5.0_f32);

    let (show_badge, show_peer) = match (badge_prepared.is_some(), peer_prepared.is_some()) {
        (true, true) => {
            if inner_w - stamp_w - badge_w - peer_w - 17.0_f32 >= 36.0_f32 {
                (true, true)
            } else if badge_tone == p.muted && inner_w - stamp_w - peer_w - 17.0_f32 >= 32.0_f32 {
                (false, true)
            } else if inner_w - stamp_w - badge_w - 17.0_f32 >= 32.0_f32 {
                (true, false)
            } else {
                (false, inner_w - stamp_w - peer_w - 17.0_f32 >= 32.0_f32)
            }
        }
        (true, false) => (inner_w - stamp_w - badge_w - 17.0_f32 >= 32.0_f32, false),
        (false, true) => (false, inner_w - stamp_w - peer_w - 17.0_f32 >= 32.0_f32),
        (false, false) => (false, false),
    };
    let used_badge_w = if show_badge { badge_w } else { 0.0_f32 };
    let used_peer_w = if show_peer { peer_w } else { 0.0_f32 };
    let owner_cap_ceiling = (inner_w - stamp_w - 12.0_f32).max(16.0_f32);
    let owner_max_w = (inner_w - stamp_w - used_badge_w - used_peer_w - 17.0_f32)
        .clamp(16.0_f32, owner_cap_ceiling);

    let painter = ui.painter().with_clip_rect(header_clip);
    let mut x = header_rect.left();

    painter.circle_filled(pos2(x + 3.5_f32, cy), 3.2_f32, owner_ink);
    x += 12.0_f32;

    let owner_galley = WidgetText::from(design::semibold(owner_name, 11.5_f32).color(owner_ink))
        .into_galley(ui, Some(TextWrapMode::Truncate), owner_max_w, TextStyle::Small);
    let osz = owner_galley.size();
    painter.galley(pos2(x, cy - osz.y * 0.5_f32), owner_galley, owner_ink);
    x += osz.x.min(owner_max_w) + 5.0_f32;

    if show_badge {
        if let Some((galley, pill_w, fill, ink)) = badge_prepared {
            let max_right = header_rect.right() - stamp_w - used_peer_w;
            if x + pill_w <= max_right + 0.5_f32 {
                let bsz = galley.size();
                let pill_h = (bsz.y.ceil() + 4.0_f32).clamp(17.0_f32, header_rect.height() - 2.0_f32);
                let pill_rect =
                    Rect::from_min_size(pos2(x, cy - pill_h * 0.5_f32), vec2(pill_w, pill_h));
                let stroke_col = if badge_tone == p.muted {
                    p.border
                        .lerp_to_gamma(ink, if dark { 0.18_f32 } else { 0.24_f32 })
                } else {
                    ink.gamma_multiply(if dark { 0.38_f32 } else { 0.34_f32 })
                };
                painter.rect_filled(pill_rect, CornerRadius::same(9), fill);
                painter.rect_stroke(
                    pill_rect,
                    CornerRadius::same(9),
                    Stroke::new(0.75_f32, stroke_col),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(
                        pill_rect.center().x - bsz.x * 0.5_f32,
                        pill_rect.center().y - bsz.y * 0.5_f32,
                    ),
                    galley,
                    ink,
                );
                x += pill_w + 5.0_f32;
            }
        }
    }

    let mut peer_pill_rect = None;
    if show_peer {
        if let Some((galley, pill_w, fill, ink, tone)) = peer_prepared {
            let max_right = header_rect.right() - stamp_w;
            if x + pill_w <= max_right + 0.5_f32 {
                let psz = galley.size();
                let pill_h = (psz.y.ceil() + 4.0_f32).clamp(17.0_f32, header_rect.height() - 2.0_f32);
                let pill_rect =
                    Rect::from_min_size(pos2(x, cy - pill_h * 0.5_f32), vec2(pill_w, pill_h));
                let stroke_col = if tone == p.muted {
                    p.border
                        .lerp_to_gamma(ink, if dark { 0.18_f32 } else { 0.24_f32 })
                } else {
                    ink.gamma_multiply(if dark { 0.38_f32 } else { 0.34_f32 })
                };
                painter.rect_filled(pill_rect, CornerRadius::same(9), fill);
                painter.rect_stroke(
                    pill_rect,
                    CornerRadius::same(9),
                    Stroke::new(0.75_f32, stroke_col),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(
                        pill_rect.center().x - psz.x * 0.5_f32,
                        pill_rect.center().y - psz.y * 0.5_f32,
                    ),
                    galley,
                    ink,
                );
                peer_pill_rect = Some(pill_rect.intersect(header_clip)).filter(|r| r.is_positive());
            }
        }
    }

    if let Some(stamp) = right_stamp {
        match stamp {
            HeaderStamp::Text { galley, color } => {
                let sz = galley.size();
                painter.galley(pos2(header_rect.right() - sz.x, cy - sz.y * 0.5_f32), galley, color);
            }
            HeaderStamp::Pill {
                galley,
                pill_w,
                fill,
                ink,
            } => {
                let sz = galley.size();
                let pill_h = (sz.y.ceil() + 4.0_f32).clamp(17.0_f32, header_rect.height() - 2.0_f32);
                let pill_rect = Rect::from_min_size(
                    pos2(header_rect.right() - pill_w, cy - pill_h * 0.5_f32),
                    vec2(pill_w, pill_h),
                );
                painter.rect_filled(pill_rect, CornerRadius::same(9), fill);
                painter.rect_stroke(
                    pill_rect,
                    CornerRadius::same(9),
                    Stroke::new(0.8_f32, ink.gamma_multiply(if dark { 0.45_f32 } else { 0.38_f32 })),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(
                        pill_rect.center().x - sz.x * 0.5_f32,
                        pill_rect.center().y - sz.y * 0.5_f32,
                    ),
                    galley,
                    ink,
                );
            }
        }
    }

    peer_pill_rect
}

fn format_delivery_peer_tooltip(view: &View, d: &DeliveryNode) -> String {
    let (supported, concern, inconclusive) = independent_peer_verdict_counts(d);
    let total = supported + concern + inconclusive;
    let noun = if total == 1 {
        "independent peer review"
    } else {
        "independent peer reviews"
    };
    let mut tip = format!(
        "{total} {noun}\n{supported} supported · {concern} concern · {inconclusive} inconclusive"
    );
    let mut reviewers: Vec<&str> = Vec::new();
    for (reviewer, _, _, _) in &d.peer_review_items {
        let trimmed = reviewer.trim();
        if trimmed.is_empty() || delivery_is_self_review(d, trimmed) {
            continue;
        }
        let label = view.model.label(trimmed);
        if !reviewers.contains(&label) {
            reviewers.push(label);
            if reviewers.len() >= 3 {
                break;
            }
        }
    }
    if !reviewers.is_empty() {
        tip.push_str(&format!("\nReviewers: {}", reviewers.join(", ")));
    }
    tip
}

fn paint_delivery_artifacts_row(
    ui: &Ui,
    d: &DeliveryNode,
    footer_rect: Rect,
    p: theme::Palette,
    dark: bool,
) {
    let footer_clip = footer_rect.intersect(ui.clip_rect());
    if !footer_clip.is_positive() {
        return;
    }
    let cy = footer_rect.center().y;
    let painter = ui.painter().with_clip_rect(footer_clip);

    let Some(primary) = d.artifacts.first() else {
        // Record-only delivery: quiet label + optional right-aligned issue timestamp
        let rec_galley = WidgetText::from(RichText::new("Record only").size(10.5_f32).color(p.muted))
            .into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                (footer_rect.width() - 42.0_f32).max(40.0_f32),
                TextStyle::Small,
            );
        painter.galley(
            pos2(footer_rect.left(), cy - rec_galley.size().y * 0.5_f32),
            rec_galley,
            p.muted,
        );
        if let Some(ts) = d.issued_created {
            let ts_g = WidgetText::from(
                RichText::new(clock(ts))
                    .monospace()
                    .size(10.0_f32)
                    .color(p.muted),
            )
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let tsz = ts_g.size();
            painter.galley(pos2(footer_rect.right() - tsz.x, cy - tsz.y * 0.5_f32), ts_g, p.muted);
        }
        return;
    };

    let mut left_x = footer_rect.left();

    // Primary artifact format badge pill (`ZIP`, `MD`, `JSON`, `CSV`, etc.)
    if !primary.badge.is_empty() {
        let [r, g, b] = primary.color;
        let col = Color32::from_rgb(r, g, b);
        let fill = widgets::dual_wash(p, dark, col);
        let ink = p.ink_on(col, fill);
        let galley = WidgetText::from(design::mono_bold(primary.badge, 9.2_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let gsz = galley.size();
        let pill_w = gsz.x.ceil() + 10.0_f32;
        let pill_h = (gsz.y.ceil() + 4.0_f32).clamp(16.0_f32, footer_rect.height() - 2.0_f32);
        let pill_rect = Rect::from_min_size(pos2(left_x, cy - pill_h * 0.5_f32), vec2(pill_w, pill_h));
        painter.rect_filled(pill_rect, CornerRadius::same(4), fill);
        painter.rect_stroke(
            pill_rect,
            CornerRadius::same(4),
            Stroke::new(0.75_f32, ink.gamma_multiply(0.38_f32)),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(
                pill_rect.center().x - gsz.x * 0.5_f32,
                pill_rect.center().y - gsz.y * 0.5_f32,
            ),
            galley,
            ink,
        );
        left_x = pill_rect.right() + 6.0_f32;
    }

    let mut right_x = footer_rect.right();

    // Extra file count (`+3`) right-aligned when package contains multiple artifacts
    let extra_files = d.artifacts.len().saturating_sub(1);
    if extra_files > 0 {
        let extra_g = WidgetText::from(
            RichText::new(format!("+{extra_files}"))
                .monospace()
                .size(10.0_f32)
                .color(p.muted),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let esz = extra_g.size();
        if right_x - esz.x - left_x >= 44.0_f32 {
            painter.galley(pos2(right_x - esz.x, cy - esz.y * 0.5_f32), extra_g, p.muted);
            right_x -= esz.x + 6.0_f32;
        }
    }

    // Primary artifact filename + human byte size (`Tool-check-in_shop-package.zip · 163 KB`)
    let raw_name = if !primary.name.trim().is_empty() {
        primary.name.trim()
    } else if !primary.path.trim().is_empty() {
        primary
            .path
            .trim()
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(primary.path.trim())
    } else {
        ""
    };

    let size_galley = primary.size.map(|bytes| {
        let txt = if raw_name.is_empty() {
            compact_bytes(bytes)
        } else {
            format!(" · {}", compact_bytes(bytes))
        };
        WidgetText::from(RichText::new(txt).monospace().size(10.0_f32).color(p.muted))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    });

    let avail_w = (right_x - left_x).max(0.0_f32);
    if avail_w < 16.0_f32 {
        return;
    }

    let size_w = size_galley.as_ref().map_or(0.0_f32, |g| g.size().x.ceil());
    let show_size = size_galley.is_some() && (raw_name.is_empty() || avail_w >= size_w + 36.0_f32);
    let name_max_w = if show_size {
        (avail_w - size_w).max(24.0_f32)
    } else {
        avail_w
    };

    let mut next_x = left_x;
    if !raw_name.is_empty() {
        let name_col = p.text.lerp_to_gamma(p.muted, 0.24_f32);
        let fitted_name = theme::elide_filename_to_width(ui, raw_name, name_max_w, |s| {
            RichText::new(s)
                .monospace()
                .size(10.2_f32)
                .color(name_col)
        });
        let name_g = WidgetText::from(
            RichText::new(fitted_name.as_ref())
                .monospace()
                .size(10.2_f32)
                .color(name_col),
        )
        .into_galley(ui, Some(TextWrapMode::Truncate), name_max_w, TextStyle::Small);
        let nsz = name_g.size();
        painter.galley(pos2(left_x, cy - nsz.y * 0.5_f32), name_g, name_col);
        next_x = left_x + nsz.x.min(name_max_w);
    }
    if show_size {
        if let Some(sg) = size_galley {
            let ssz = sg.size();
            painter.galley(pos2(next_x, cy - ssz.y * 0.5_f32), sg, p.muted);
        }
    }
}
