//! Stage Canvas Column 2: Shared Work & Outcomes cards, Atelier Evening Tea
//! Hearth with Living Octagonal Table, agreements pills, outcome rows, and
//! readiness telemetry.
use super::super::super::{widgets, TEAL};
use super::super::{
    model::{
        clip, outcome_is_withdrawn, Node, NowState, OutcomeNode, PersonaNow, WorkNode,
        WorkcellSummary,
    },
    stream, Action, Actions, Focus, Tool, View,
};
use super::{
    append_radial_pool, edges, lit_opacity, tooltips_allowed, LitSet, COL_INSET_X, CORAL_ISSUE,
};
use crate::desktop::{
    design,
    neural::geom::{cubic_bezier_point, paint_bezier_arrowhead},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, Vec2, WidgetText,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap},
    hash::{Hash, Hasher},
    path::PathBuf,
};

const INDIGO_CONSENSUS: Color32 = Color32::from_rgb(142, 152, 232);
const MAX_OUTCOME_ROWS: usize = 6;

struct WorkCardHeightCache {
    root: PathBuf,
    records_generation: u64,
    width_px: i32,
    heights: HashMap<String, (u64, f32)>,
}

thread_local! {
    static WORK_CARD_HEIGHT_CACHE: RefCell<Option<WorkCardHeightCache>> =
        const { RefCell::new(None) };
}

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
                        ui.label(
                            design::semibold("No active work yet", theme::SUBHEADING_TEXT)
                                .color(p.text),
                        );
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

    // Center a lone Work/Tea Hearth vertically; top-align when 2+ works are present
    // so Columns 1, 2, and 3 share one crisp top baseline.
    let height_key = ui.id().with("col2-works-content-h");
    let width_px = card_w.round() as i32;
    let can_center = works.len() == 1 && col_rect.height() > 260.0_f32;
    let prev_measured = if can_center {
        ui.ctx()
            .data(|d| d.get_temp::<(i32, f32)>(height_key))
            .and_then(|(saved_w, saved_h)| (saved_w == width_px).then_some(saved_h))
    } else {
        None
    };
    let top_pad = if can_center {
        match prev_measured {
            Some(content_h) if content_h > 20.0_f32 && content_h < col_rect.height() - 24.0_f32 => {
                ((col_rect.height() - content_h) * 0.32_f32)
                    .clamp(0.0_f32, col_rect.height() * 0.22_f32)
            }
            Some(_) => 0.0_f32,
            None => (col_rect.height() * 0.12_f32).clamp(10.0_f32, 72.0_f32),
        }
    } else {
        0.0_f32
    };

    let stacked_works = works.len() >= 2;
    egui::ScrollArea::vertical()
        .id_salt("stage-works")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let scroll_clip_rect = ui.clip_rect();
            egui::Frame::new()
                .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                .show(ui, |ui| {
                    ui.set_min_width(card_w);
                    if top_pad > 0.5_f32 {
                        ui.add_space(top_pad);
                    }
                    let start_y = ui.cursor().min.y;
                    ui.spacing_mut().item_spacing.y =
                        if stacked_works { 9.0_f32 } else { 12.0_f32 };
                    for &work in works {
                        let work_live = work.is_open()
                            && work.members.iter().any(|m| {
                                view.model
                                    .persona_in_work(m, &work.id)
                                    .is_some_and(|person| person.state.is_live())
                            });
                        let mut hasher = DefaultHasher::new();
                        stacked_works.hash(&mut hasher);
                        work.is_social().hash(&mut hasher);
                        work.is_open().hash(&mut hasher);
                        work_live.hash(&mut hasher);
                        work.members.len().hash(&mut hasher);
                        work.invited_members.len().hash(&mut hasher);
                        work.declined_members.len().hash(&mut hasher);
                        work.outcomes.len().hash(&mut hasher);
                        work.deliveries.len().hash(&mut hasher);
                        work.agreements.len().hash(&mut hasher);
                        work.delegated_tasks.len().hash(&mut hasher);
                        work.open_requests.hash(&mut hasher);
                        work.social_exchange_count.hash(&mut hasher);
                        work.latest_social_exchange.is_some().hash(&mut hasher);
                        matches!(focus, Focus::Work(id) if id == &work.id).hash(&mut hasher);
                        let layout_sig = hasher.finish();

                        let cached_h = WORK_CARD_HEIGHT_CACHE.with(|cell| {
                            let borrow = cell.borrow();
                            let cache = borrow.as_ref()?;
                            if cache.root != view.root
                                || cache.records_generation != view.model.records_generation
                                || cache.width_px != width_px
                            {
                                return None;
                            }
                            cache.heights.get(work.id.as_str()).and_then(|&(sig, h)| {
                                (sig == layout_sig && h.is_finite() && h > 0.0_f32).then_some(h)
                            })
                        });
                        let culled_rect = cached_h.and_then(|h| {
                            let pr = Rect::from_min_size(ui.cursor().min, vec2(card_w, h));
                            (!pr.intersects(scroll_clip_rect.expand(48.0_f32)))
                                .then(|| ui.allocate_space(pr.size()).1)
                        });
                        let card_rect = match culled_rect {
                            Some(r) => r,
                            None => {
                                let r = paint_work_card(
                                    ui,
                                    view,
                                    work,
                                    card_w,
                                    col_rect,
                                    stacked_works,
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
                                if r.height().is_finite() && r.height() > 0.0_f32 {
                                    WORK_CARD_HEIGHT_CACHE.with(|cell| {
                                        let mut slot = cell.borrow_mut();
                                        let reset = slot.as_ref().is_none_or(|c| {
                                            c.root != view.root
                                                || c.records_generation
                                                    != view.model.records_generation
                                                || c.width_px != width_px
                                        });
                                        if reset {
                                            *slot = Some(WorkCardHeightCache {
                                                root: view.root.to_path_buf(),
                                                records_generation: view.model.records_generation,
                                                width_px,
                                                heights: HashMap::new(),
                                            });
                                        }
                                        if let Some(cache) = slot.as_mut() {
                                            if cache.heights.len() >= 256 {
                                                cache.heights.clear();
                                            }
                                            cache
                                                .heights
                                                .insert(work.id.clone(), (layout_sig, r.height()));
                                        }
                                    });
                                }
                                r
                            }
                        };
                        if card_rect.intersects(col_rect) {
                            let vis_top = card_rect.top().max(col_rect.top());
                            let vis_bottom = card_rect.bottom().min(col_rect.bottom());
                            if vis_bottom > vis_top + 4.0_f32 {
                                // Store the actual full visible clipped Rect so Persona→Work and
                                // Work→Delivery/Exchange strands fan across vertical terminal sockets!
                                work_rects.insert(
                                    work.id.as_str(),
                                    Rect::from_min_max(
                                        pos2(card_rect.left(), vis_top),
                                        pos2(card_rect.right(), vis_bottom),
                                    ),
                                );
                            }
                        }
                    }
                    let content_h = (ui.cursor().min.y - start_y).max(0.0_f32);
                    if can_center && content_h.is_finite() {
                        let changed =
                            prev_measured.is_none_or(|prev| (prev - content_h).abs() > 1.0_f32);
                        if changed {
                            ui.ctx()
                                .data_mut(|d| d.insert_temp(height_key, (width_px, content_h)));
                            super::request_bounded_overflow_repaint(ui.ctx(), height_key);
                        }
                    }
                    ui.add_space(if stacked_works { 4.0_f32 } else { 8.0_f32 });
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
    stacked_works: bool,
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
    let is_social = work.is_social();
    let selected = matches!(focus, Focus::Work(id) if id == &work.id);
    let hovered = matches!(hovered_node, Some(Node::Work(id)) if id == &work.id);
    let is_lit = active_lit.has_work(&work.id);
    let raw_alpha = lit_opacity(dark, is_lit, active_lit.is_empty(), has_focus);
    // Keep Evening Tea Hearth legible (>= 0.68) even when dimmed under Task/Delivery focus
    let alpha = if is_social {
        raw_alpha.max(0.68_f32)
    } else {
        raw_alpha
    };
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

    let hearth_brass = if dark {
        Color32::from_rgb(226, 174, 88)
    } else {
        p.amber
    };
    let task_sapphire = if dark {
        Color32::from_rgb(106, 156, 228)
    } else {
        p.blue
    };

    let base_fill = if is_social {
        // Warm candlelit amber-walnut Hearth fill
        p.panel
            .lerp_to_gamma(p.amber, if dark { 0.085_f32 } else { 0.048_f32 })
    } else if work_pending_invites {
        p.panel
            .lerp_to_gamma(p.amber, if dark { 0.035_f32 } else { 0.025_f32 })
    } else if work.is_open() && !work_unassigned {
        p.panel
            .lerp_to_gamma(p.accent, if dark { 0.038_f32 } else { 0.028_f32 })
    } else {
        p.panel
    };
    let fill = if selected {
        let sel_tone = if is_social { p.amber } else { p.accent };
        p.panel
            .lerp_to_gamma(sel_tone, if dark { 0.15_f32 } else { 0.09_f32 })
    } else if hovered {
        base_fill.lerp_to_gamma(p.hover, if dark { 0.48_f32 } else { 0.42_f32 })
    } else {
        base_fill
    };

    let live_breath = if work_live {
        design::organic_breath(time, 3.8_f64, edges::phase_for(&work.id))
    } else {
        0.0_f32
    };
    let card_stroke = if selected {
        let col = p.ink_on(if is_social { p.amber } else { p.accent }, fill);
        Stroke::new(1.5_f32, col)
    } else if hovered {
        let col = p.ink_on(if is_social { p.amber } else { p.accent }, fill);
        Stroke::new(1.3_f32, col.gamma_multiply(0.82_f32))
    } else if work_live {
        let live_tone = if is_social { p.ink(hearth_brass) } else { p.ink(TEAL) };
        let col = p
            .border
            .lerp_to_gamma(live_tone, if dark { 0.62_f32 } else { 0.50_f32 });
        Stroke::new(
            1.3_f32,
            col.gamma_multiply(0.68_f32 + 0.32_f32 * live_breath),
        )
    } else if is_lit && !active_lit.is_empty() {
        Stroke::new(
            1.2_f32,
            widgets::dual_border(p, dark, if is_social { p.amber } else { p.accent }),
        )
    } else if is_social {
        Stroke::new(
            0.95_f32,
            p.border
                .lerp_to_gamma(p.ink(p.amber), if dark { 0.36_f32 } else { 0.28_f32 }),
        )
    } else {
        Stroke::new(
            0.9_f32,
            p.hairline.lerp_to_gamma(p.border, 0.55_f32),
        )
    };

    let mut card_rect = Rect::NOTHING;
    ui.scope(|ui| {
        if alpha < 0.99_f32 {
            ui.multiply_opacity(alpha);
        }
        let inner_margin = if card_w < 204.0_f32 {
            Margin::symmetric(10, 9)
        } else if stacked_works {
            Margin::symmetric(13, 9)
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
                ui.spacing_mut().item_spacing.y =
                    if stacked_works { 4.5_f32 } else { 6.0_f32 };

                // Clickable top zone: single warm EVENING TEA emblem or Task status pill + counts + editorial Serif title
                let mut agree_pill_rect: Option<Rect> = None;
                let mut table_persona_interacted = false;
                let header_resp = ui
                    .vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 5.0_f32;

                        // Single warm EVENING TEA emblem pill for social Hearths (never `OPEN` + `TEA` double pill!)
                        let (phase_label, phase_tone): (Cow<'static, str>, Color32) = if is_social {
                            if work_pending_invites {
                                (
                                    Cow::Owned(format!("TEA · {} INVITED", work.invited_members.len())),
                                    p.amber,
                                )
                            } else if work.is_open() {
                                (Cow::Borrowed("EVENING TEA"), p.amber)
                            } else {
                                (Cow::Borrowed("TEA · CLOSED"), p.muted)
                            }
                        } else if work_live {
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
                        let exchange_phrase = if work.social_exchange_count == 1 {
                            "1 exchange".to_owned()
                        } else if work.social_exchange_count > 1 {
                            format!("{} exchanges", work.social_exchange_count)
                        } else {
                            "Quiet table".to_owned()
                        };
                        let social_counts_full = format!("{members_n} in room · {exchange_phrase}");

                        // Clean, complete English counts (never chop words like `"deliv"`) and
                        // exact pixel measurement so counts NEVER silently vanish at 252..305px!
                        let (counts_full, counts_compact): (Option<String>, Option<String>) =
                            if is_social {
                                let has_counts = members_n > 0
                                    || work.social_exchange_count > 0
                                    || !work.invited_members.is_empty();
                                (
                                    has_counts.then(|| social_counts_full.clone()),
                                    has_counts.then(|| exchange_phrase.clone()),
                                )
                            } else {
                                let p_word = if members_n == 1 { "persona" } else { "personas" };
                                let d_word = if deliveries_n == 1 {
                                    "delivery"
                                } else {
                                    "deliveries"
                                };
                                let full = match (members_n > 0, deliveries_n > 0) {
                                    (true, true) => {
                                        Some(format!("{members_n} {p_word} · {deliveries_n} {d_word}"))
                                    }
                                    (true, false) => Some(format!("{members_n} {p_word}")),
                                    (false, true) => Some(format!("{deliveries_n} {d_word}")),
                                    (false, false) => None,
                                };
                                let compact = match (members_n > 0, deliveries_n > 0) {
                                    (true, true) => Some(format!("{members_n} · {deliveries_n} {d_word}")),
                                    _ => full.clone(),
                                };
                                (full, compact)
                            };

                        let measure_counts_w = |ui: &Ui, txt: &str| -> f32 {
                            WidgetText::from(
                                RichText::new(txt)
                                    .monospace()
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.muted),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            )
                            .size()
                            .x
                            .ceil()
                        };
                        let full_counts_w = counts_full
                            .as_deref()
                            .map(|s| measure_counts_w(ui, s));
                        let compact_counts_w = counts_compact
                            .as_deref()
                            .map(|s| measure_counts_w(ui, s));

                        // Row 1: Single emblem/status pill + inline agreements when room allows + exact-fit right counts
                        let mut painted_agreements = false;
                        let mut painted_counts = false;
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

                            if !work.agreements.is_empty() && ui.available_width() >= 96.0_f32 {
                                agree_pill_rect =
                                    Some(paint_work_agreements_pill(ui, work, p, dark));
                                painted_agreements = true;
                            }

                            let rem_w = ui.available_width();
                            let inline_choice: Option<&str> = match (
                                counts_full.as_deref(),
                                full_counts_w,
                                counts_compact.as_deref(),
                                compact_counts_w,
                            ) {
                                (Some(full), Some(fw), _, _) if fw + 6.0_f32 <= rem_w => {
                                    Some(full)
                                }
                                (_, _, Some(compact), Some(cw)) if cw + 6.0_f32 <= rem_w => {
                                    Some(compact)
                                }
                                _ => None,
                            };
                            if let Some(counts) = inline_choice {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(counts)
                                                .monospace()
                                                .size(theme::CAPTION_TEXT)
                                                .color(p.muted),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                });
                                painted_counts = true;
                            }
                        });
                        if !work.agreements.is_empty() && !painted_agreements {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                agree_pill_rect =
                                    Some(paint_work_agreements_pill(ui, work, p, dark));
                                if !painted_counts {
                                    let rem_w = ui.available_width();
                                    let sub_choice: Option<&str> = match (
                                        counts_full.as_deref(),
                                        full_counts_w,
                                        counts_compact.as_deref(),
                                        compact_counts_w,
                                    ) {
                                        (Some(full), Some(fw), _, _) if fw + 6.0_f32 <= rem_w => {
                                            Some(full)
                                        }
                                        (_, _, Some(compact), Some(cw))
                                            if cw + 6.0_f32 <= rem_w =>
                                        {
                                            Some(compact)
                                        }
                                        _ => None,
                                    };
                                    if let Some(counts) = sub_choice {
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(counts)
                                                            .monospace()
                                                            .size(theme::CAPTION_TEXT)
                                                            .color(p.muted),
                                                    )
                                                    .extend()
                                                    .selectable(false),
                                                );
                                            },
                                        );
                                        painted_counts = true;
                                    }
                                }
                            });
                        }

                        // Row 2: Crisp 14.5pt Inter SemiBold work title (`theme::SUBHEADING_TEXT`)
                        let title_text = if work.title.trim().is_empty() {
                            if is_social {
                                "Evening Tea"
                            } else {
                                "Untitled work"
                            }
                        } else {
                            work.title.as_str()
                        };
                        let title_rt =
                            design::semibold(title_text, theme::SUBHEADING_TEXT).color(p.text);
                        ui.add(
                            egui::Label::new(title_rt)
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );

                        // Always render counts on a clean metadata line if Row 1 couldn't fit them
                        // (prevents silent count drops on both task and social cards at every width!)
                        if !painted_counts {
                            if let Some(counts) =
                                counts_full.as_deref().or(counts_compact.as_deref())
                            {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(counts)
                                            .monospace()
                                            .size(theme::CAPTION_TEXT)
                                            .color(p.muted),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            }
                        }

                        if !is_social && (!work.members.is_empty() || !work.invited_members.is_empty())
                        {
                            paint_work_member_chips(ui, view, work, p, dark);
                        }
                    })
                    .response
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);

                // Living Octagonal Atelier Table for Evening Tea Hearth cards (replaces the
                // duplicated bottom quote box and fills Column 2 with live spatial choreography!)
                if is_social {
                    ui.add_space(2.0_f32);
                    let (seat_hovered, seat_clicked) = paint_octagonal_atelier_table(
                        ui,
                        view,
                        work,
                        inner_w,
                        stacked_works,
                        work_live,
                        active_lit,
                        time,
                        focus,
                        next_hovered,
                        p,
                        dark,
                    );
                    if seat_hovered {
                        any_outcome_hovered = true;
                        table_persona_interacted = true;
                    }
                    if seat_clicked {
                        table_persona_interacted = true;
                    }
                }

                let allow_tooltips = tooltips_allowed(ui, view);

                // Concise ACP workcell attribution strip (active live workcells in crisp teal;
                // recent completed workcells in subtle muted chips when none are active).
                if !work.delegated_tasks.is_empty() {
                    let (wc_hov, wc_clicked) = paint_work_workcell_strip(
                        ui,
                        view,
                        work,
                        inner_w,
                        allow_tooltips,
                        time,
                        p,
                        dark,
                    );
                    if wc_hov {
                        work_hovered = true;
                    }
                    if wc_clicked {
                        work_clicked = true;
                    }
                }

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
                if !agree_acted && !table_persona_interacted && header_resp.clicked() {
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

        // Burnished brass top hairline for Evening Tea Hearth vs sapphire craft hairline for Task Work
        let hearth_accent = if is_social { hearth_brass } else { task_sapphire };
        let top_accent = if work_live {
            let live_lift = if is_social {
                Color32::from_rgb(245, 206, 128)
            } else {
                TEAL
            };
            Some(hearth_accent.lerp_to_gamma(live_lift, 0.42_f32 + 0.35_f32 * live_breath))
        } else {
            Some(if selected {
                if is_social { hearth_brass } else { p.accent }
            } else {
                hearth_accent
            })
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
    // Generous +14.5px left text offset so hollow `○ Lyra` circle never collides with `L`
    let (rect, _) = ui.allocate_exact_size(
        vec2(sz.x + 20.0_f32, (sz.y + 3.0_f32).max(15.5_f32)),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    if invited {
        painter.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(0.75_f32, border_col),
            StrokeKind::Inside,
        );
    }
    let dot_c = pos2(rect.left() + 7.0_f32, rect.center().y);
    if invited {
        painter.circle_stroke(dot_c, 2.5_f32, Stroke::new(1.15_f32, text_col));
    } else {
        let dot_ink = p.ink_on(dot_color, fill);
        painter.circle_filled(dot_c, 2.6_f32, dot_ink);
    }
    painter.galley(
        pos2(rect.left() + 14.5_f32, rect.center().y - sz.y * 0.5_f32),
        galley,
        text_col,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_work_workcell_strip(
    ui: &mut Ui,
    view: &View,
    work: &WorkNode,
    inner_w: f32,
    allow_tooltips: bool,
    time: f64,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let active_tasks: Vec<&WorkcellSummary> = work
        .delegated_tasks
        .iter()
        .filter(|wc| wc.is_active)
        .collect();
    let recent_tasks: Vec<&WorkcellSummary> = work
        .delegated_tasks
        .iter()
        .filter(|wc| !wc.is_active)
        .collect();
    if active_tasks.is_empty() && recent_tasks.is_empty() {
        return (false, false);
    }

    let showing_active = !active_tasks.is_empty();
    let (display_list, max_shown) = if showing_active {
        (&active_tasks, 3usize)
    } else {
        (&recent_tasks, 2usize)
    };
    let mut any_hovered = false;
    let mut any_clicked = false;
    let max_chip_w = (inner_w - 2.0_f32).max(60.0_f32);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
        for (idx, wc) in display_list.iter().take(max_shown).enumerate() {
            let badge = wc.badge_label();
            let label = if badge.trim().is_empty() {
                "ACP Workcell".to_owned()
            } else {
                badge
            };
            let fill = if showing_active {
                widgets::dual_wash(p, dark, TEAL)
            } else {
                p.field
            };
            let ink = if showing_active {
                p.ink_on(TEAL, fill)
            } else {
                p.muted
            };
            let stroke = if showing_active {
                Stroke::new(0.85_f32, p.border_for(TEAL))
            } else {
                Stroke::new(0.7_f32, p.hairline)
            };
            let dot_zone = 11.0_f32;
            let chrome_w = dot_zone + 11.0_f32;
            let max_text_w = (max_chip_w - chrome_w).max(36.0_f32);
            let rt = if showing_active {
                design::semibold(&label, theme::CAPTION_TEXT).color(ink)
            } else {
                RichText::new(&label)
                    .size(theme::CAPTION_TEXT)
                    .color(ink)
            };
            let galley = WidgetText::from(rt).into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                max_text_w,
                TextStyle::Small,
            );
            let sz = galley.size();
            let chip_w = (chrome_w + sz.x.min(max_text_w)).ceil().min(max_chip_w);
            let chip_h = if showing_active { 18.0_f32 } else { 17.0_f32 };
            let (rect, resp) = ui.allocate_exact_size(vec2(chip_w, chip_h), Sense::click());
            if ui.is_rect_visible(rect) {
                let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
                painter.rect(rect, CornerRadius::same(6), fill, stroke, StrokeKind::Inside);
                let cy = rect.center().y;
                let dot_c = pos2(rect.left() + 8.0_f32, cy);
                if showing_active {
                    let phase = 0.45_f32
                        + 0.55_f32 * design::organic_breath(time, 2.8_f64, idx as f64 * 0.35_f64);
                    painter.circle_filled(dot_c, 3.8_f32, ink.gamma_multiply(0.26_f32 * phase));
                    painter.circle_filled(dot_c, 2.2_f32, ink);
                } else {
                    painter.circle_filled(
                        dot_c,
                        1.9_f32,
                        p.ink_on(TEAL, fill).gamma_multiply(0.62_f32),
                    );
                }
                painter.galley(
                    pos2(rect.left() + 5.5_f32 + dot_zone, cy - sz.y * 0.5_f32),
                    galley,
                    ink,
                );
            }
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
            let resp = if resp.hovered() {
                any_hovered = true;
                if allow_tooltips {
                    let surface = if wc.surface_label.trim().is_empty() {
                        "ACP"
                    } else {
                        wc.surface_label.trim()
                    };
                    let resolved = match (
                        wc.model_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        wc.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    ) {
                        (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
                            format!("{name} ({id})")
                        }
                        (Some(name), _) => name.to_owned(),
                        (None, Some(id)) => id.to_owned(),
                        (None, None) => wc
                            .display_model()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(if showing_active {
                                "Resolving model…"
                            } else {
                                "Model unavailable"
                            })
                            .to_owned(),
                    };
                    let hdr = if showing_active {
                        "Active ACP Workcell"
                    } else {
                        "Recent ACP Workcell"
                    };
                    let persona_line = if wc.actor.trim().is_empty() {
                        String::new()
                    } else {
                        format!("\nPersona: {}", view.model.label(&wc.actor))
                    };
                    resp.on_hover_text(format!(
                        "{hdr}{persona_line}\nSurface: {surface}\nModel: {resolved}\nStatus: {}",
                        wc.status
                    ))
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                any_clicked = true;
            }
        }

        let extra_shown = display_list.len().saturating_sub(max_shown);
        if extra_shown > 0 {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("+{extra_shown} more"))
                        .monospace()
                        .size(theme::CAPTION_TEXT)
                        .color(if showing_active {
                            p.ink(TEAL)
                        } else {
                            p.muted
                        }),
                )
                .selectable(false),
            );
        }
    });
    (any_hovered, any_clicked)
}

fn paint_work_member_chips(
    ui: &mut Ui,
    view: &View,
    work: &WorkNode,
    p: theme::Palette,
    dark: bool,
) {
    let total = work.members.len() + work.invited_members.len();
    let max_chips: usize = if total <= 10 { 8 } else { 6 };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
        let mut shown = 0usize;
        for mid in &work.members {
            if shown >= max_chips {
                break;
            }
            let name = short_member_name(view.model.label(mid));
            paint_member_status_chip(ui, &name, view.color(mid), false, p, dark);
            shown += 1;
        }
        for mid in &work.invited_members {
            if shown >= max_chips {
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

/// Format an Evening Tea latest-exchange attribution cleanly — NEVER displays `→ You:` for a
/// room-wide tea reply, displaying `· Tea Table:` instead.
fn format_tea_exchange_tooltip(
    view: &View,
    from: &str,
    to: &str,
    preview: &str,
) -> String {
    let cleaned = stream::sanitize_single_line_preview(&stream::strip_workspace_prefixes(
        preview, view.root,
    ));
    let cleaned = cleaned.trim();
    let from_label = clip(view.model.label(from), 18);
    let to_trimmed = to.trim();
    let is_room_wide = to_trimmed.is_empty()
        || to_trimmed == "*"
        || to_trimmed.eq_ignore_ascii_case("everyone")
        || to_trimmed.eq_ignore_ascii_case("you")
        || to_trimmed.eq_ignore_ascii_case("user")
        || to_trimmed.eq_ignore_ascii_case(from);
    let header = if is_room_wide {
        format!("{from_label} · Tea Table:")
    } else {
        format!("{from_label} → {}:", clip(view.model.label(to_trimmed), 18))
    };
    if cleaned.is_empty() {
        header
    } else {
        format!("{header}\n“{}”", clip(cleaned, 180))
    }
}

/// Living Octagonal Atelier Table painted inside Evening Tea Hearth cards:
/// warm radial lamplight halo, machined 8-sided walnut-brass table, 22px luminous
/// compass seat medallions around the octagon rim, invited peers outside the rim
/// with dashed golden doorway arcs, glowing directional bezier dialogue chords
/// across the table, and center-bound beams when a peer is composing for the room.
#[allow(clippy::too_many_arguments)]
fn paint_octagonal_atelier_table<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    work: &'a WorkNode,
    width: f32,
    stacked: bool,
    work_live: bool,
    active_lit: &LitSet,
    time: f64,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let model = view.model;
    let table_h = if stacked { 118.0_f32 } else { 172.0_f32 };
    let (rect, _) = ui.allocate_exact_size(vec2(width, table_h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return (false, false);
    }

    let soft_gl = design::is_software_gl();
    let clip_rect = ui.clip_rect().intersect(rect);
    let painter = ui.painter().with_clip_rect(clip_rect);
    let center = rect.center();
    let brass = if dark {
        Color32::from_rgb(220, 172, 92)
    } else {
        p.ink(p.amber)
    };
    let hearth_breath = if work_live && time > 0.0_f64 {
        design::organic_breath(time, 4.2_f64, edges::phase_for(&work.id))
    } else {
        0.42_f32
    };

    // 1. Warm amber radial lamplight halo behind the octagon (single Mesh, skipped on software GL)
    if !soft_gl {
        let rx = (rect.width() * 0.46_f32).max(52.0_f32);
        let ry = (rect.height() * 0.48_f32).max(52.0_f32);
        let peak = if dark {
            0.13_f32 + 0.05_f32 * hearth_breath
        } else {
            0.075_f32 + 0.025_f32 * hearth_breath
        };
        design::paint_pooled_mesh(&painter, 26, 24, |halo| {
            append_radial_pool(halo, center, rx, ry, p.amber.gamma_multiply(peak), 24);
        });
    }

    // 2. Machined 8-sided Octagonal Atelier Table
    let min_dim = rect.width().min(rect.height());
    let has_invited = !work.invited_members.is_empty();
    let max_side_r =
        (rect.width() * 0.5_f32 - 11.5_f32 - 16.5_f32 - 44.0_f32).max(24.0_f32);
    let max_vert_r =
        (rect.height() * 0.5_f32 - 11.5_f32 - 18.5_f32 - 12.5_f32).max(18.0_f32);
    let base_r = if stacked {
        if has_invited {
            (min_dim * 0.21_f32).clamp(18.0_f32, 31.5_f32)
        } else {
            (min_dim * 0.225_f32).clamp(18.0_f32, 33.0_f32)
        }
    } else if has_invited {
        (min_dim * 0.24_f32).clamp(24.0_f32, 43.0_f32)
    } else {
        (min_dim * 0.27_f32).clamp(24.0_f32, 46.0_f32)
    };
    let table_r = base_r.min(max_side_r).min(max_vert_r);
    let oct_points = |r: f32| -> Vec<Pos2> {
        (0..8usize)
            .map(|k| {
                let a = (k as f32) * std::f32::consts::FRAC_PI_4 + std::f32::consts::FRAC_PI_8;
                let (sa, ca) = a.sin_cos();
                pos2(center.x + ca * r, center.y + sa * r)
            })
            .collect()
    };
    let table_fill = p
        .plinth
        .lerp_to_gamma(p.amber, if dark { 0.14_f32 } else { 0.075_f32 });
    let outer_pts = oct_points(table_r);
    painter.add(Shape::convex_polygon(
        outer_pts,
        table_fill,
        Stroke::new(1.15_f32, brass.gamma_multiply(if dark { 0.68_f32 } else { 0.58_f32 })),
    ));
    let inner_pts = oct_points(table_r * 0.78_f32);
    painter.add(Shape::closed_line(
        inner_pts,
        Stroke::new(0.65_f32, brass.gamma_multiply(if dark { 0.26_f32 } else { 0.24_f32 })),
    ));

    // Subtle compass crosshair ticks on the table wood
    let cross_r = table_r * 0.52_f32;
    let cross_stroke = Stroke::new(0.55_f32, brass.gamma_multiply(0.18_f32));
    painter.line_segment(
        [pos2(center.x - cross_r, center.y), pos2(center.x + cross_r, center.y)],
        cross_stroke,
    );
    painter.line_segment(
        [pos2(center.x, center.y - cross_r), pos2(center.x, center.y + cross_r)],
        cross_stroke,
    );

    // 3. Seat layout: up to 8 seated members around the octagon rim + invited peers just outside
    const MAX_TABLE_SEATS: usize = 8;
    let seated: Vec<&str> = work
        .members
        .iter()
        .take(MAX_TABLE_SEATS)
        .map(String::as_str)
        .collect();
    let seat_r = table_r + 11.5_f32;
    let seat_count = seated.len();
    let mut seat_pos: BTreeMap<&str, (Pos2, f32)> = BTreeMap::new();
    for (idx, &mid) in seated.iter().enumerate() {
        let angle = if seat_count == 1 {
            -std::f32::consts::FRAC_PI_2
        } else {
            -std::f32::consts::FRAC_PI_2
                + std::f32::consts::TAU * (idx as f32) / (seat_count as f32)
        };
        let (sa, ca) = angle.sin_cos();
        let pt = pos2(center.x + ca * seat_r, center.y + sa * seat_r);
        seat_pos.insert(mid, (pt, angle));
    }

    // 4. Glowing directional Bézier chords across the table for peer dialogue between seated members
    let is_speaking_or_composing = |pr: &PersonaNow| -> bool {
        pr.live_reply
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || matches!(
                pr.active_phase_detail.as_deref(),
                Some("Composing" | "Streaming response")
            )
    };
    let resolve_seated_peer_target = |sender_id: &str, person: &PersonaNow| -> Option<&'a str> {
        if is_speaking_or_composing(person) {
            return None;
        }
        let target = person
            .live_peer_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("user") && *s != "*")?;
        seated.iter().copied().find(|&other_id| {
            other_id != sender_id
                && (other_id.eq_ignore_ascii_case(target)
                    || model.label(other_id).eq_ignore_ascii_case(target))
        })
    };
    let resolve_any_peer_label = |person: &PersonaNow| -> Option<String> {
        if is_speaking_or_composing(person) {
            return None;
        }
        let target = person
            .live_peer_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("user") && *s != "*")?;
        if model.persona(target).is_some() {
            return Some(model.label(target).to_owned());
        }
        model
            .personas
            .iter()
            .find(|other| other.id != person.id && other.label.eq_ignore_ascii_case(target))
            .map(|other| other.label.clone())
            .or_else(|| Some(model.label(target).to_owned()))
    };

    let mut live_peer_chords: Vec<(&str, &str)> = Vec::new();
    for &src_id in &seated {
        let Some(person) = model.persona_in_work(src_id, &work.id).or_else(|| model.persona(src_id))
        else {
            continue;
        };
        if !person.state.is_live() || is_speaking_or_composing(person) {
            continue;
        }
        if let Some(dst_id) = resolve_seated_peer_target(src_id, person) {
            if !live_peer_chords.contains(&(src_id, dst_id)) {
                live_peer_chords.push((src_id, dst_id));
            }
        }
    }

    let hottest = view.flow.hottest_peer_handoff_for(Some(&work.id));
    let mut drawn_pairs: Vec<(&str, &str)> = Vec::new();
    for (i, &id_a) in seated.iter().enumerate() {
        let Some(person_a) = model.persona_in_work(id_a, &work.id).or_else(|| model.persona(id_a))
        else {
            continue;
        };
        for link in &person_a.peers {
            if link.count == 0 {
                continue;
            }
            let Some(&id_b) = seated.iter().skip(i + 1).find(|&&m| m == link.peer.as_str()) else {
                continue;
            };
            if drawn_pairs.iter().any(|&(x, y)| (x == id_a && y == id_b) || (x == id_b && y == id_a))
            {
                continue;
            }
            drawn_pairs.push((id_a, id_b));
            let Some(&(pt_a, _)) = seat_pos.get(id_a) else {
                continue;
            };
            let Some(&(pt_b, _)) = seat_pos.get(id_b) else {
                continue;
            };
            let live_ab = live_peer_chords.contains(&(id_a, id_b));
            let live_ba = live_peer_chords.contains(&(id_b, id_a));
            let is_live_chord = live_ab || live_ba;
            let is_hot = hottest.is_some_and(|h| {
                (h.from == id_a && h.to == id_b) || (h.from == id_b && h.to == id_a)
            });
            // Keep historical `is_hot` chords resting when genuine live peer chords are active.
            let active_chord = is_live_chord || (is_hot && live_peer_chords.is_empty());
            let forward = if live_ab && !live_ba {
                true
            } else if live_ba && !live_ab {
                false
            } else if let Some(h) = hottest.filter(|_| is_hot) {
                h.from == id_a
            } else {
                match model.entry(link.last_seq) {
                    Some(e) if e.actor == id_b && e.target == id_a => false,
                    Some(e) if e.actor == id_a && e.target == id_b => true,
                    _ => link.sent_count >= link.recv_count,
                }
            };
            let (src, dst, src_id, dst_id) = if forward {
                (pt_a, pt_b, id_a, id_b)
            } else {
                (pt_b, pt_a, id_b, id_a)
            };
            let c1 = src.lerp(center, 0.58_f32);
            let c2 = dst.lerp(center, 0.58_f32);
            let ctrl = [src, c1, c2, dst];
            if !ctrl.iter().all(|pt| pt.is_finite()) {
                continue;
            }
            let src_col = p.ink(view.color(src_id));
            let dst_col = p.ink(view.color(dst_id));
            let chord_col = src_col.lerp_to_gamma(dst_col, 0.5_f32);
            let lit = active_lit.is_empty()
                || (active_lit.has_persona(id_a) && active_lit.has_persona(id_b));
            let alpha = if active_chord && lit {
                0.86_f32
            } else if !lit {
                0.10_f32
            } else if dark {
                0.30_f32
            } else {
                0.38_f32
            };
            if active_chord && lit && !soft_gl {
                painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    ctrl,
                    false,
                    Color32::TRANSPARENT,
                    Stroke::new(4.2_f32, chord_col.gamma_multiply(0.18_f32)),
                ));
            }
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                ctrl,
                false,
                Color32::TRANSPARENT,
                Stroke::new(
                    if active_chord { 1.6_f32 } else { 1.0_f32 },
                    chord_col.gamma_multiply(alpha),
                ),
            ));
            // Single directional ember traveling across the hottest historical chord ONLY when
            // no genuine live peer chords are active.
            if live_peer_chords.is_empty() && is_hot && work_live && time > 0.0_f64 && lit {
                let t = ((time * 0.45_f64 + edges::phase_for(src_id)) % 1.0_f64) as f32;
                let pt = cubic_bezier_point(ctrl, t);
                let bead_col = src_col.lerp_to_gamma(dst_col, t);
                if !soft_gl {
                    painter.circle_filled(pt, 4.2_f32, bead_col.gamma_multiply(0.24_f32));
                }
                painter.circle_filled(pt, 2.0_f32, bead_col.gamma_multiply(0.95_f32));
            }
        }
    }

    // Also paint live peer chords where `live_peer_target` matches another seated member
    // (even when historical `count == 0`) with a crisp directional arrowhead + traveling ember!
    for &(src_id, dst_id) in &live_peer_chords {
        let Some(&(src, _)) = seat_pos.get(src_id) else {
            continue;
        };
        let Some(&(dst, _)) = seat_pos.get(dst_id) else {
            continue;
        };
        let c1 = src.lerp(center, 0.58_f32);
        let c2 = dst.lerp(center, 0.58_f32);
        let ctrl = [src, c1, c2, dst];
        if !ctrl.iter().all(|pt| pt.is_finite()) {
            continue;
        }
        let src_col = p.ink(view.color(src_id));
        let dst_col = p.ink(view.color(dst_id));
        let chord_col = src_col.lerp_to_gamma(dst_col, 0.5_f32);
        let lit = active_lit.is_empty()
            || (active_lit.has_persona(src_id) && active_lit.has_persona(dst_id));

        if !drawn_pairs
            .iter()
            .any(|&(x, y)| (x == src_id && y == dst_id) || (x == dst_id && y == src_id))
        {
            drawn_pairs.push((src_id, dst_id));
            if lit && !soft_gl {
                painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    ctrl,
                    false,
                    Color32::TRANSPARENT,
                    Stroke::new(4.2_f32, chord_col.gamma_multiply(0.20_f32)),
                ));
            }
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                ctrl,
                false,
                Color32::TRANSPARENT,
                Stroke::new(1.65_f32, chord_col.gamma_multiply(if lit { 0.88_f32 } else { 0.16_f32 })),
            ));
        }

        // Crisp small directional arrowhead just outside the target seat's 12px bezel so even
        // static screenshots immediately show live chord direction (`Solis → Veritas`).
        if ctrl.iter().all(|pt| pt.is_finite()) {
            let mut arrow_t = 0.78_f32;
            for step in 1..=20 {
                let cand_t = 0.96_f32 - (step as f32) * 0.02_f32;
                if cubic_bezier_point(ctrl, cand_t).distance(dst) >= 13.8_f32 {
                    arrow_t = cand_t;
                    break;
                }
            }
            let arrow_col = src_col
                .lerp_to_gamma(dst_col, arrow_t.max(0.75_f32))
                .gamma_multiply(if lit { 0.96_f32 } else { 0.24_f32 });
            paint_bezier_arrowhead(&painter, ctrl, arrow_t, 6.2_f32, arrow_col);
        }

        if time > 0.0_f64 && lit {
            let t = ((time * 0.52_f64 + edges::phase_for(src_id)) % 1.0_f64) as f32;
            let pt = cubic_bezier_point(ctrl, t);
            let bead_col = src_col.lerp_to_gamma(dst_col, t);
            if !soft_gl {
                painter.circle_filled(pt, 4.6_f32, bead_col.gamma_multiply(0.28_f32));
            }
            painter.circle_filled(pt, 2.2_f32, bead_col.gamma_multiply(0.96_f32));
        }
    }

    // 5. Posture-specific live glows for seated personas:
    //    - Speaking / Composing (`live_reply` or `"Composing"`): center-bound composing beam to table lantern
    //      (checked BEFORE `AddressingPeer` because provider preserves `live_peer_target` when `reply` streams)
    //    - AddressingPeer (`live_peer_target` matches a seated peer): peer chord above carries the ember (NO center beam)
    //    - ThinkingSelf: unmistakable inward amethyst breathing halo + contemplation dots around the persona's own seat
    const SEAT_BEZEL_R: f32 = 12.0_f32;
    for &mid in &seated {
        let Some(pr) = model.persona_in_work(mid, &work.id).or_else(|| model.persona(mid)) else {
            continue;
        };
        if !pr.state.is_live() {
            continue;
        }
        let Some(&(seat_c, _)) = seat_pos.get(mid) else {
            continue;
        };
        if is_speaking_or_composing(pr) {
            let pcol = p.ink(view.color(mid));
            let beam_col = if dark {
                pcol.lerp_to_gamma(brass, 0.35_f32)
            } else {
                pcol
            };
            if !soft_gl {
                painter.line_segment(
                    [seat_c, center],
                    Stroke::new(4.2_f32, beam_col.gamma_multiply(0.18_f32)),
                );
            }
            painter.line_segment(
                [seat_c, center],
                Stroke::new(1.6_f32, beam_col.gamma_multiply(0.84_f32)),
            );
            if time > 0.0_f64 {
                let t = ((time * 0.58_f64 + edges::phase_for(mid)) % 1.0_f64) as f32;
                let pt = seat_c.lerp(center, t);
                painter.circle_filled(pt, 2.2_f32, beam_col.gamma_multiply(0.95_f32));
            }
        } else if resolve_seated_peer_target(mid, pr).is_some() {
            continue;
        } else {
            let b = if time > 0.0_f64 {
                design::organic_breath(time, 3.2_f64, edges::phase_for(mid))
            } else {
                0.5_f32
            };
            let amethyst = p.purple.lerp_to_gamma(view.color(mid), 0.14_f32);
            let ring_col = p.ink(amethyst);
            if !soft_gl {
                painter.circle_filled(
                    seat_c,
                    SEAT_BEZEL_R + 5.2_f32 + 2.2_f32 * b,
                    ring_col.gamma_multiply(if dark {
                        0.24_f32 + 0.10_f32 * b
                    } else {
                        0.18_f32 + 0.08_f32 * b
                    }),
                );
            }
            let ring_r = SEAT_BEZEL_R + 4.4_f32 - 1.8_f32 * b;
            painter.circle_stroke(
                seat_c,
                ring_r,
                Stroke::new(1.85_f32, ring_col.gamma_multiply(0.76_f32 + 0.22_f32 * b)),
            );
            let base_theta = if time > 0.0_f64 {
                (time * 0.45_f64 + edges::phase_for(mid) * std::f64::consts::TAU) as f32
            } else {
                -std::f32::consts::FRAC_PI_6
            };
            for k in 0..3usize {
                let theta = base_theta + (k as f32) * (std::f32::consts::TAU / 3.0_f32);
                let (st, ct) = theta.sin_cos();
                let dot_pt = pos2(
                    seat_c.x + ct * (ring_r + 0.4_f32),
                    seat_c.y + st * (ring_r + 0.4_f32),
                );
                painter.circle_filled(
                    dot_pt,
                    1.85_f32,
                    ring_col.gamma_multiply(0.84_f32 + 0.16_f32 * b),
                );
            }
        }
    }

    // 6. Central warm lantern pearl at table center (hoverable for latest tea exchange summary)
    if !soft_gl {
        painter.circle_filled(
            center,
            8.5_f32 + 2.5_f32 * hearth_breath,
            p.amber.gamma_multiply(if work_live { 0.24_f32 } else { 0.14_f32 }),
        );
    }
    painter.circle_filled(center, 4.2_f32, p.plinth);
    painter.circle_stroke(center, 4.0_f32, Stroke::new(1.1_f32, brass));
    painter.circle_filled(
        center,
        2.1_f32,
        brass.gamma_multiply(0.75_f32 + 0.25_f32 * hearth_breath),
    );

    let mut any_seat_hovered = false;
    let mut any_seat_clicked = false;
    let allow_tooltips = tooltips_allowed(ui, view);

    // 7. Invited peers positioned just outside the octagon rim with dashed golden doorway arcs
    //    (pulsing doorway arc + seat halo + tooltip + click-to-focus when SteppingIn live!)
    let invited_cap = work.invited_members.len().min(4);
    let invite_r = (seat_r + 19.0_f32).min(min_dim * 0.44_f32);
    let mut dash_pts: Vec<Pos2> = Vec::with_capacity(14);
    let inv_min_x = rect.left() + 14.0_f32;
    let inv_max_x = (rect.right() - 14.0_f32).max(inv_min_x);
    let inv_min_y = rect.top() + 14.0_f32;
    let inv_max_y = (rect.bottom() - 14.0_f32).max(inv_min_y);
    for (idx, inv_id) in work.invited_members.iter().take(invited_cap).enumerate() {
        let inv_id = inv_id.as_str();
        let base_ang = if seat_count == 0 {
            -std::f32::consts::FRAC_PI_2
                + std::f32::consts::TAU * (idx as f32) / (invited_cap.max(1) as f32)
        } else {
            let denom = seat_count.max(invited_cap) as f32;
            -std::f32::consts::FRAC_PI_2
                + std::f32::consts::TAU * ((idx as f32) + 0.5_f32) / denom
        };
        let (sa, ca) = base_ang.sin_cos();
        let inv_pt = pos2(
            (center.x + ca * invite_r).clamp(inv_min_x, inv_max_x),
            (center.y + sa * invite_r).clamp(inv_min_y, inv_max_y),
        );
        let rim_pt = pos2(center.x + ca * table_r, center.y + sa * table_r);
        let mid_ctrl = inv_pt.lerp(rim_pt, 0.5_f32) + vec2(-sa * 6.0_f32, ca * 6.0_f32);
        dash_pts.clear();
        for s in 0..=10usize {
            let t = s as f32 / 10.0_f32;
            let u = 1.0_f32 - t;
            let pt = pos2(
                u * u * inv_pt.x + 2.0_f32 * u * t * mid_ctrl.x + t * t * rim_pt.x,
                u * u * inv_pt.y + 2.0_f32 * u * t * mid_ctrl.y + t * t * rim_pt.y,
            );
            dash_pts.push(pt);
        }

        let inv_person = model
            .persona_in_work(inv_id, &work.id)
            .or_else(|| model.persona(inv_id));
        let inv_live = inv_person.is_some_and(|pr| pr.state.is_live());
        let inv_selected = matches!(focus, Focus::Persona(fp) if fp == inv_id);
        let inv_breath = if inv_live && time > 0.0_f64 {
            design::organic_breath(time, 2.8_f64, edges::phase_for(inv_id))
        } else {
            0.45_f32
        };

        if inv_live && !soft_gl {
            painter.add(Shape::line(
                dash_pts.clone(),
                Stroke::new(3.4_f32, brass.gamma_multiply(0.16_f32 + 0.14_f32 * inv_breath)),
            ));
        }
        painter.extend(Shape::dashed_line(
            &dash_pts,
            Stroke::new(
                if inv_live {
                    1.35_f32 + 0.30_f32 * inv_breath
                } else {
                    1.1_f32
                },
                brass.gamma_multiply(if inv_live {
                    0.72_f32 + 0.28_f32 * inv_breath
                } else {
                    0.75_f32
                }),
            ),
            3.5_f32,
            2.8_f32,
        ));
        if inv_live && time > 0.0_f64 {
            let t = ((time * 0.55_f64 + edges::phase_for(inv_id)) % 1.0_f64) as f32;
            let u = 1.0_f32 - t;
            let bead_pt = pos2(
                u * u * inv_pt.x + 2.0_f32 * u * t * mid_ctrl.x + t * t * rim_pt.x,
                u * u * inv_pt.y + 2.0_f32 * u * t * mid_ctrl.y + t * t * rim_pt.y,
            );
            painter.circle_filled(bead_pt, 2.0_f32, brass.gamma_multiply(0.95_f32));
        }

        let inv_pcol = view.color(inv_id);
        let inv_pink = p.ink(inv_pcol);
        if inv_live {
            painter.circle_filled(rim_pt, 2.2_f32, brass.gamma_multiply(0.92_f32));
            if !soft_gl {
                painter.circle_filled(
                    inv_pt,
                    12.2_f32 + 2.4_f32 * inv_breath,
                    brass.gamma_multiply(if dark {
                        0.18_f32 + 0.14_f32 * inv_breath
                    } else {
                        0.15_f32 + 0.11_f32 * inv_breath
                    }),
                );
            }
            painter.circle_stroke(
                inv_pt,
                10.6_f32 + 1.2_f32 * inv_breath,
                Stroke::new(1.25_f32, brass.gamma_multiply(0.52_f32 + 0.44_f32 * inv_breath)),
            );
        }

        let inv_fill = if inv_live {
            p.panel
                .lerp_to_gamma(inv_pcol, if dark { 0.24_f32 } else { 0.14_f32 })
                .lerp_to_gamma(p.amber, if dark { 0.14_f32 } else { 0.08_f32 })
        } else {
            widgets::dual_wash(p, dark, p.amber)
        };
        let node_r = if inv_live { 9.0_f32 } else { 8.5_f32 };
        painter.circle_filled(inv_pt, node_r, inv_fill);
        painter.circle_stroke(
            inv_pt,
            node_r,
            Stroke::new(
                if inv_live || inv_selected { 1.5_f32 } else { 1.0_f32 },
                brass.gamma_multiply(if inv_live || inv_selected { 0.96_f32 } else { 0.82_f32 }),
            ),
        );
        if inv_live {
            // Crisp persona-jewel inner ring paired with the golden outer doorway bezel
            painter.circle_stroke(
                inv_pt,
                7.2_f32,
                Stroke::new(1.25_f32, inv_pink.gamma_multiply(0.92_f32)),
            );
        }
        let init = model
            .label(inv_id)
            .trim()
            .chars()
            .find(|c| c.is_alphanumeric())
            .and_then(|c| c.to_uppercase().next())
            .unwrap_or('?');
        let init_ink = if inv_live {
            p.ink_on(inv_pcol, inv_fill)
        } else {
            p.ink_on(p.amber, inv_fill)
        };
        painter.text(
            inv_pt,
            Align2::CENTER_CENTER,
            init.to_string(),
            FontId::monospace(9.2_f32),
            init_ink,
        );

        let mut inv_hit = Rect::from_center_size(inv_pt, Vec2::splat(20.0_f32));
        if inv_live {
            let inv_name = short_member_name(model.label(inv_id));
            let pill_bg = p
                .panel
                .lerp_to_gamma(inv_pcol, if dark { 0.16_f32 } else { 0.08_f32 })
                .lerp_to_gamma(p.amber, if dark { 0.10_f32 } else { 0.06_f32 });
            let inv_lbl_ink = p.ink_on(inv_pcol, pill_bg);
            let inv_lbl_g = WidgetText::from(design::semibold(&inv_name, 9.2_f32).color(inv_lbl_ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let lsz = inv_lbl_g.size();
            let pad_r = 12.5_f32;
            let raw_lx = if ca >= 0.0_f32 {
                if inv_pt.x + pad_r + lsz.x + 4.0_f32 <= rect.right() - 2.0_f32 {
                    inv_pt.x + pad_r
                } else {
                    inv_pt.x - pad_r - lsz.x
                }
            } else if inv_pt.x - pad_r - lsz.x - 4.0_f32 >= rect.left() + 2.0_f32 {
                inv_pt.x - pad_r - lsz.x
            } else {
                inv_pt.x + pad_r
            };
            let lx_min = rect.left() + 5.0_f32;
            let lx_max = (rect.right() - lsz.x - 5.0_f32).max(lx_min);
            let ly_min = rect.top() + 3.0_f32;
            let ly_max = (rect.bottom() - lsz.y - 3.0_f32).max(ly_min);
            let lx = raw_lx.clamp(lx_min, lx_max);
            let ly = (inv_pt.y - lsz.y * 0.5_f32).clamp(ly_min, ly_max);
            let lbl_pill = Rect::from_min_size(
                pos2(lx - 4.0_f32, ly - 1.5_f32),
                vec2(lsz.x + 8.0_f32, lsz.y + 3.0_f32),
            );
            painter.rect_filled(lbl_pill, CornerRadius::same(5), pill_bg.gamma_multiply(0.94_f32));
            painter.rect_stroke(
                lbl_pill,
                CornerRadius::same(5),
                Stroke::new(0.85_f32, brass.gamma_multiply(0.78_f32)),
                StrokeKind::Inside,
            );
            painter.galley(pos2(lx, ly), inv_lbl_g, inv_lbl_ink);
            inv_hit = inv_hit.union(lbl_pill);
        }
        let iresp = ui
            .interact(
                inv_hit,
                ui.id().with(("tea-table-invited", &work.id, inv_id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        let iresp = if iresp.hovered() {
            any_seat_hovered = true;
            *next_hovered = Some(Node::Persona(inv_id.to_owned()));
            if allow_tooltips {
                let st_lbl = if inv_live {
                    inv_person
                        .and_then(|pr| pr.active_phase_detail.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Stepping into the room…")
                } else {
                    "Invited · considering invitation"
                };
                iresp.on_hover_text(format!(
                    "{} · {st_lbl}\nClick to focus persona",
                    model.label(inv_id)
                ))
            } else {
                iresp
            }
        } else {
            iresp
        };
        if iresp.clicked() {
            any_seat_clicked = true;
            if inv_selected {
                *focus = Focus::None;
            } else {
                *focus = Focus::Persona(inv_id.to_owned());
            }
        }
    }

    // 8. 22px Luminous Compass Seat Nodes around the octagon rim (clickable & hoverable!)
    for &mid in &seated {
        let Some(&(seat_c, angle)) = seat_pos.get(mid) else {
            continue;
        };
        let person = model.persona_in_work(mid, &work.id).or_else(|| model.persona(mid));
        let is_live = person.is_some_and(|pr| pr.state.is_live());
        let is_thinking_self = person.is_some_and(|pr| {
            pr.state.is_live()
                && resolve_seated_peer_target(mid, pr).is_none()
                && !is_speaking_or_composing(pr)
        });
        let is_selected = matches!(focus, Focus::Persona(fp) if fp == mid);
        let pcol = view.color(mid);
        let pink = p.ink(pcol);

        if is_live && !is_thinking_self && !soft_gl {
            let b = if time > 0.0_f64 {
                design::organic_breath(time, 3.4_f64, edges::phase_for(mid))
            } else {
                0.5_f32
            };
            painter.circle_filled(
                seat_c,
                14.5_f32 + 2.5_f32 * b,
                pink.gamma_multiply(if dark { 0.22_f32 } else { 0.18_f32 }),
            );
        }

        // Seat bezel plate + 22px Optical Astrolabe sigil
        let seat_rect = Rect::from_center_size(seat_c, Vec2::splat(22.0_f32));
        painter.circle_filled(seat_c, SEAT_BEZEL_R, p.panel);
        let bezel_stroke_col = if is_thinking_self && !is_selected {
            pink.lerp_to_gamma(p.ink(p.purple), 0.45_f32)
        } else if is_selected || is_live {
            pink
        } else {
            brass.lerp_to_gamma(pink, 0.55_f32).gamma_multiply(0.75_f32)
        };
        painter.circle_stroke(
            seat_c,
            SEAT_BEZEL_R,
            Stroke::new(if is_selected || is_live { 1.4_f32 } else { 0.95_f32 }, bezel_stroke_col),
        );
        view.paint_sigil(ui, seat_rect, mid);

        // Concise 1-word label cleanly placed outward from the 22px compass bezel edge
        let (sa, ca) = angle.sin_cos();
        let name = short_member_name(model.label(mid));
        let lbl_g = WidgetText::from(design::semibold(&name, 9.4_f32).color(p.text)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let lsz = lbl_g.size();
        let raw_lx = if ca > 0.25_f32 {
            seat_c.x + 16.5_f32
        } else if ca < -0.25_f32 {
            seat_c.x - 16.5_f32 - lsz.x
        } else {
            seat_c.x - lsz.x * 0.5_f32
        };
        let raw_ly = if sa < -0.55_f32 {
            seat_c.y - 18.5_f32 - lsz.y
        } else if sa > 0.55_f32 {
            seat_c.y + 18.5_f32
        } else {
            seat_c.y - lsz.y * 0.5_f32
        };
        let lx_min = rect.left() + 2.0_f32;
        let lx_max = (rect.right() - lsz.x - 2.0_f32).max(lx_min);
        let ly_min = rect.top() + 1.0_f32;
        let ly_max = (rect.bottom() - lsz.y - 1.0_f32).max(ly_min);
        let lx = raw_lx.clamp(lx_min, lx_max);
        let ly = raw_ly.clamp(ly_min, ly_max);
        let lbl_col = if is_live || is_selected {
            pink
        } else {
            p.text.lerp_to_gamma(p.muted, 0.18_f32)
        };
        painter.galley(pos2(lx, ly), lbl_g, lbl_col);

        let hit = seat_rect.expand(2.0_f32);
        let sresp = ui
            .interact(hit, ui.id().with(("tea-table-seat", &work.id, mid)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let sresp = if sresp.hovered() {
            any_seat_hovered = true;
            *next_hovered = Some(Node::Persona(mid.to_owned()));
            if allow_tooltips {
                let st_lbl: Cow<'_, str> = match person {
                    Some(pr) if pr.state.is_live() => {
                        if is_speaking_or_composing(pr) {
                            Cow::Borrowed("Speaking…")
                        } else if let Some(peer_lbl) = resolve_any_peer_label(pr) {
                            Cow::Owned(format!("Addressing {peer_lbl}"))
                        } else if let Some(detail) = pr
                            .active_phase_detail
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Cow::Borrowed(detail)
                        } else {
                            Cow::Borrowed(pr.state.label())
                        }
                    }
                    Some(pr) if pr.state == NowState::Waiting => Cow::Borrowed("Listening"),
                    Some(pr) => Cow::Borrowed(
                        pr.active_phase_detail
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| pr.state.label()),
                    ),
                    None => Cow::Borrowed("Seated"),
                };
                let tip = format!("{} · {st_lbl}\nClick to focus persona", model.label(mid));
                sresp.on_hover_text(tip)
            } else {
                sresp
            }
        } else {
            sresp
        };
        if sresp.clicked() {
            any_seat_clicked = true;
            if is_selected {
                *focus = Focus::None;
            } else {
                *focus = Focus::Persona(mid.to_owned());
            }
        }
    }

    // Center lantern tooltip (shows latest tea exchange cleanly with `· Tea Table:` if hovered)
    if !any_seat_hovered {
        if let Some((from, to, preview)) = &work.latest_social_exchange {
            let lantern_hit = Rect::from_center_size(center, Vec2::splat(20.0_f32));
            let lresp = ui.interact(
                lantern_hit,
                ui.id().with(("tea-table-lantern", &work.id)),
                Sense::hover(),
            );
            if lresp.hovered() && allow_tooltips {
                let _ = lresp.on_hover_text(format_tea_exchange_tooltip(view, from, to, preview));
            }
        }
    }

    if seated.is_empty() && work.invited_members.is_empty() {
        painter.text(
            pos2(center.x, rect.bottom() - 12.0_f32),
            Align2::CENTER_CENTER,
            "Quiet table · awaiting guests",
            FontId::new(10.5_f32, theme::font_italic()),
            p.muted,
        );
    } else if work.members.len() > MAX_TABLE_SEATS {
        let extra = work.members.len() - MAX_TABLE_SEATS;
        painter.text(
            pos2(rect.right() - 4.0_f32, rect.bottom() - 8.0_f32),
            Align2::RIGHT_CENTER,
            format!("+{extra} seated"),
            FontId::monospace(9.0_f32),
            p.muted,
        );
    }

    (any_seat_hovered, any_seat_clicked)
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

    // Optional right-aligned state label (shortened cleanly on narrow Work cards)
    let display_tag = match state_tag {
        Some("Claimed complete") if width < 215.0_f32 => Some("Self-claimed"),
        other => other,
    };
    let tag_color = if is_unowned_gap {
        p.ink_on(CORAL_ISSUE, bg_for_contrast)
    } else if state_tag == Some("Claimed complete") {
        p.ink_on(TEAL, bg_for_contrast)
    } else {
        p.muted
    };
    let tag_galley = display_tag.map(|tag| {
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
        Stroke::new(0.5_f32, if dark { p.hairline } else { p.border }),
        StrokeKind::Inside,
    );

    // Separate State 7 Human Acceptance (green), automated checks (teal), issues (coral),
    // and unreviewed deliveries awaiting operator review (warm amber — zero empty 0% black bar!).
    let accepted_f = (work.deliveries_accepted as f32 / total).clamp(0.0_f32, 1.0_f32);
    let checked_only = work.deliveries_verified.saturating_sub(work.deliveries_accepted);
    let checked_f = (checked_only as f32 / total).clamp(0.0_f32, 1.0_f32 - accepted_f);
    let issues_f =
        (work.deliveries_issues as f32 / total).clamp(0.0_f32, 1.0_f32 - accepted_f - checked_f);
    let accounted = work
        .deliveries_accepted
        .saturating_add(checked_only)
        .saturating_add(work.deliveries_issues);
    let awaiting_review = work.deliveries.len().saturating_sub(accounted);
    let awaiting_f = (awaiting_review as f32 / total)
        .clamp(0.0_f32, (1.0_f32 - accepted_f - checked_f - issues_f).max(0.0_f32));

    let mut x = rect.left();
    if accepted_f > 0.0_f32 {
        let w = (rect.width() * accepted_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(theme::GREEN)
                .gamma_multiply(if dark { 0.92_f32 } else { 0.88_f32 }),
        );
        x += w + 1.0_f32;
    }
    if checked_f > 0.0_f32 && x < rect.right() {
        let w = (rect.width() * checked_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(TEAL)
                .gamma_multiply(if dark { 0.90_f32 } else { 0.84_f32 }),
        );
        x += w + 1.0_f32;
    }
    if issues_f > 0.0_f32 && x < rect.right() {
        let w = (rect.width() * issues_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(CORAL_ISSUE)
                .gamma_multiply(if dark { 0.92_f32 } else { 0.88_f32 }),
        );
        x += w + 1.0_f32;
    }
    if awaiting_f > 0.0_f32 && x < rect.right() {
        let w = (rect.width() * awaiting_f).max(3.0_f32).min(rect.right() - x);
        let seg = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        painter.rect_filled(
            seg,
            CornerRadius::same(2),
            p.ink(p.amber)
                .gamma_multiply(if dark { 0.78_f32 } else { 0.72_f32 }),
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
