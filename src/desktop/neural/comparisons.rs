use super::*;
use super::geom::paint_dashed_circle;
use super::radar::{
    paint_radar_polygon_mesh, radar_dir, radar_val_radius, standard_contract, RADAR_MIN_RATIO,
    RADAR_ZERO_RATIO,
};
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError};

mod feedback;

#[derive(Clone)]
enum Basis {
    Matched(Option<String>),
    Preview { owner: String, work: String, input: String, accepted: String },
}

#[derive(Default)]
pub(super) struct Encounter {
    selection: Option<(String, Basis)>,
    pending: Option<Receiver<Result<Value, String>>>,
    result: Option<Result<Value, String>>,
    tab: usize,
}

impl Encounter {
    pub(super) fn preview(&mut self, ctx: &egui::Context, root: &Path, choice: &Value) {
        self.load(ctx, root, format!("experience:{}@1", s(choice, "invocation")), Basis::Preview {
            owner: s(choice, "actor").to_owned(), work: s(choice, "work").to_owned(), input: s(choice, "request").to_owned(),
            accepted: s(choice, "accepted_utc").to_owned(),
        });
    }

    fn load(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        decision: String,
        basis: Basis,
    ) {
        self.tab = 1;
        self.selection = Some((decision.clone(), basis.clone()));
        self.result = None;
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        let root = root.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match basis {
                Basis::Matched(matched) => data::comparison_encounter(&root, &decision, matched.as_deref()),
                Basis::Preview { owner, work, input, .. } => data::open(&root).and_then(|db| {
                    let preview = ai_personas::neural::replay_input(&db, &owner, ai_personas::neural::tools::ReplayInput {
                        decision, references: Vec::new(), reappraisal: None, own_baseline: false,
                    })?;
                    if preview["origin"]["original_input"] != input || preview["origin"]["work"] != work {
                        return Err(ai_personas::neural::failure("The input differs from the selected journal entry."));
                    }
                    Ok(preview)
                }),
            };
            let _ = sender.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, root: &Path, status: &Value) -> Option<String> {
        let (decision, basis) = self.selection.as_ref()?;
        if let Some(reader) = &self.pending {
            match reader.try_recv() {
                Ok(value) => {
                    self.result = Some(value);
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.result = Some(Err("The encounter reader stopped.".into()));
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut open = true;
        let mut inspect = None;
        let mut refresh = false;
        let preview = matches!(basis, Basis::Preview { .. });
        let heading = if preview {
            "Comparison preview"
        } else {
            "Encounter record"
        };
        let subtitle = match basis {
            Basis::Preview {
                owner, accepted, ..
            } => {
                let who = persona_label(status, owner);
                if accepted.is_empty() {
                    format!("{who}’s encounter")
                } else {
                    format!("{who}’s encounter · {accepted}")
                }
            }
            Basis::Matched(_) => match self.result.as_ref() {
                Some(Ok(report)) if !s(report, "actor").is_empty() => {
                    format!("{} · {decision}", persona_label(status, s(report, "actor")))
                }
                _ => decision.clone(),
            },
        };
        let spec = design::ModalSheetSpec::new("comparison-encounter-window", heading)
            .subtitle(&subtitle)
            .default_size(egui::vec2(660.0_f32, 480.0_f32))
            .min_size(egui::vec2(240.0_f32, 160.0_f32));
        design::modal_sheet(ctx, &mut open, spec, |ui| {
            let Some(result) = &self.result else {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Loading encounter…",
                    "Reading the recorded situation and linked responses.",
                    |_| {},
                );
                return;
            };
            let p = theme::palette(ui);
            let report = match result {
                Ok(report) => report,
                Err(error) => {
                    ui.label(design::semibold("Encounter unavailable", 14.5_f32).color(p.text));
                    ui.add_space(4.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(error).color(ui.visuals().error_fg_color),
                        )
                        .wrap(),
                    );
                    ui.add_space(6.0_f32);
                    refresh = ui
                        .button("Try again")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked();
                    return;
                }
            };
            if matches!(basis, Basis::Preview { .. }) {
                egui::ScrollArea::vertical()
                    .id_salt(("preview", decision))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                "Default input for a new comparison of this decision. No model is called and no command is run.",
                            )
                            .wrap(),
                        );
                        let count = report["available_resources"].as_array().map_or(0, Vec::len);
                        let carried = report["resources"].as_array().map_or(0, Vec::len);
                        let meta_resp = ui.label(
                            RichText::new(format!(
                                "Recorded appraisal · {} carried from the pause · {} in the selection index",
                                counted(carried as u64, "resource view", "resource views"),
                                counted(count as u64, "view", "views"),
                            ))
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                        );
                        if let Some(proj) = replay_projection_of(report) {
                            meta_resp.on_hover_text(format!("Replay projection v{proj}"));
                        }
                        ui.add_space(6.0_f32);
                        design::divider_h(ui);
                        ui.add_space(6.0_f32);
                        feedback::show(ui, status, &report["situation"]);
                        egui::CollapsingHeader::new("Brief, exchanges and other inputs")
                            .id_salt(decision)
                            .default_open(report["situation"].get("edition_feedback").is_none())
                            .show(ui, |ui| before_choice(ui, status, report, None, &mut inspect));
                        ui.collapsing("Input provenance", |ui| {
                            let provenance = if let Some(v) = replay_projection_of(report) {
                                format!("Replay projection v{v} · {decision}")
                            } else {
                                decision.clone()
                            };
                            ui.label(
                                RichText::new(provenance)
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                            if count > 0 {
                                ui.label(
                                    design::semibold(
                                        "Recorded views available for explicit selection",
                                        13.5_f32,
                                    )
                                    .color(p.text),
                                );
                            }
                            for r in report["available_resources"].as_array().into_iter().flatten() {
                                let range = r
                                    .get("range")
                                    .map(|v| format!(" · bytes {v}"))
                                    .unwrap_or_default();
                                let origin = if r["via"] == "peer_report_to_user" {
                                    format!(
                                        "{}’s report to the user",
                                        persona_label(status, s(r, "from"))
                                    )
                                } else {
                                    s(r, "via").to_owned()
                                };
                                ui.add(
                                    egui::Label::new(format!(
                                        "{origin} · {}{range}",
                                        s(r, "reference")
                                    ))
                                    .wrap(),
                                );
                            }
                            record_link(
                                ui,
                                "Inspect original input outside preview ↗",
                                report["origin"]["original_input"].as_str(),
                                &mut inspect,
                            );
                        });
                    });
                return;
            }
            let Basis::Matched(matched) = basis else {
                return;
            };
            let count = report["feedback"].as_array().map_or(0, Vec::len);
            let tabs = [
                (0usize, "Before the choice", None),
                (1usize, "Actual response", None),
                (2usize, "Linked feedback", Some(count)),
            ];
            let tab_bar = ui
                .horizontal(|ui| {
                    design::segmented_tabs(
                        ui,
                        ("encounter-tabs", decision),
                        &mut self.tab,
                        &tabs,
                        None,
                    );
                })
                .response;
            if let Some(proj) = replay_projection_of(report) {
                tab_bar.on_hover_text(format!("Replay projection v{proj}"));
            }
            ui.add_space(6.0_f32);
            design::divider_h(ui);
            ui.add_space(6.0_f32);
            egui::ScrollArea::vertical()
                .id_salt(("encounter", decision, self.tab))
                .show(ui, |ui| match self.tab {
                    0 if matched.is_some() => {
                        ui.weak(
                            "Shared input retained for this sampled comparison, not a new preview.",
                        );
                        ui.add_space(4.0_f32);
                        feedback::show(ui, status, &report["situation"]);
                        before_choice(ui, status, report, matched.as_deref(), &mut inspect);
                    }
                    0 => {
                        ui.weak("This comparison has no retained shared-input object.");
                    }
                    1 => actual_response(ui, status, report, decision, &mut inspect),
                    _ => {
                        let responses = report["feedback"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        if responses.is_empty() {
                            ui.weak(
                                "No direct response or delivery review is linked to this decision.",
                            );
                        }
                        for event in responses {
                            exchange(ui, status, event, &mut inspect);
                        }
                        ui.add_space(6.0_f32);
                        refresh = ui
                            .small_button("Refresh linked feedback")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked();
                    }
                });
        });
        if !open {
            self.selection = None;
            self.pending = None;
            self.result = None;
        } else if refresh {
            let tab = self.tab;
            self.load(ctx, root, decision.clone(), basis.clone());
            self.tab = tab;
        }
        inspect
    }
}

fn record_link(ui: &mut Ui, label: &str, reference: Option<&str>, inspect: &mut Option<String>) {
    if let Some(reference) = reference {
        if ui.small_button(label).clicked() {
            *inspect = Some(reference.to_owned());
        }
    }
}

fn participant_label<'a>(status: &'a Value, id: &'a str) -> &'a str {
    if id == "*" {
        "Room broadcast"
    } else {
        persona_label(status, id)
    }
}

const REVERSAL: Color32 = Color32::from_rgb(228, 114, 157);

fn palette_is_dark(p: theme::Palette) -> bool {
    p.panel.r() < 128
}

fn compass_dial_bg(p: theme::Palette) -> Color32 {
    p.field
        .lerp_to_gamma(p.plinth, if palette_is_dark(p) { 0.70_f32 } else { 0.35_f32 })
}

fn compass_bench_fill(p: theme::Palette) -> Color32 {
    p.panel
        .lerp_to_gamma(p.header, if palette_is_dark(p) { 0.30_f32 } else { 0.24_f32 })
}

fn compass_axis_abbr(id: &str) -> &str {
    match id {
        "exploration" => "Expl",
        "initiative" => "Init",
        "persistence" => "Pers",
        "verification" => "Verif",
        "clarification" => "Clar",
        "challenge" => "Chal",
        "collaboration" => "Coll",
        "warmth" => "Warm",
        "assertiveness" => "Asst",
        "detail" => "Det",
        "revision" => "Rev",
        "integration" => "Intg",
        other => other,
    }
}

fn replay_projection_of(value: &Value) -> Option<u64> {
    value["replay_projection"]
        .as_u64()
        .or_else(|| value["origin"]["replay_projection"].as_u64())
}

#[derive(Clone, Copy)]
struct AxisShift<'a> {
    axis: &'a str,
    from: f64,
    to: f64,
    delta: f64,
}

impl AxisShift<'_> {
    fn reversed(&self) -> bool {
        self.from * self.to < 0.0_f64
    }
}

/// Paint a crisp `16.0 × 8.0_f32` inline zero-crossing trajectory icon
/// (faint track + center vertical `0` tick + hollow start + solid end + crossing stroke).
fn paint_reversal_trajectory(
    painter: &egui::Painter,
    origin: egui::Pos2,
    shift: &AxisShift<'_>,
    ink: Color32,
    pill_fill: Color32,
    p: theme::Palette,
) {
    let dark = palette_is_dark(p);
    let start_x = origin.x;
    let cy = origin.y;
    let x0 = start_x + 1.0_f32;
    let x1 = start_x + 15.0_f32;
    let mid_x = start_x + 8.0_f32;
    painter.line_segment(
        [egui::pos2(x0, cy), egui::pos2(x1, cy)],
        Stroke::new(1.0_f32, ink.gamma_multiply(0.28_f32)),
    );
    painter.line_segment(
        [
            egui::pos2(mid_x, cy - 4.0_f32),
            egui::pos2(mid_x, cy + 4.0_f32),
        ],
        Stroke::new(
            1.0_f32,
            p.muted.gamma_multiply(if dark { 0.80_f32 } else { 0.85_f32 }),
        ),
    );
    let map_x = |v: f64| -> f32 {
        let norm = ((v as f32).clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
        (start_x + 2.0_f32) + norm * 12.0_f32
    };
    let raw_from = map_x(shift.from);
    let raw_to = map_x(shift.to);
    let from_x = if shift.from < 0.0_f64 {
        raw_from.min(mid_x - 2.4_f32)
    } else {
        raw_from.max(mid_x + 2.4_f32)
    };
    let to_x = if shift.to < 0.0_f64 {
        raw_to.min(mid_x - 2.4_f32)
    } else {
        raw_to.max(mid_x + 2.4_f32)
    };
    painter.line_segment(
        [egui::pos2(from_x, cy), egui::pos2(to_x, cy)],
        Stroke::new(1.5_f32, ink),
    );
    painter.circle_filled(egui::pos2(from_x, cy), 2.1_f32, pill_fill);
    painter.circle_stroke(
        egui::pos2(from_x, cy),
        2.1_f32,
        Stroke::new(1.1_f32, ink),
    );
    painter.circle_filled(egui::pos2(to_x, cy), 2.3_f32, ink);
}

/// Atomic self-measured delta / polarity-reversal pill so `horizontal_wrapped`
/// wraps intact single-line pills instead of collapsing them vertically on narrow panes.
fn axis_shift_pill(ui: &mut Ui, shift: &AxisShift<'_>, meaning: Option<&str>, p: theme::Palette) {
    let dark = palette_is_dark(p);
    let reversed = shift.reversed();
    let base = if reversed {
        REVERSAL
    } else if shift.delta >= 0.0_f64 {
        TEAL
    } else {
        theme::ACCENT
    };
    let tint = p.ink(base);
    let fill = if reversed {
        // Opaque recessed rose fill avoids double-alpha muddying inside the spotlight strip
        // and keeps WCAG AA contrast (>= 5.4:1) in both Dark and Light modes.
        p.field
            .lerp_to_gamma(tint, if dark { 0.14_f32 } else { 0.08_f32 })
    } else {
        tint.gamma_multiply(0.10_f32)
    };
    let ink = p.ink_on(base, fill);
    let stroke_color = tint.gamma_multiply(if reversed { 0.55_f32 } else { 0.30_f32 });
    let stroke_width = if reversed { 1.0_f32 } else { 0.75_f32 };
    let name = title(shift.axis);
    let text = if reversed {
        format!("{name} {:+.2} → {:+.2} ↔", shift.from, shift.to)
    } else {
        format!(
            "{name} {:+.2} → {:+.2} ({:+.2})",
            shift.from, shift.to, shift.delta
        )
    };
    let label = if reversed {
        design::semibold(text, theme::SMALL_TEXT).color(ink)
    } else {
        design::medium(text, theme::SMALL_TEXT).color(ink)
    };
    let mut tip = if reversed {
        format!(
            "Polarity reversal · {name}\n{:+.3} → {:+.3} (Δ {:+.3})",
            shift.from, shift.to, shift.delta
        )
    } else {
        format!(
            "{name}\n{:+.3} → {:+.3} (Δ {:+.3})",
            shift.from, shift.to, shift.delta
        )
    };
    if let Some(meaning) = meaning {
        tip.push_str("\n\n");
        tip.push_str(meaning);
    }
    let icon_reserve = if reversed { 20.0_f32 } else { 0.0_f32 };
    let pad = egui::vec2(7.0_f32, 2.5_f32);
    let max_pill_w = ui.max_rect().width().max(40.0_f32);
    let max_text_w = (max_pill_w - pad.x * 2.0_f32 - icon_reserve).max(24.0_f32);
    let galley = egui::WidgetText::from(label).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::TextStyle::Small,
    );
    let size = egui::vec2(
        (galley.size().x.ceil() + pad.x * 2.0_f32 + icon_reserve).min(max_pill_w),
        galley.size().y.ceil().max(12.0_f32) + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            6,
            fill,
            Stroke::new(stroke_width, stroke_color),
            egui::StrokeKind::Inside,
        );
        if reversed {
            paint_reversal_trajectory(
                painter,
                egui::pos2(rect.left() + pad.x, rect.center().y),
                shift,
                ink,
                fill,
                p,
            );
        }
        let text_pos = egui::pos2(
            rect.left() + pad.x + icon_reserve,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        painter.galley(text_pos, galley, ink);
    }
    resp.on_hover_text(tip);
}

struct ComparisonCompass<'a> {
    contract: &'a FeatureContract,
    left_label: &'a str,
    left_color: Color32,
    left_values: &'a serde_json::Map<String, Value>,
    right_label: &'a str,
    right_color: Color32,
    right_values: &'a serde_json::Map<String, Value>,
}

struct CompassFrame {
    well: egui::Rect,
    center: egui::Pos2,
    radius: f32,
    hovered: Option<usize>,
    p: theme::Palette,
}

#[derive(Clone, Copy)]
struct SpokeGeometry {
    left_val: Option<f64>,
    right_val: Option<f64>,
    pt_left: Option<egui::Pos2>,
    pt_right: Option<egui::Pos2>,
    cos_a: f32,
    sin_a: f32,
}

impl SpokeGeometry {
    fn reversed(self) -> bool {
        match (self.left_val, self.right_val) {
            (Some(l), Some(r)) => l * r < 0.0_f64 && (r - l).abs() > 1e-9_f64,
            _ => false,
        }
    }
}

fn anchored_label_pos(
    anchor: egui::Pos2,
    size: egui::Vec2,
    cos_a: f32,
    sin_a: f32,
    bounds: egui::Rect,
) -> egui::Pos2 {
    let x = if cos_a.abs() < 0.2_f32 {
        anchor.x - size.x * 0.5_f32
    } else if cos_a > 0.0_f32 {
        anchor.x
    } else {
        anchor.x - size.x
    };
    let y = if cos_a.abs() < 0.2_f32 {
        if sin_a < 0.0_f32 {
            anchor.y - size.y
        } else {
            anchor.y
        }
    } else if sin_a < -0.75_f32 {
        anchor.y - size.y
    } else if sin_a > 0.75_f32 {
        anchor.y
    } else {
        anchor.y - size.y * 0.5_f32
    };
    egui::pos2(
        x.clamp(bounds.left(), (bounds.right() - size.x).max(bounds.left())),
        y.clamp(bounds.top(), (bounds.bottom() - size.y).max(bounds.top())),
    )
}

fn paint_compass_well_and_grid(painter: &egui::Painter, frame: &CompassFrame, spokes: usize) {
    let p = frame.p;
    let dark = palette_is_dark(p);
    let center = frame.center;
    let radius = frame.radius;

    // Recessed Observatory Well
    painter.rect(
        frame.well,
        9,
        p.field,
        Stroke::new(0.85_f32, p.border),
        egui::StrokeKind::Inside,
    );
    let dial_bg = compass_dial_bg(p);
    painter.circle_filled(center, radius, dial_bg);
    painter.circle_filled(
        center,
        radius * RADAR_ZERO_RATIO,
        p.muted.gamma_multiply(if dark { 0.03_f32 } else { 0.035_f32 }),
    );

    // 5 calibrated concentric rings: -1.0, -0.5, dashed 0.0 equilibrium meridian, +0.5, +1.0 rim
    let inner_floor = Stroke::new(
        0.65_f32,
        p.border.gamma_multiply(if dark { 0.58_f32 } else { 0.68_f32 }),
    );
    let mid_ring = Stroke::new(
        0.55_f32,
        p.border.gamma_multiply(if dark { 0.42_f32 } else { 0.52_f32 }),
    );
    painter.circle_stroke(center, radius * RADAR_MIN_RATIO, inner_floor);
    painter.circle_stroke(center, radius * 0.355_f32, mid_ring);
    let zero_stroke = Stroke::new(
        if dark { 1.0_f32 } else { 1.1_f32 },
        p.muted.gamma_multiply(if dark { 0.58_f32 } else { 0.72_f32 }),
    );
    paint_dashed_circle(painter, center, radius * RADAR_ZERO_RATIO, zero_stroke, 24);
    painter.circle_stroke(center, radius * 0.785_f32, mid_ring);
    let rim_color = if dark {
        p.border.lerp_to_gamma(p.muted, 0.22_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.42_f32)
    };
    painter.circle_stroke(center, radius, Stroke::new(1.0_f32, rim_color));

    // 36 vernier graduation ticks around the calibrated +1.0 rim (12 major + 24 minor)
    let major_tick = Stroke::new(
        0.9_f32,
        p.muted.gamma_multiply(if dark { 0.62_f32 } else { 0.68_f32 }),
    );
    let minor_tick = Stroke::new(
        0.65_f32,
        p.border
            .lerp_to_gamma(p.muted, 0.28_f32)
            .gamma_multiply(if dark { 0.78_f32 } else { 0.82_f32 }),
    );
    for tick in 0..36usize {
        let angle =
            std::f32::consts::TAU * tick as f32 / 36.0_f32 - std::f32::consts::FRAC_PI_2;
        let dir = egui::vec2(angle.cos(), angle.sin());
        if tick % 3 == 0 {
            painter.line_segment(
                [
                    center + dir * (radius - 2.5_f32),
                    center + dir * (radius + 1.4_f32),
                ],
                major_tick,
            );
        } else {
            painter.line_segment(
                [center + dir * (radius - 2.1_f32), center + dir * radius],
                minor_tick,
            );
        }
    }

    // 12 radial spokes from inner -1.0 floor to +1.0 calibrated rim
    let spoke_stroke = if dark {
        Stroke::new(0.6_f32, p.border.gamma_multiply(0.58_f32))
    } else {
        Stroke::new(0.7_f32, p.muted.gamma_multiply(0.30_f32))
    };
    for i in 0..spokes {
        let dir = radar_dir(i, spokes);
        painter.line_segment(
            [
                center + dir * (radius * RADAR_MIN_RATIO),
                center + dir * radius,
            ],
            spoke_stroke,
        );
    }
    painter.circle_filled(
        center,
        1.2_f32,
        p.muted.gamma_multiply(if dark { 0.48_f32 } else { 0.55_f32 }),
    );
}

fn paint_compass_polygons(
    painter: &egui::Painter,
    frame: &CompassFrame,
    spokes: &[SpokeGeometry],
    left_ink: Color32,
    right_ink: Color32,
) {
    let n = spokes.len();
    if n < 3 {
        return;
    }
    let dark = palette_is_dark(frame.p);
    let center = frame.center;

    // Subtle hovered-spoke highlight ray behind polygons
    if let Some(hi) = frame.hovered {
        if let Some(sp) = spokes.get(hi) {
            let dir = egui::vec2(sp.cos_a, sp.sin_a);
            let hi_col = if sp.reversed() {
                frame.p.ink(REVERSAL)
            } else {
                right_ink
            };
            painter.line_segment(
                [
                    center + dir * (frame.radius * RADAR_MIN_RATIO),
                    center + dir * frame.radius,
                ],
                Stroke::new(
                    2.0_f32,
                    hi_col.gamma_multiply(if dark { 0.45_f32 } else { 0.35_f32 }),
                ),
            );
        }
    }

    // Before polygon: translucent fill (0.07) + dashed contour over present axes only
    let left_fill = left_ink.gamma_multiply(0.07_f32);
    paint_radar_polygon_mesh(
        painter,
        center,
        left_fill,
        spokes.iter().map(|sp| sp.pt_left.map(|pt| (pt, left_fill))),
    );
    let left_stroke = Stroke::new(1.5_f32, left_ink);
    for i in 0..n {
        let next = (i + 1) % n;
        if let (Some(a), Some(b)) = (spokes[i].pt_left, spokes[next].pt_left) {
            painter.extend(egui::Shape::dashed_line(&[a, b], left_stroke, 5.0_f32, 3.0_f32));
        }
    }

    // After polygon: GPU radial-gradient star mesh + outer aura + crisp solid contour over present axes only
    let rim_fill = right_ink.gamma_multiply(if dark { 0.22_f32 } else { 0.18_f32 });
    paint_radar_polygon_mesh(
        painter,
        center,
        right_ink.gamma_multiply(0.04_f32),
        spokes.iter().map(|sp| sp.pt_right.map(|pt| (pt, rim_fill))),
    );
    let aura_stroke = Stroke::new(
        3.6_f32,
        right_ink.gamma_multiply(if dark { 0.15_f32 } else { 0.08_f32 }),
    );
    let solid_stroke = Stroke::new(2.0_f32, right_ink);
    for i in 0..n {
        let next = (i + 1) % n;
        if let (Some(a), Some(b)) = (spokes[i].pt_right, spokes[next].pt_right) {
            painter.line_segment([a, b], aura_stroke);
            painter.line_segment([a, b], solid_stroke);
        }
    }

    // Vertices: hollow knock-out rings for Before, luminous solid vertices for After (present axes only)
    let dial_bg = compass_dial_bg(frame.p);
    for sp in spokes {
        if let Some(pt) = sp.pt_left {
            painter.circle_filled(pt, 2.8_f32, dial_bg);
            painter.circle_stroke(pt, 2.8_f32, Stroke::new(1.4_f32, left_ink));
        }
    }
    let bloom = right_ink.gamma_multiply(if dark { 0.20_f32 } else { 0.11_f32 });
    for sp in spokes {
        if let Some(pt) = sp.pt_right {
            painter.circle_filled(pt, 4.5_f32, bloom);
            painter.circle_filled(pt, 3.2_f32, right_ink);
        }
    }
}

fn paint_compass_shift_vectors(
    painter: &egui::Painter,
    frame: &CompassFrame,
    spokes: &[SpokeGeometry],
    left_ink: Color32,
    right_ink: Color32,
) {
    let p = frame.p;
    let dark = palette_is_dark(p);
    let dial_bg = compass_dial_bg(p);
    let rev_ink = p.ink(REVERSAL);
    let rev_halo = rev_ink.gamma_multiply(if dark { 0.20_f32 } else { 0.12_f32 });
    let major_bridge = right_ink.gamma_multiply(0.45_f32);

    // Subtle directional vector bridges for non-reversal major shifts (|delta| >= 0.15)
    for sp in spokes {
        if let (Some(lv), Some(rv), Some(pl), Some(pr)) =
            (sp.left_val, sp.right_val, sp.pt_left, sp.pt_right)
        {
            if !sp.reversed() && (rv - lv).abs() >= 0.15_f64 {
                painter.line_segment([pl, pr], Stroke::new(1.1_f32, major_bridge));
            }
        }
    }

    // Luminous Polarity Reversal Beams crossing the dashed 0.0 equilibrium meridian
    for sp in spokes {
        if !sp.reversed() {
            continue;
        }
        let (Some(lv), Some(rv), Some(pl), Some(pr)) =
            (sp.left_val, sp.right_val, sp.pt_left, sp.pt_right)
        else {
            continue;
        };
        let dir = egui::vec2(sp.cos_a, sp.sin_a);
        painter.line_segment([pl, pr], Stroke::new(5.6_f32, rev_halo));
        painter.line_segment([pl, pr], Stroke::new(2.2_f32, rev_ink));

        // Crisp zero-crossing ring right where the spoke intersects the 0.0 dashed circle
        let zero_pt = frame.center + dir * (frame.radius * RADAR_ZERO_RATIO);
        painter.circle_filled(zero_pt, 3.5_f32, dial_bg);
        painter.circle_stroke(zero_pt, 3.5_f32, Stroke::new(1.4_f32, rev_ink));

        // Re-stamp Before hollow origin so the reversal beam launches cleanly from the ring
        painter.circle_filled(pl, 2.8_f32, dial_bg);
        painter.circle_stroke(pl, 2.8_f32, Stroke::new(1.4_f32, left_ink));

        // Tiny directional arrowhead at pt_right pointing in the shift direction
        let shift_dir = dir * if rv >= lv { 1.0_f32 } else { -1.0_f32 };
        let perp = egui::vec2(-shift_dir.y, shift_dir.x);
        let tip = pr + shift_dir * 2.0_f32;
        let base = pr - shift_dir * 4.2_f32;
        let wing = perp * 2.8_f32;
        painter.add(egui::Shape::convex_polygon(
            vec![tip, base + wing, base - wing],
            rev_ink,
            Stroke::NONE,
        ));
    }

    // Focused hover rings on hovered spoke endpoints
    if let Some(hi) = frame.hovered {
        if let Some(sp) = spokes.get(hi) {
            let hi_col = if sp.reversed() { rev_ink } else { right_ink };
            if let Some(pl) = sp.pt_left {
                painter.circle_stroke(
                    pl,
                    4.6_f32,
                    Stroke::new(1.0_f32, left_ink.gamma_multiply(0.80_f32)),
                );
            }
            if let Some(pr) = sp.pt_right {
                painter.circle_stroke(
                    pr,
                    5.4_f32,
                    Stroke::new(1.25_f32, hi_col.gamma_multiply(0.90_f32)),
                );
            }
        }
    }
}

fn paint_compass_labels(
    ui: &Ui,
    painter: &egui::Painter,
    frame: &CompassFrame,
    contract: &FeatureContract,
    spokes: &[SpokeGeometry],
) {
    let p = frame.p;
    let dark = palette_is_dark(p);
    let rev_ink = p.ink(REVERSAL);
    let compact = frame.radius <= 52.0_f32;
    let label_pad = if compact { 4.8_f32 } else { 6.5_f32 };
    let label_size = if compact { 8.0_f32 } else { 8.6_f32 };
    let bounds = frame.well.shrink(2.5_f32);

    for (i, sp) in spokes.iter().enumerate() {
        let Some(axis) = contract.outputs.get(i) else {
            continue;
        };
        let abbr = compass_axis_abbr(axis.id.as_str());
        let is_rev = sp.reversed();
        let is_hovered = frame.hovered == Some(i);
        let font_size = if is_rev || is_hovered {
            label_size + 0.4_f32
        } else {
            label_size
        };
        let pill_style = if is_rev || is_hovered {
            let pill_fill = if is_rev {
                rev_ink.gamma_multiply(if is_hovered {
                    if dark { 0.18_f32 } else { 0.14_f32 }
                } else if dark {
                    0.14_f32
                } else {
                    0.10_f32
                })
            } else {
                p.hover
            };
            let pill_ink = if is_rev {
                p.ink_on(REVERSAL, pill_fill)
            } else {
                p.ink_on(p.text, pill_fill)
            };
            Some((pill_fill, pill_ink))
        } else {
            None
        };
        let rich = if let Some((_, pill_ink)) = pill_style {
            design::mono_bold(abbr, font_size).color(pill_ink)
        } else {
            RichText::new(abbr).monospace().size(font_size).color(p.muted)
        };
        let galley = egui::WidgetText::from(rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        let anchor = frame.center
            + egui::vec2(
                sp.cos_a * (frame.radius + label_pad),
                sp.sin_a * (frame.radius + label_pad),
            );
        let pos = anchored_label_pos(anchor, galley.size(), sp.cos_a, sp.sin_a, bounds);
        if let Some((pill_fill, pill_ink)) = pill_style {
            let pill_rect = egui::Rect::from_min_size(pos, galley.size())
                .expand2(egui::vec2(2.0_f32, 0.5_f32))
                .intersect(frame.well.shrink(1.0_f32));
            painter.rect_filled(pill_rect, 3, pill_fill);
            painter.galley(pos, galley, pill_ink);
        } else {
            painter.galley(pos, galley, p.muted);
        }
    }
}

fn compass_tooltip(
    compass: &ComparisonCompass<'_>,
    changes: &[AxisShift<'_>],
    hovered_spoke: Option<usize>,
) -> String {
    if let Some(i) = hovered_spoke {
        if let Some(axis) = compass.contract.outputs.get(i) {
            let from_opt = compass
                .left_values
                .get(&axis.id)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let to_opt = compass
                .right_values
                .get(&axis.id)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let from_s = from_opt.map_or_else(|| "—".to_owned(), |v| format!("{v:+.2}"));
            let to_s = to_opt.map_or_else(|| "—".to_owned(), |v| format!("{v:+.2}"));
            let delta_part = match (from_opt, to_opt) {
                (Some(from), Some(to)) => {
                    let delta = to - from;
                    let rev_tag = if from * to < 0.0_f64 && delta.abs() > 1e-9_f64 {
                        " · ↔ Polarity reversal"
                    } else {
                        ""
                    };
                    format!(" · Δ {delta:+.2}{rev_tag}")
                }
                _ => " · Δ — (axis omitted)".to_owned(),
            };
            let mut tip = format!(
                "{} · {} {from_s} → {} {to_s}{delta_part}",
                title(&axis.id),
                compass.left_label,
                compass.right_label,
            );
            if !axis.meaning.is_empty() {
                tip.push('\n');
                tip.push_str(&axis.meaning);
            }
            return tip;
        }
    }
    let reversals = changes.iter().filter(|s| s.reversed()).count();
    let mut tip = format!(
        "12-axis character compass (−1 center to +1 rim)\n{} vs {}",
        compass.left_label, compass.right_label
    );
    if reversals > 0 {
        tip.push_str(&format!(
            "\n↔ {}",
            counted(reversals as u64, "polarity reversal", "polarity reversals")
        ));
    }
    for shift in changes.iter().take(6) {
        let flip = if shift.reversed() { " ↔" } else { "" };
        tip.push_str(&format!(
            "\n{}: {:+.2} → {:+.2} ({:+.2}){flip}",
            title(shift.axis),
            shift.from,
            shift.to,
            shift.delta
        ));
    }
    tip
}

/// Bespoke Dual-Polygon Metamorphosis Compass with recessed observatory well,
/// 5 calibrated rings, 36 vernier ticks, hollow-ring Before polygon, GPU radial-gradient
/// After star, luminous polarity reversal beams, and interactive spoke hover/pin.
fn paint_comparison_compass(
    ui: &mut Ui,
    compass: &ComparisonCompass<'_>,
    changes: &[AxisShift<'_>],
    external_focus: Option<usize>,
    wide: bool,
    p: theme::Palette,
) -> Option<usize> {
    let (well_size, radius) = if wide {
        (176.0_f32, 58.0_f32)
    } else {
        (152.0_f32, 50.0_f32)
    };
    let (well_rect, resp) =
        ui.allocate_exact_size(egui::vec2(well_size, well_size), egui::Sense::hover());
    let center = well_rect.center();
    let n = compass.contract.outputs.len().max(1);

    let hovered_spoke = resp.hover_pos().and_then(|pointer| {
        let v = pointer - center;
        let dist = v.length();
        if (6.0_f32..=(radius + 26.0_f32)).contains(&dist) {
            let raw = (v.y.atan2(v.x) + std::f32::consts::FRAC_PI_2)
                .rem_euclid(std::f32::consts::TAU);
            Some(((raw / std::f32::consts::TAU) * n as f32).round() as usize % n)
        } else {
            None
        }
    });
    let active_spoke = hovered_spoke.or(external_focus);

    if ui.is_rect_visible(well_rect) {
        let spokes: Vec<SpokeGeometry> = compass
            .contract
            .outputs
            .iter()
            .enumerate()
            .map(|(i, axis)| {
                let dir = radar_dir(i, n);
                let left_val = compass
                    .left_values
                    .get(&axis.id)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite());
                let right_val = compass
                    .right_values
                    .get(&axis.id)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite());
                SpokeGeometry {
                    left_val,
                    right_val,
                    pt_left: left_val.map(|v| center + dir * radar_val_radius(radius, v)),
                    pt_right: right_val.map(|v| center + dir * radar_val_radius(radius, v)),
                    cos_a: dir.x,
                    sin_a: dir.y,
                }
            })
            .collect();

        let frame = CompassFrame {
            well: well_rect,
            center,
            radius,
            hovered: active_spoke,
            p,
        };
        let left_ink = p.ink(compass.left_color);
        let right_ink = p.ink(compass.right_color);
        let painter = ui.painter();
        paint_compass_well_and_grid(painter, &frame, n);
        paint_compass_polygons(painter, &frame, &spokes, left_ink, right_ink);
        paint_compass_shift_vectors(painter, &frame, &spokes, left_ink, right_ink);
        paint_compass_labels(ui, painter, &frame, compass.contract, &spokes);
    }

    let tip = compass_tooltip(compass, changes, active_spoke);
    resp.on_hover_text(tip);
    hovered_spoke
}

/// Compact single-row Top Polarity-Reversal / Behavioral Delta Strip rendered inside the
/// `ComparisonCompass` bench (`0px` added vertical height above `y=855`), synchronized with
/// compass spoke spotlighting on hover or click.
#[allow(clippy::too_many_arguments)]
fn paint_top_delta_strip(
    ui: &mut Ui,
    changes: &[AxisShift<'_>],
    contract: &FeatureContract,
    left_label: &str,
    right_label: &str,
    compass_hovered: Option<usize>,
    pinned_axis: &mut Option<usize>,
    p: theme::Palette,
) -> Option<usize> {
    if changes.is_empty() {
        return None;
    }
    // Rank reversals first, then largest |delta|
    let mut ranked: Vec<AxisShift<'_>> = changes.to_vec();
    ranked.sort_by(|a, b| {
        b.reversed()
            .cmp(&a.reversed())
            .then_with(|| b.delta.abs().total_cmp(&a.delta.abs()))
            .then_with(|| a.axis.cmp(b.axis))
    });
    let avail_w = ui.available_width().max(120.0_f32);
    let max_items = if avail_w >= 390.0_f32 {
        3
    } else if avail_w >= 250.0_f32 {
        2
    } else {
        1
    };
    let top_n = ranked.len().min(max_items);
    let top = &ranked[..top_n];

    let strip_h = 34.0_f32;
    let (strip_rect, _) =
        ui.allocate_exact_size(egui::vec2(avail_w, strip_h), egui::Sense::hover());
    let dark = palette_is_dark(p);
    let gap = 6.0_f32;
    let cell_w = ((avail_w - gap * (top_n.saturating_sub(1) as f32)) / top_n as f32).max(70.0_f32);

    let mut hovered_idx: Option<usize> = None;
    let mut cell_states: Vec<(egui::Rect, Option<usize>, bool)> = Vec::with_capacity(top_n);
    for (i, shift) in top.iter().enumerate() {
        let x0 = strip_rect.left() + i as f32 * (cell_w + gap);
        let cell_rect = egui::Rect::from_min_size(
            egui::pos2(x0, strip_rect.top()),
            egui::vec2(cell_w, strip_h),
        );
        let axis_idx = contract.outputs.iter().position(|o| o.id == shift.axis);
        let meaning = axis_idx
            .and_then(|idx| contract.outputs.get(idx))
            .map(|o| o.meaning.as_str())
            .unwrap_or("");
        let mut tip = format!(
            "#{} {} · {} {:+.3} → {} {:+.3} (Δ {:+.3}){}",
            i + 1,
            title(shift.axis),
            left_label,
            shift.from,
            right_label,
            shift.to,
            shift.delta,
            if shift.reversed() {
                "\n↔ Polarity reversal across neutral zero"
            } else {
                ""
            }
        );
        if !meaning.is_empty() {
            tip.push_str("\n\n");
            tip.push_str(meaning);
        }
        tip.push_str("\nClick to pin or clear spotlight on the compass");
        let resp = ui
            .interact(cell_rect, ui.id().with(("cmp-top-delta", i, shift.axis)), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip);
        let is_hov = resp.hovered();
        if is_hov {
            hovered_idx = axis_idx;
        }
        if resp.clicked() {
            if *pinned_axis == axis_idx {
                *pinned_axis = None;
            } else {
                *pinned_axis = axis_idx;
            }
        }
        cell_states.push((cell_rect, axis_idx, is_hov));
    }

    if !ui.is_rect_visible(strip_rect) {
        return hovered_idx;
    }

    let painter = ui.painter_at(strip_rect);
    let active_idx = hovered_idx.or(compass_hovered).or(*pinned_axis);
    for (i, shift) in top.iter().enumerate() {
        let (cr, axis_idx, is_hov) = cell_states[i];
        let is_pinned = axis_idx.is_some() && *pinned_axis == axis_idx;
        let is_active = axis_idx.is_some() && active_idx == axis_idx;
        let reversed = shift.reversed();
        let base_col = if reversed {
            REVERSAL
        } else if shift.delta >= 0.0_f64 {
            TEAL
        } else {
            theme::ACCENT
        };
        let tint = p.ink(base_col);
        let fill = if is_active || is_hov {
            p.panel
                .lerp_to_gamma(tint, if dark { 0.16_f32 } else { 0.11_f32 })
        } else {
            p.panel
        };
        let ink = p.ink_on(base_col, fill);
        let title_col = if reversed || is_active {
            ink
        } else {
            p.ink_on(p.text, fill)
        };
        let border = if is_pinned || is_active {
            Stroke::new(1.1_f32, tint.gamma_multiply(0.78_f32))
        } else {
            Stroke::new(
                0.85_f32,
                if reversed {
                    tint.gamma_multiply(0.42_f32)
                } else {
                    p.border
                },
            )
        };
        painter.rect(cr, 6, fill, border, egui::StrokeKind::Inside);

        // Top-row: rank + axis abbr (left) & signed delta (right)
        let top_y = cr.top() + 10.5_f32;
        let title_txt = if reversed {
            format!("#{} ↔ {}", i + 1, compass_axis_abbr(shift.axis))
        } else {
            format!("#{} {}", i + 1, compass_axis_abbr(shift.axis))
        };
        painter.text(
            egui::pos2(cr.left() + 7.0_f32, top_y),
            egui::Align2::LEFT_CENTER,
            title_txt,
            FontId::monospace(9.6_f32),
            title_col,
        );
        painter.text(
            egui::pos2(cr.right() - 7.0_f32, top_y),
            egui::Align2::RIGHT_CENTER,
            format!("{:+.2}", shift.delta),
            FontId::monospace(9.8_f32),
            ink,
        );

        // Bottom-row: painted -1 .. 0 .. +1 trajectory micro-gauge
        let track_y = cr.bottom() - 8.5_f32;
        let x0 = cr.left() + 8.0_f32;
        let x1 = cr.right() - 8.0_f32;
        let mid_x = (x0 + x1) * 0.5_f32;
        let map_x = |v: f64| -> f32 {
            let norm = ((v as f32).clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
            x0 + (x1 - x0) * norm
        };
        let fx = map_x(shift.from);
        let tx = map_x(shift.to);
        painter.line_segment(
            [egui::pos2(x0, track_y), egui::pos2(x1, track_y)],
            Stroke::new(1.1_f32, p.border),
        );
        painter.line_segment(
            [
                egui::pos2(mid_x, track_y - 3.5_f32),
                egui::pos2(mid_x, track_y + 3.5_f32),
            ],
            Stroke::new(0.9_f32, p.muted.gamma_multiply(0.75_f32)),
        );
        painter.line_segment(
            [egui::pos2(fx, track_y), egui::pos2(tx, track_y)],
            Stroke::new(2.0_f32, ink),
        );
        painter.circle_filled(egui::pos2(fx, track_y), 2.2_f32, fill);
        painter.circle_stroke(egui::pos2(fx, track_y), 2.2_f32, Stroke::new(1.1_f32, ink));
        painter.circle_filled(egui::pos2(tx, track_y), 2.6_f32, ink);
    }

    hovered_idx
}

/// Atomic inline legend entry mirroring the compass polygon encoding
/// (dashed + hollow ring for Before, solid + luminous dot for After).
fn compass_legend_chip(
    ui: &mut Ui,
    text: &str,
    color: Color32,
    dashed_hollow: bool,
    p: theme::Palette,
) {
    let ink = p.ink(color);
    let dark = palette_is_dark(p);
    let label = RichText::new(text).size(theme::SMALL_TEXT).color(ink);
    let swatch_w = 20.0_f32;
    let max_w = ui.max_rect().width().max(48.0_f32);
    let galley = egui::WidgetText::from(label).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (max_w - swatch_w - 4.0_f32).max(20.0_f32),
        egui::TextStyle::Small,
    );
    let size = egui::vec2(
        (swatch_w + 4.0_f32 + galley.size().x.ceil()).min(max_w),
        galley.size().y.ceil().max(14.0_f32),
    );
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let cy = rect.center().y;
        let x0 = rect.left() + 1.0_f32;
        let x1 = rect.left() + swatch_w - 1.0_f32;
        let mid_x = (x0 + x1) * 0.5_f32;
        if dashed_hollow {
            painter.line_segment(
                [egui::pos2(x0, cy), egui::pos2(mid_x - 3.2_f32, cy)],
                Stroke::new(1.4_f32, ink),
            );
            painter.line_segment(
                [egui::pos2(mid_x + 3.2_f32, cy), egui::pos2(x1, cy)],
                Stroke::new(1.4_f32, ink),
            );
            painter.circle_filled(egui::pos2(mid_x, cy), 2.7_f32, compass_bench_fill(p));
            painter.circle_stroke(egui::pos2(mid_x, cy), 2.7_f32, Stroke::new(1.3_f32, ink));
        } else {
            painter.line_segment(
                [egui::pos2(x0, cy), egui::pos2(x1, cy)],
                Stroke::new(1.8_f32, ink),
            );
            painter.circle_filled(
                egui::pos2(mid_x, cy),
                4.2_f32,
                ink.gamma_multiply(if dark { 0.22_f32 } else { 0.12_f32 }),
            );
            painter.circle_filled(egui::pos2(mid_x, cy), 2.9_f32, ink);
        }
        painter.galley(
            egui::pos2(
                rect.left() + swatch_w + 4.0_f32,
                cy - galley.size().y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
}

fn top_arm_inclinations<'a>(arm: &'a Value, limit: usize) -> Vec<(&'a str, f64)> {
    let Some(outputs) = arm["outputs"].as_object() else {
        return Vec::new();
    };
    let mut axes: Vec<(&'a str, f64)> = outputs
        .iter()
        .filter_map(|(axis, v)| {
            let val = v.as_f64()?;
            val.is_finite().then_some((axis.as_str(), val))
        })
        .collect();
    axes.sort_by(|a, b| {
        b.1.abs()
            .total_cmp(&a.1.abs())
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.0.cmp(b.0))
    });
    let notable: Vec<(&'a str, f64)> = axes
        .iter()
        .copied()
        .filter(|(_, v)| v.abs() >= 0.08_f64)
        .take(limit)
        .collect();
    if notable.len() >= 2 {
        notable
    } else {
        axes.into_iter().take(limit.min(2)).collect()
    }
}

fn arm_inclination_chip(
    ui: &mut Ui,
    axis: &str,
    value: f64,
    reversed: bool,
    base_color: Color32,
    meaning: Option<&str>,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let (ink, fill, stroke_col, text) = if reversed {
        let rev_tint = p.ink(REVERSAL);
        let fill = p
            .field
            .lerp_to_gamma(rev_tint, if dark { 0.14_f32 } else { 0.08_f32 });
        let ink = p.ink_on(REVERSAL, fill);
        (
            ink,
            fill,
            rev_tint.gamma_multiply(0.50_f32),
            format!("{} {:+.2} ↔", compass_axis_abbr(axis), value),
        )
    } else if value >= 0.0_f64 {
        let tint = p.ink(base_color);
        let fill = p
            .field
            .lerp_to_gamma(tint, if dark { 0.12_f32 } else { 0.07_f32 });
        let ink = p.ink_on(base_color, fill);
        (
            ink,
            fill,
            tint.gamma_multiply(0.32_f32),
            format!("{} {:+.2}", compass_axis_abbr(axis), value),
        )
    } else {
        let fill = p.panel.lerp_to_gamma(p.field, 0.55_f32);
        let ink = p.ink_on(p.muted, fill);
        (
            ink,
            fill,
            p.border,
            format!("{} {:+.2}", compass_axis_abbr(axis), value),
        )
    };
    let label = RichText::new(text).monospace().size(11.0_f32).color(ink);
    let pad = egui::vec2(5.5_f32, 2.0_f32);
    let max_w = ui.max_rect().width().max(40.0_f32);
    let galley = egui::WidgetText::from(label).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (max_w - pad.x * 2.0_f32).max(20.0_f32),
        egui::TextStyle::Small,
    );
    let size = egui::vec2(
        (galley.size().x.ceil() + pad.x * 2.0_f32).min(max_w),
        galley.size().y.ceil() + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            5,
            fill,
            Stroke::new(if reversed { 0.85_f32 } else { 0.75_f32 }, stroke_col),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                rect.left() + pad.x,
                rect.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            ink,
        );
    }
    let mut tip = format!(
        "{}: {:+.3}{}",
        title(axis),
        value,
        if reversed {
            " · ↔ Polarity reversal"
        } else {
            ""
        }
    );
    if let Some(meaning) = meaning {
        tip.push_str("\n\n");
        tip.push_str(meaning);
    }
    resp.on_hover_text(tip);
}

fn paint_causal_connector(ui: &mut Ui, tint: Color32) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(24.0_f32), 10.0_f32),
        egui::Sense::hover(),
    );
    if !ui.is_rect_visible(rect) {
        return;
    }
    let dark = palette_is_dark(theme::palette(ui));
    let color = tint.gamma_multiply(if dark { 0.55_f32 } else { 0.45_f32 });
    let x = rect.left() + 10.0_f32;
    let top = rect.top();
    let bot = rect.bottom() - 1.0_f32;
    let painter = ui.painter();
    painter.line_segment(
        [egui::pos2(x, top), egui::pos2(x, bot)],
        Stroke::new(1.1_f32, color),
    );
    painter.line_segment(
        [egui::pos2(x - 2.5_f32, bot - 2.5_f32), egui::pos2(x, bot)],
        Stroke::new(1.1_f32, color),
    );
    painter.line_segment(
        [egui::pos2(x + 2.5_f32, bot - 2.5_f32), egui::pos2(x, bot)],
        Stroke::new(1.1_f32, color),
    );
}

fn paint_hairline(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0_f32), 1.0_f32),
        egui::Sense::hover(),
    );
    if ui.is_rect_visible(rect) {
        let y = rect.center().y;
        ui.painter().line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            Stroke::new(0.75_f32, color),
        );
    }
}

struct AdoptionRecord {
    epoch: u64,
    model: Option<String>,
    candidate: Option<String>,
    reason: Option<String>,
}

enum ProposalAdoption {
    Adopted { epoch: u64, reason: Option<String> },
    NotAdopted,
    Unknown,
}

impl ProposalAdoption {
    fn epoch(&self) -> Option<u64> {
        match self {
            Self::Adopted { epoch, .. } => Some(*epoch),
            Self::NotAdopted | Self::Unknown => None,
        }
    }
}

fn normalized_digest(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let digest = trimmed.strip_prefix("object:").unwrap_or(trimmed).trim();
    (!digest.is_empty()).then_some(digest)
}

fn collect_adoptions(events: &[Value], persona: &str) -> Vec<AdoptionRecord> {
    events
        .iter()
        .filter(|e| e["kind"] == "model_changed" && e["actor"] == persona)
        .enumerate()
        .filter_map(|(idx, e)| {
            let body = &e["body"];
            if body["choice"]["kind"].as_str() == Some("rollback") {
                return None;
            }
            let epoch = body["epoch"].as_u64().unwrap_or((idx + 1) as u64);
            let model = body["model"]
                .as_str()
                .and_then(normalized_digest)
                .map(str::to_owned);
            let candidate = body["choice"]["candidate"]
                .as_str()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            let reason = body["choice"]["reason"]
                .as_str()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_owned);
            Some(AdoptionRecord {
                epoch,
                model,
                candidate,
                reason,
            })
        })
        .collect()
}

fn proposal_adoption(
    adoptions: &[AdoptionRecord],
    candidate_ref: Option<&str>,
    candidate_model: Option<&str>,
) -> ProposalAdoption {
    let cand_ref = candidate_ref.map(str::trim).filter(|c| !c.is_empty());
    let cand_model = candidate_model.and_then(normalized_digest);
    let matched = cand_ref
        .and_then(|cand| {
            adoptions
                .iter()
                .find(|a| a.candidate.as_deref() == Some(cand))
        })
        .or_else(|| {
            cand_model.and_then(|digest| {
                adoptions
                    .iter()
                    .find(|a| a.model.as_deref() == Some(digest))
            })
        });
    if let Some(hit) = matched {
        ProposalAdoption::Adopted {
            epoch: hit.epoch,
            reason: hit.reason.clone(),
        }
    } else if cand_model.is_some() {
        ProposalAdoption::NotAdopted
    } else {
        ProposalAdoption::Unknown
    }
}

/// Atomic self-measured adoption outcome pill for proposal comparison cards.
fn adoption_badge(ui: &mut Ui, outcome: &ProposalAdoption, p: theme::Palette) {
    let (text, base, strong, tip) = match outcome {
        ProposalAdoption::Adopted { epoch, reason } => {
            let mut tip = format!("This proposed candidate was adopted as Epoch {epoch}.");
            if let Some(reason) = reason {
                tip.push_str("\n\nAdoption reason: ");
                tip.push_str(reason);
            }
            (
                format!("Adopted · Epoch {epoch}"),
                character::ADOPTION_ANTIQUE_BRASS,
                true,
                tip,
            )
        }
        ProposalAdoption::NotAdopted => (
            "Not adopted".to_owned(),
            p.muted,
            false,
            "This proposed candidate has not been adopted into an active epoch.".to_owned(),
        ),
        ProposalAdoption::Unknown => return,
    };
    let tint = p.ink(base);
    let fill = tint.gamma_multiply(if strong { 0.14_f32 } else { 0.10_f32 });
    let ink = p.ink_on(base, fill);
    let stroke_color = tint.gamma_multiply(if strong { 0.45_f32 } else { 0.28_f32 });
    let stroke_width = if strong { 0.9_f32 } else { 0.75_f32 };
    let label = if strong {
        design::semibold(text, theme::SMALL_TEXT).color(ink)
    } else {
        design::medium(text, theme::SMALL_TEXT).color(ink)
    };
    let pad = egui::vec2(6.0_f32, 2.0_f32);
    let max_pill_w = ui.max_rect().width().max(40.0_f32);
    let max_text_w = (max_pill_w - pad.x * 2.0_f32).max(24.0_f32);
    let galley = egui::WidgetText::from(label).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::TextStyle::Small,
    );
    let size = egui::vec2(
        (galley.size().x.ceil() + pad.x * 2.0_f32).min(max_pill_w),
        galley.size().y.ceil() + pad.y * 2.0_f32,
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            6,
            fill,
            Stroke::new(stroke_width, stroke_color),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.left() + pad.x,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        ui.painter().galley(text_pos, galley, ink);
    }
    resp.on_hover_text(tip);
}

fn word_excerpt(text: &str, max: usize) -> (String, bool) {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return (trimmed.to_owned(), false);
    }
    let end = trimmed
        .char_indices()
        .nth(max)
        .map_or(trimmed.len(), |(idx, _)| idx);
    let prefix = &trimmed[..end];
    let boundary = prefix
        .rfind(char::is_whitespace)
        .filter(|&pos| prefix[..pos].chars().count() >= max / 2)
        .unwrap_or(end);
    let mut out = prefix[..boundary].trim_end().to_owned();
    out.push('…');
    (out, true)
}

fn arm_meta(
    arm: &Value,
    adopted_epoch: Option<u64>,
    blind_slot: Option<usize>,
    p: theme::Palette,
) -> (String, String, Color32) {
    if let Some(slot) = blind_slot {
        let letter = (b'A' + (slot % 26) as u8) as char;
        let color = match slot {
            0 => theme::ACCENT,
            1 => PURPLE,
            _ => TEAL,
        };
        let label = format!("Arm {letter} (blind)");
        let short = format!("Arm {letter}");
        return (label, short, color);
    }
    match arm["arm"].as_str() {
        Some("active") => {
            if adopted_epoch.is_some() {
                (
                    "Prior active".to_owned(),
                    "Prior active".to_owned(),
                    theme::ACCENT,
                )
            } else {
                (
                    "Active inclinations".to_owned(),
                    "Active".to_owned(),
                    theme::ACCENT,
                )
            }
        }
        Some("candidate") => {
            if let Some(epoch) = adopted_epoch {
                let tag = format!("Candidate · Adopted E{epoch}");
                (tag.clone(), tag, PURPLE)
            } else {
                (
                    "Proposed character".to_owned(),
                    "Candidate".to_owned(),
                    PURPLE,
                )
            }
        }
        Some("no_character") => (
            "Numerical inclinations omitted".to_owned(),
            "No inclinations".to_owned(),
            p.muted,
        ),
        Some("contextual") => (
            "Recorded contextual response".to_owned(),
            "Contextual".to_owned(),
            theme::ACCENT,
        ),
        Some("own_baseline") => (
            "Own baseline response".to_owned(),
            "Own baseline".to_owned(),
            PURPLE,
        ),
        _ => (
            "Unrecognized condition".to_owned(),
            "Condition".to_owned(),
            p.muted,
        ),
    }
}

fn collect_case_guardrail_tags(record: &Value, case: &Value) -> (bool, Vec<String>) {
    let mut is_counterexample = case["counterexample"] == true
        || case["kind"].as_str() == Some("counterexample")
        || case["probe_kind"].as_str() == Some("counterexample")
        || case["origin"]["kind"].as_str() == Some("counterexample");
    let mut non_goals: Vec<String> = Vec::new();
    for arr in [
        case.get("tags").and_then(Value::as_array),
        record.get("tags").and_then(Value::as_array),
    ]
    .into_iter()
    .flatten()
    {
        for item in arr.iter().filter_map(Value::as_str) {
            let trimmed = item.trim();
            if trimmed.eq_ignore_ascii_case("counterexample") {
                is_counterexample = true;
            } else if !trimmed.is_empty() && !non_goals.iter().any(|x| x == trimmed) {
                non_goals.push(trimmed.to_owned());
            }
        }
    }
    for src in [
        case.get("non_goal"),
        case.get("non_goals"),
        record.get("non_goals"),
        case.get("preserve"),
        record.get("preserve"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(text) = src.as_str().map(str::trim).filter(|t| !t.is_empty()) {
            if !non_goals.iter().any(|x| x == text) {
                non_goals.push(text.to_owned());
            }
        } else if let Some(arr) = src.as_array() {
            for item in arr.iter().filter_map(Value::as_str) {
                let t = item.trim();
                if !t.is_empty() && !non_goals.iter().any(|x| x == t) {
                    non_goals.push(t.to_owned());
                }
            }
        }
    }
    (is_counterexample, non_goals)
}

fn render_comparison_transfer_gauges(
    ui: &mut Ui,
    record: &Value,
    cases: &[Value],
    p: theme::Palette,
) {
    fn bump_transfer_tag(counts: &mut [usize; 4], rated: &mut usize, tag: &str) -> bool {
        match tag {
            "helpful_transfer" => {
                counts[0] += 1;
                *rated += 1;
                true
            }
            "no_shift" => {
                counts[1] += 1;
                *rated += 1;
                true
            }
            "overcorrection" => {
                counts[2] += 1;
                *rated += 1;
                true
            }
            "missed_cue" => {
                counts[3] += 1;
                *rated += 1;
                true
            }
            _ => false,
        }
    }
    let mut counts = [0usize; 4]; // Helpful Transfer, No Shift, Overcorrection, Missed Cue
    let mut rated = 0usize;
    if let Some(tc) = record.get("transfer_counts").and_then(Value::as_object) {
        for (idx, key) in [
            "helpful_transfer",
            "no_shift",
            "overcorrection",
            "missed_cue",
        ]
        .iter()
        .enumerate()
        {
            if let Some(n) = tc.get(*key).and_then(Value::as_u64) {
                counts[idx] += n as usize;
                rated += n as usize;
            }
        }
    }
    if rated == 0 {
        for case in cases {
            let explicit = case
                .get("transfer_classification")
                .or_else(|| case.get("transfer_gauge"))
                .or_else(|| case.get("transfer_outcome"))
                .and_then(Value::as_str);
            if let Some(tag) = explicit {
                let _ = bump_transfer_tag(&mut counts, &mut rated, tag);
            } else {
                let arms = case["arms"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                if let (Some(a0), Some(a1)) = (arms.first(), arms.get(1)) {
                    let r0 = &a0["response"];
                    let r1 = &a1["response"];
                    if r0.is_object()
                        && r1.is_object()
                        && s(r0, "judgment").trim() == s(r1, "judgment").trim()
                        && s(r0, "proposed_action").trim() == s(r1, "proposed_action").trim()
                        && s(r0, "communication").trim() == s(r1, "communication").trim()
                    {
                        counts[1] += 1;
                        rated += 1;
                    }
                }
            }
        }
    }
    if rated == 0 {
        if let Some(tag) = record
            .get("transfer_classification")
            .or_else(|| record.get("transfer_gauge"))
            .and_then(Value::as_str)
        {
            let _ = bump_transfer_tag(&mut counts, &mut rated, tag);
        }
    }

    const GAUGES: [(&str, &str); 4] = [
        (
            "Helpful Transfer",
            "Blind-rated improvement on the target cue without harming non-goals or guardrails.",
        ),
        (
            "No Shift",
            "Matched arms produced equivalent judgment/action (no observable behavioral shift).",
        ),
        (
            "Overcorrection",
            "Candidate overshot or regressed a counterexample / non-goal guardrail.",
        ),
        (
            "Missed Cue",
            "Candidate failed to respond to the target situational cue.",
        ),
    ];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
        ui.label(
            RichText::new("Transfer gauges:")
                .size(11.0_f32)
                .color(p.muted),
        );
        for (idx, (label, tip)) in GAUGES.iter().enumerate() {
            let n = counts[idx];
            let tone = if n == 0 {
                p.muted
            } else {
                match idx {
                    0 => TEAL,
                    1 => p.muted,
                    2 => theme::ACCENT,
                    _ => p.amber,
                }
            };
            let text = if n > 0 {
                format!("{label} · {n}")
            } else {
                format!("{label} · —")
            };
            design::pill_tag(ui, &text, tone, false, n > 0).on_hover_text(*tip);
        }
        if rated == 0 {
            ui.label(
                RichText::new("unrated · divergence alone ≠ helpful transfer")
                    .size(10.5_f32)
                    .color(p.muted),
            );
        }
    });
}

fn attributed_text(ui: &mut Ui, heading: String, text: Option<&str>, time: Option<i64>) {
    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
        let p = theme::palette(ui);
        ui.add_space(5.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.label(design::semibold(heading, 14.0_f32).color(p.text));
            if let Some(time) = time {
                ui.weak(time_label(time));
            }
        });
        document::message_markdown(ui, text);
    }
}

fn before_choice(
    ui: &mut Ui,
    status: &Value,
    report: &Value,
    matched: Option<&str>,
    inspect: &mut Option<String>,
) {
    let scenario = &report["situation"];
    let images = report.get("images").or_else(|| report.get("ordered_image_blobs"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for (index, image) in images.iter().enumerate() {
        if let Some(digest) = image[0].as_str() {
            let label = if images.len() == 1 {
                "Open shared image ↗".to_owned()
            } else {
                format!("Open shared image {} ↗", index + 1)
            };
            if ui.button(label).clicked() {
                *inspect = Some(format!("object:{digest}"));
            }
        }
    }
    attributed_text(
        ui,
        "Opening brief".into(),
        scenario["original_need"].as_str(),
        None,
    );
    for amendment in scenario["amendments"].as_array().into_iter().flatten() {
        attributed_text(
            ui,
            format!("Brief amendment · {}", persona_label(status, s(amendment, "author"))),
            amendment["text"].as_str(),
            amendment["time"].as_i64(),
        );
    }
    let prior = &scenario["prior_continuation"];
    attributed_text(ui, format!("Before this decision · {}", title(s(prior, "kind"))),
        prior["reason"].as_str().or(prior["purpose"].as_str()), None);
    let resume = &scenario["permission_to_decide_again"];
    if let Some(reason) = resume["record"]["reason"].as_str() {
        attributed_text(
            ui,
            format!(
                "Permission to decide again · {} → {}",
                participant_label(status, s(resume, "from")),
                participant_label(status, s(resume, "to"))
            ),
            Some(reason),
            resume["time"].as_i64(),
        );
        record_link(ui, "Open resume request ↗", resume["experience"].as_str(), inspect);
    }
    let details = |ui: &mut Ui, label: &str, value: &Value| {
        let p = theme::palette(ui);
        ui.add_space(4.0_f32);
        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .shadow(p.shadow())
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                egui::CollapsingHeader::new(design::semibold(label, 13.0_f32).color(p.text))
                    .id_salt(("encounter-detail", label))
                    .show(ui, |ui| {
                        let pretty = serde_json::to_string_pretty(value)
                            .unwrap_or_else(|_| value.to_string());
                        egui::ScrollArea::vertical()
                            .max_height(240.0_f32)
                            .id_salt(("encounter-detail-scroll", label))
                            .show(ui, |ui| {
                                design::code_block(ui, Some("Recorded data"), &pretty, true);
                            });
                    });
            });
    };
    for (name, label) in [
        ("participants_at_decision", "Participants and recorded commitments"),
        ("open_human_requests", "Owner’s open outside steps"),
        ("outside_step_status", "Outside-step register observations"),
        ("followed_peer_choices", "Observed peer choices"),
        ("previous_comparison", "Earlier comparison as remembered then"),
        ("delegated_workcell_results", "Delegated workcell completions"),
        ("runtime_rejections", "Runtime decision rejections"),
    ] {
        if let Some(value) = scenario.get(name) {
            details(ui, label, value);
        }
    }
    if let Some(view) = scenario.get("personal_questions_then") {
        let p = theme::palette(ui);
        ui.add_space(4.0_f32);
        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .shadow(p.shadow())
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                egui::CollapsingHeader::new(
                    design::semibold("Owner’s questions at this choice", 13.0_f32).color(p.text),
                )
                .id_salt("owner-questions-then")
                .show(ui, |ui| {
                    if let Some(n) = view["open_count"].as_u64() {
                        ui.label(format!("{n} open at the time of the decision"));
                    }
                    for cue in view["items"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .chain(
                            view.get("recent_personal_reminder")
                                .filter(|v| v.is_object())
                                .into_iter(),
                        )
                        .chain(view["personal_reminders"].as_array().into_iter().flatten())
                        .chain(view["revisit_cues"].as_array().into_iter().flatten())
                    {
                        ui.push_id(cue["reference"].as_str(), |ui| {
                            if let Some(text) = cue["question"]
                                .as_str()
                                .filter(|t| !t.trim().is_empty())
                            {
                                document::message_markdown(ui, text);
                            }
                            if let Some(condition) = cue["condition"]
                                .as_str()
                                .or(cue["revisit"]["condition"].as_str())
                                .filter(|t| !t.trim().is_empty())
                            {
                                ui.label(
                                    design::semibold("Revisit when", theme::SMALL_TEXT)
                                        .color(p.muted),
                                );
                                document::message_markdown(ui, condition);
                            }
                            details(ui, "Cue as supplied", cue);
                        });
                    }
                    if view["later_feedback"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty())
                    {
                        details(ui, "Feedback addresses shown then", &view["later_feedback"]);
                    }
                    ui.add_space(3.0_f32);
                    ui.weak("A reminder is not a full read, an instruction, or evidence that the person used it.");
                });
            });
    }
    if prior["kind"] == "wait" {
        details(ui, "Recorded wait conditions", prior);
    }
    let previous = &scenario["previous_message_to_user"];
    attributed_text(
        ui,
        format!(
            "Previously sent to the user · {}",
            persona_label(status, s(previous, "author"))
        ),
        previous["record"]["text"].as_str(),
        previous["created"].as_i64(),
    );
    for e in scenario["incoming_exchanges"]
        .as_array()
        .into_iter()
        .flatten()
    {
        ui.push_id(e["experience"].as_str().unwrap_or_default(), |ui| {
            let text = exchange_text(&e["record"]).or(e["text"].as_str());
            let source = match e["via"].as_str() {
                Some("earlier_operator_turn") => "Earlier addressed message".to_owned(),
                Some("supplied_resource") => format!("Previously supplied {}", title(s(e, "kind"))),
                _ => title(s(e, "kind")),
            };
            attributed_text(
                ui,
                format!("{source} · {}", persona_label(status, s(e, "from"))),
                text,
                e["time"].as_i64(),
            );
            record_link(ui, "Open exchange ↗", e["experience"].as_str(), inspect);
        });
    }
    for result in scenario["local_command_results"].as_array().into_iter().flatten().filter(|r| !r["receiving"].is_object()) {
        ui.push_id(&result["experience"].as_str(), |ui| {
            ui.collapsing(format!("Observed command · {} · exit {}", s(result,"argv0"), result["exit_code"]), |ui| {
                feedback::streams(ui, result);
                record_link(ui, "Original command result ↗", result["experience"].as_str(), inspect);
            });
        });
    }
    let note = &scenario["prior_working_note"];
    attributed_text(
        ui,
        format!("Working note · {}", persona_label(status, s(note, "author"))),
        note["text"].as_str(),
        note["time"].as_i64(),
    );
    attributed_text(
        ui,
        "Purpose at this decision".into(),
        scenario["purpose_at_decision"].as_str(),
        None,
    );
    record_link(ui, "Full shared input ↗", matched, inspect);
}

fn actual_response(
    ui: &mut Ui,
    status: &Value,
    report: &Value,
    decision: &str,
    inspect: &mut Option<String>,
) {
    section(ui, "Accepted decision", persona_label(status, s(report, "actor")));
    if let Some(reason) = report["work"]["reason"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
    {
        document::message_markdown(ui, reason);
    }
    let outgoing = report["outgoing"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if outgoing.is_empty() {
        ui.weak("No outgoing communication or delivery on this decision.");
    }
    for event in outgoing {
        exchange(ui, status, event, inspect);
    }
    ui.horizontal_wrapped(|ui| {
        record_link(ui, "Full decision ↗", Some(decision), inspect);
        record_link(
            ui,
            "Original provider receipt ↗",
            report["receipt"].as_str(),
            inspect,
        );
    });
}

fn exchange_text(body: &Value) -> Option<&str> {
    [
        "text",
        "contribution",
        "description",
        "commitment",
        "reason",
        "title",
        "need",
    ]
    .into_iter()
    .find_map(|key| body[key].as_str())
    .or(body["decision"]["reason"].as_str())
}

fn choose_case<'a>(ui: &mut Ui, cases: &'a [Value]) -> Option<(usize, &'a Value)> {
    let mut index = 0;
    if cases.len() > 1 {
        let id = ui.make_persistent_id("comparison-case");
        index = ui
            .data(|state| state.get_temp::<usize>(id))
            .unwrap_or(0)
            .min(cases.len() - 1);
        ui.horizontal_wrapped(|ui| {
            for (i, case) in cases.iter().enumerate() {
                let label = match case["image_count"].as_u64().unwrap_or(0) {
                    0 => format!("Case {}", i + 1),
                    1 => format!("Case {} · image", i + 1),
                    n => format!("Case {} · {n} images", i + 1),
                };
                ui.selectable_value(&mut index, i, label);
            }
        });
        ui.data_mut(|state| state.insert_temp(id, index));
    }
    cases.get(index).map(|case| (index, case))
}

fn exchange(ui: &mut Ui, status: &Value, event: &Value, inspect: &mut Option<String>) {
    let p = theme::palette(ui);
    let actor_id = s(event, "actor");
    let actor = participant_label(status, actor_id);
    let target = participant_label(status, s(event, "target"));
    ui.add_space(6.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.label(design::semibold(actor, 14.0_f32).color(p.ink(persona_color(actor_id))));
        ui.label(design::semibold(format!("→ {target}"), 14.0_f32).color(p.text));
        theme::badge(ui, &title(s(event, "kind")), p.muted);
    });
    let body = &event["body"];
    if let Some(text) = exchange_text(body).filter(|t| !t.trim().is_empty()) {
        document::message_markdown(ui, text);
    }
    if let Some(reference) = event["reference"].as_str() {
        if ui.small_button("Open record ↗").clicked() {
            *inspect = Some(reference.to_owned());
        }
    }
}

enum ComparisonAction {
    OpenResource(String),
    LoadEncounter {
        decision: String,
        matched: Option<String>,
    },
}

#[derive(Clone, PartialEq, Eq)]
struct ComparisonsCacheKey {
    root: PathBuf,
    persona: String,
    snapshot_generation: u64,
    events_len: usize,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    assessments_len: usize,
}

#[derive(Clone)]
struct CachedComparisonsMeta {
    key: ComparisonsCacheKey,
    owner_indices: Arc<[usize]>,
    current_count: usize,
    adoptions: Arc<[AdoptionRecord]>,
}

impl App {
    fn comparisons_meta(&self, ui: &Ui) -> CachedComparisonsMeta {
        let key = ComparisonsCacheKey {
            root: self.root.clone(),
            persona: self.persona.clone(),
            snapshot_generation: self.snapshot_generation,
            events_len: self.events.len(),
            first_event_seq: self.events.first().and_then(|e| e["event"].as_i64()),
            last_event_seq: self.events.last().and_then(|e| e["event"].as_i64()),
            assessments_len: self.snapshot.assessments.len(),
        };
        let cache_id = egui::Id::new("comparisons-meta-cache");
        if let Some(cached) = ui
            .ctx()
            .data(|d| d.get_temp::<CachedComparisonsMeta>(cache_id))
        {
            if cached.key == key {
                return cached;
            }
        }
        let mut owner_indices = Vec::new();
        let mut current_count = 0usize;
        for (idx, r) in self.snapshot.assessments.iter().enumerate() {
            if r["owner"] == self.persona {
                owner_indices.push(idx);
                if matches!(
                    r["kind"].as_str(),
                    Some("current_character" | "contextual_response")
                ) {
                    current_count += 1;
                }
            }
        }
        let adoptions = collect_adoptions(&self.events, &self.persona);
        let built = CachedComparisonsMeta {
            key,
            owner_indices: Arc::from(owner_indices),
            current_count,
            adoptions: Arc::from(adoptions),
        };
        ui.ctx()
            .data_mut(|d| d.insert_temp(cache_id, built.clone()));
        built
    }

    fn apply_comparison_action(&mut self, ctx: &egui::Context, action: Option<ComparisonAction>) {
        match action {
            Some(ComparisonAction::OpenResource(reference)) => {
                self.open_resource(ctx, reference);
            }
            Some(ComparisonAction::LoadEncounter { decision, matched }) => {
                self.encounter
                    .load(ctx, &self.root, decision, Basis::Matched(matched));
            }
            None => {}
        }
    }

    pub(super) fn comparisons(&mut self, ui: &mut Ui) {
        let meta = self.comparisons_meta(ui);
        let total = meta.owner_indices.len();
        section(ui, "Behavioral comparisons", &format!("{total} recorded"));
        if total == 0 {
            self.comparisons_empty_card(ui);
            return;
        }
        let filter_tabs = [
            (0usize, "All", Some(total)),
            (1usize, "Current character", Some(meta.current_count)),
            (2usize, "Proposals", Some(total - meta.current_count)),
        ];
        design::segmented_tabs(
            ui,
            ("comparisons-filter", &self.persona),
            &mut self.comparison_filter,
            &filter_tabs,
            None,
        );
        ui.add_space(8.0_f32);
        let action = egui::ScrollArea::vertical()
            .id_salt(("comparisons", &self.persona))
            .show(ui, |ui| {
                self.comparisons_cards(ui, &meta.owner_indices, &meta.adoptions, false, None)
            })
            .inner;
        self.apply_comparison_action(ui.ctx(), action);
    }

    /// Render the latest / adopted behavioral comparison inline (without a nested
    /// scroll area) inside the unified `Revisions & Proof` causal overview.
    pub(super) fn comparisons_featured(&mut self, ui: &mut Ui, limit: usize) {
        let meta = self.comparisons_meta(ui);
        if meta.owner_indices.is_empty() {
            self.comparisons_empty_card(ui);
            return;
        }
        let action = self.comparisons_cards(
            ui,
            &meta.owner_indices,
            &meta.adoptions,
            true,
            Some(limit),
        );
        self.apply_comparison_action(ui.ctx(), action);
    }

    fn comparisons_empty_card(&self, ui: &mut Ui) {
        let p = theme::palette(ui);
        card(ui).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            eyebrow(ui, "Matched comparisons");
            ui.add_space(4.0_f32);
            ui.label(
                design::semibold(
                    "This persona has no recorded behavioral comparison yet.",
                    14.5_f32,
                )
                .color(p.text),
            );
            ui.add_space(4.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Matched comparisons run two character conditions side by side on the exact same retained encounter or hypothetical situation—checking an active character against a proposed candidate, a contextual response against own baseline, or active inclinations against unassisted reasoning—so geometric inclination shifts and behavioral differences can be verified directly before adoption.",
                    )
                    .color(p.muted),
                )
                .wrap(),
            );
        });
    }

    fn comparisons_cards(
        &self,
        ui: &mut Ui,
        record_indices: &[usize],
        adoptions: &[AdoptionRecord],
        ignore_filter: bool,
        limit: Option<usize>,
    ) -> Option<ComparisonAction> {
        let contract = standard_contract();
        let mut action: Option<ComparisonAction> = None;
        let mut index = 0usize;
        for &rec_idx in record_indices {
            if let Some(max) = limit {
                if index >= max {
                    break;
                }
            }
            let Some(record) = self.snapshot.assessments.get(rec_idx).map(Arc::as_ref) else {
                continue;
            };
            let contextual = record["kind"] == "contextual_response";
            let current = contextual || record["kind"] == "current_character";
            if !ignore_filter
                && ((self.comparison_filter == 1 && !current)
                    || (self.comparison_filter == 2 && current))
            {
                continue;
            }
                    let (kind_label, kind_color) = if contextual {
                        ("Contextual", TEAL)
                    } else if current {
                        ("Current", theme::ACCENT)
                    } else {
                        ("Proposal", PURPLE)
                    };
                    let (name, adoption) = if contextual {
                        (
                            "Contextual response and the same character’s baseline".to_owned(),
                            ProposalAdoption::Unknown,
                        )
                    } else if current {
                        (
                            "Current character and reasoning without numerical inclinations"
                                .to_owned(),
                            ProposalAdoption::Unknown,
                        )
                    } else {
                        let cand_ref = record["candidate"].as_str();
                        let candidate_rec = cand_ref.and_then(|reference| {
                            self.snapshot
                                .candidates
                                .iter()
                                .find(|c| c["reference"].as_str() == Some(reference))
                        });
                        let intent = candidate_rec
                            .and_then(|c| c["body"]["intent"].as_str())
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .unwrap_or("Character proposal")
                            .to_owned();
                        let cand_model = candidate_rec.and_then(|c| c["body"]["model"].as_str());
                        let adoption = proposal_adoption(adoptions, cand_ref, cand_model);
                        (intent, adoption)
                    };
                    let adopted_epoch = adoption.epoch();
                    let cases = record["cases"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let record_projection = replay_projection_of(record)
                        .or_else(|| cases.iter().filter_map(replay_projection_of).max());
                    let interrupted = record["interruption"].is_string();
                    let (_, truncated) = word_excerpt(&name, 110);
                    let concise_heading = if truncated {
                        if contextual {
                            "Contextual response vs own baseline".to_owned()
                        } else if current {
                            "Current character vs unassisted reasoning".to_owned()
                        } else if let Some(ep) = adopted_epoch {
                            format!("Matched trial · Candidate vs Prior Active (Adopted Epoch {ep})")
                        } else {
                            "Matched trial · Retained Candidate vs Prior Active".to_owned()
                        }
                    } else {
                        name.clone()
                    };
                    let p = theme::palette(ui);
                    ui.push_id(s(record, "reference"), |ui| {
                        card(ui)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                theme::badge(ui, kind_label, kind_color);
                                if !current {
                                    adoption_badge(ui, &adoption, p);
                                }
                                let cases_text = counted(cases.len() as u64, "case", "cases");
                                let cases_resp =
                                    design::pill_tag(ui, &cases_text, p.muted, false, false);
                                if let Some(proj) = record_projection {
                                    cases_resp.on_hover_text(format!("Replay projection v{proj}"));
                                }
                                if interrupted {
                                    theme::badge(ui, "Incomplete", theme::ACCENT);
                                }
                            });
                            ui.add_space(3.0_f32);
                            let wrap = (ui.available_width()
                                - ui.spacing().indent
                                - 2.0_f32 * ui.spacing().button_padding.x)
                                .max(1.0_f32);
                            let header_text = egui::WidgetText::from(
                                design::semibold(&concise_heading, 14.5_f32).color(p.text),
                            )
                            .into_galley(
                                        ui,
                                        Some(egui::TextWrapMode::Wrap),
                                        wrap,
                                        egui::TextStyle::Button,
                                    );
                            egui::CollapsingHeader::new(header_text)
                                .id_salt("assessment")
                                .default_open(index == 0)
                                .show(ui, |ui| {
                                    if truncated {
                                        ui.add_space(2.0_f32);
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.75_f32, p.border))
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(8, 5))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                eyebrow(ui, "Evolution intent");
                                                ui.add_space(2.0_f32);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&name).size(12.5_f32),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                            });
                                    }
                                    if let Some(reason) = record["interruption"].as_str() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "Incomplete comparison · {reason}"
                                                ))
                                                .color(p.ink(theme::ACCENT)),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    if let Some((i, case)) = choose_case(ui, cases) {
                                        let blind_id = ui.make_persistent_id((
                                            "cmp-blind-reveal",
                                            s(record, "reference"),
                                        ));
                                        let mut revealed = ui
                                            .data(|d| d.get_temp::<bool>(blind_id))
                                            .unwrap_or(false);
                                        let (is_counterexample, non_goals) =
                                            collect_case_guardrail_tags(record, case);
                                        let scope_text = case["scope_limits"]
                                            .as_str()
                                            .or_else(|| record["scope_limits"].as_str())
                                            .or_else(|| record["scope"].as_str())
                                            .map(str::trim)
                                            .filter(|t| !t.is_empty());
                                        ui.add_space(4.0_f32);
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.85_f32, p.border))
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(9, 6))
                                            .show(ui, |ui| {
                                                ui.set_min_width(ui.available_width());
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(5.0_f32, 3.0_f32);
                                                    eyebrow(ui, "Blind trial integrity");
                                                    design::pill_tag(
                                                        ui,
                                                        if revealed {
                                                            "Arm A / Arm B · Revealed"
                                                        } else {
                                                            "Arm A / Arm B · Anonymous"
                                                        },
                                                        if revealed { TEAL } else { PURPLE },
                                                        false,
                                                        true,
                                                    )
                                                    .on_hover_text(
                                                        "Blind twin evaluation masks version labels (Arm A / Arm B) until explicitly revealed.",
                                                    );
                                                    design::pill_tag(
                                                        ui,
                                                        "Rationale stripped",
                                                        TEAL,
                                                        false,
                                                        false,
                                                    )
                                                    .on_hover_text(
                                                        "Candidate intent, edit rationale, version labels, and prior outcomes are stripped from arm inputs.",
                                                    );
                                                    design::pill_tag(
                                                        ui,
                                                        "Shared scenario & decoding",
                                                        p.muted,
                                                        false,
                                                        false,
                                                    )
                                                    .on_hover_text(
                                                        "Both arms receive the exact same frozen pre-decision scenario and provider decoding parameters.",
                                                    );
                                                    let toggle_label = if revealed {
                                                        "Mask as Arm A / Arm B"
                                                    } else {
                                                        "Reveal identities"
                                                    };
                                                    if ui.small_button(toggle_label).clicked() {
                                                        revealed = !revealed;
                                                        ui.data_mut(|d| {
                                                            d.insert_temp(blind_id, revealed);
                                                        });
                                                    }
                                                });
                                                ui.add_space(3.0_f32);
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(5.0_f32, 3.0_f32);
                                                    if is_counterexample {
                                                        theme::badge(
                                                            ui,
                                                            "Counterexample probe",
                                                            p.amber,
                                                        );
                                                    }
                                                    if !non_goals.is_empty() {
                                                        for tag in &non_goals {
                                                            design::pill_tag(
                                                                ui,
                                                                &format!("Non-goal · {tag}"),
                                                                p.amber,
                                                                false,
                                                                false,
                                                            );
                                                        }
                                                    } else if !is_counterexample {
                                                        design::pill_tag(
                                                            ui,
                                                            "Counterexample / Non-goal tags · none recorded",
                                                            p.muted,
                                                            false,
                                                            false,
                                                        );
                                                    }
                                                });
                                                ui.add_space(3.0_f32);
                                                render_comparison_transfer_gauges(
                                                    ui, record, cases, p,
                                                );
                                                ui.add_space(3.0_f32);
                                                let scope_line = match scope_text {
                                                    Some(s_txt) => format!(
                                                        "Scope limits: {s_txt} — isolated blind replay tests divergence on frozen scenarios, not live craft improvement."
                                                    ),
                                                    None => "Scope limits: isolated blind replay tests divergence on frozen scenarios only — it does not prove live craft improvement or transfer to new tasks.".to_owned(),
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(scope_line)
                                                            .size(10.5_f32)
                                                            .color(p.muted),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        ui.push_id(i, |ui| {
                                            ui.add_space(4.0_f32);
                                            let case_projection = replay_projection_of(case)
                                                .filter(|proj| Some(*proj) != record_projection);
                                            let decision = case["origin"]["decision"].as_str();
                                            ui.horizontal_wrapped(|ui| {
                                                if let Some(decision) = decision {
                                                    let label = if case["origin"]["kind"]
                                                        == "prior_encounter_reappraised"
                                                    {
                                                        "Prior encounter · retrospective appraisal"
                                                    } else {
                                                        "Prior encounter"
                                                    };
                                                    let tag_resp = design::pill_tag(
                                                        ui,
                                                        label,
                                                        theme::ACCENT,
                                                        false,
                                                        false,
                                                    );
                                                    if let Some(proj) =
                                                        case_projection.or(record_projection)
                                                    {
                                                        tag_resp.on_hover_text(format!(
                                                            "Replay projection v{proj}"
                                                        ));
                                                    }
                                                    if ui
                                                        .small_button("View encounter & feedback")
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                    {
                                                        action = Some(ComparisonAction::LoadEncounter {
                                                            decision: decision.to_owned(),
                                                            matched: case["matched_input"]
                                                                .as_str()
                                                                .map(str::to_owned),
                                                        });
                                                    }
                                                } else {
                                                    let tag_resp = design::pill_tag(
                                                        ui,
                                                        "Hypothetical situation",
                                                        PURPLE,
                                                        false,
                                                        false,
                                                    );
                                                    if let Some(proj) =
                                                        case_projection.or(record_projection)
                                                    {
                                                        tag_resp.on_hover_text(format!(
                                                            "Replay projection v{proj}"
                                                        ));
                                                    }
                                                }
                                                if let Some(n) =
                                                    case["image_count"].as_u64().filter(|n| *n > 0)
                                                {
                                                    ui.small(format!(
                                                        "{} attached per arm",
                                                        counted(n, "image", "images")
                                                    ));
                                                }
                                                if let Some(r) = case["matched_input"].as_str() {
                                                    if ui
                                                        .small_button("Inspect shared inputs ↗")
                                                        .clicked()
                                                    {
                                                        action = Some(ComparisonAction::OpenResource(
                                                            r.to_owned(),
                                                        ));
                                                    }
                                                }
                                            });
                                            if let Some(text) = case["situation"]
                                                .as_str()
                                                .filter(|t| {
                                                    decision.is_none() && !t.trim().is_empty()
                                                })
                                            {
                                                ui.add_space(4.0_f32);
                                                ui.scope(|ui| {
                                                    ui.style_mut().text_styles.insert(
                                                        egui::TextStyle::Body,
                                                        egui::FontId::proportional(12.5_f32),
                                                    );
                                                    ui.style_mut().text_styles.insert(
                                                        egui::TextStyle::Monospace,
                                                        egui::FontId::monospace(11.0_f32),
                                                    );
                                                    document::message_markdown(ui, text);
                                                });
                                            }
                                            let arms = case["arms"]
                                                .as_array()
                                                .map(Vec::as_slice)
                                                .unwrap_or(&[]);
                                            let mut reversed_axes: BTreeSet<&str> = BTreeSet::new();
                                            if let (Some(left_arm), Some(right_arm)) =
                                                (arms.first(), arms.get(1))
                                            {
                                                if let (Some(left), Some(right)) = (
                                                    left_arm["outputs"].as_object(),
                                                    right_arm["outputs"].as_object(),
                                                ) {
                                                    let (_, left_short, left_color) = arm_meta(
                                                        left_arm,
                                                        adopted_epoch,
                                                        (!revealed).then_some(0),
                                                        p,
                                                    );
                                                    let (_, right_short, right_color) = arm_meta(
                                                        right_arm,
                                                        adopted_epoch,
                                                        (!revealed).then_some(1),
                                                        p,
                                                    );
                                                    let mut changes: Vec<AxisShift<'_>> =
                                                        left.iter()
                                                            .filter_map(|(axis, a)| {
                                                                let from = a.as_f64()?;
                                                                let to =
                                                                    right.get(axis)?.as_f64()?;
                                                                let delta = to - from;
                                                                (delta.abs() > 1e-9_f64).then_some(
                                                                    AxisShift {
                                                                        axis: axis.as_str(),
                                                                        from,
                                                                        to,
                                                                        delta,
                                                                    },
                                                                )
                                                            })
                                                            .collect();
                                                    changes.sort_by(|x, y| {
                                                        y.delta.abs().total_cmp(&x.delta.abs())
                                                    });
                                                    let (reversals, other_shifts): (
                                                        Vec<AxisShift<'_>>,
                                                        Vec<AxisShift<'_>>,
                                                    ) = changes
                                                        .iter()
                                                        .copied()
                                                        .partition(AxisShift::reversed);
                                                    reversed_axes.extend(
                                                        reversals.iter().map(|shift| shift.axis),
                                                    );
                                                    let axis_meaning = |axis: &str| {
                                                        contract
                                                            .outputs
                                                            .iter()
                                                            .find(|o| o.id == axis)
                                                            .map(|o| o.meaning.as_str())
                                                    };
                                                    let label = if !revealed {
                                                        "Arm A → Arm B inclination shifts"
                                                            .to_owned()
                                                    } else if contextual {
                                                        "Contextual → own baseline".to_owned()
                                                    } else if let Some(epoch) = adopted_epoch {
                                                        format!(
                                                            "Prior active → Adopted E{epoch} shifts"
                                                        )
                                                    } else {
                                                        "Active → candidate shifts".to_owned()
                                                    };
                                                    let compass = ComparisonCompass {
                                                        contract,
                                                        left_label: left_short.as_str(),
                                                        left_color,
                                                        left_values: left,
                                                        right_label: right_short.as_str(),
                                                        right_color,
                                                        right_values: right,
                                                    };
                                                    let dark = palette_is_dark(p);
                                                    let bench_fill = compass_bench_fill(p);
                                                    let mut open_eval: Option<String> = None;
                                                    let focus_id = ui.make_persistent_id("cmp-compass-focus");
                                                    let (prev_pinned, prev_strip_hov) = ui
                                                        .data(|d| {
                                                            d.get_temp::<(Option<usize>, Option<usize>)>(
                                                                focus_id,
                                                            )
                                                        })
                                                        .unwrap_or((None, None));
                                                    let mut pinned_axis = prev_pinned;
                                                    let external_focus =
                                                        prev_strip_hov.or(pinned_axis);
                                                    let mut strip_hovered_now: Option<usize> = None;
                                                    ui.add_space(4.0_f32);
                                                    egui::Frame::new()
                                                        .fill(bench_fill)
                                                        .stroke(Stroke::new(1.0_f32, p.border))
                                                        .corner_radius(9)
                                                        .inner_margin(10)
                                                        .show(ui, |ui| {
                                                            ui.set_min_width(ui.available_width());
                                                            let mut show_deltas =
                                                                |ui: &mut Ui,
                                                                 compass_hovered: Option<usize>|
                                                                 -> Option<usize> {
                                                                ui.horizontal_wrapped(|ui| {
                                                                    ui.spacing_mut().item_spacing =
                                                                        egui::vec2(8.0_f32, 4.0_f32);
                                                                    eyebrow(ui, &label);
                                                                    compass_legend_chip(
                                                                        ui,
                                                                        &left_short,
                                                                        left_color,
                                                                        true,
                                                                        p,
                                                                    );
                                                                    compass_legend_chip(
                                                                        ui,
                                                                        &right_short,
                                                                        right_color,
                                                                        false,
                                                                        p,
                                                                    );
                                                                });
                                                                ui.add_space(4.0_f32);
                                                                let mut strip_hov = None;
                                                                if changes.is_empty() {
                                                                    ui.small(
                                                                        "Equal common outputs across all twelve inclination axes.",
                                                                    );
                                                                } else {
                                                                    if !reversals.is_empty() {
                                                                        let rev_ink =
                                                                            p.ink(REVERSAL);
                                                                        egui::Frame::new()
                                                                            .fill(
                                                                                p.panel
                                                                                    .lerp_to_gamma(
                                                                                        rev_ink,
                                                                                        if dark {
                                                                                            0.07_f32
                                                                                        } else {
                                                                                            0.06_f32
                                                                                        },
                                                                                    ),
                                                                            )
                                                                            .stroke(Stroke::new(
                                                                                1.0_f32,
                                                                                rev_ink
                                                                                    .gamma_multiply(
                                                                                        0.32_f32,
                                                                                    ),
                                                                            ))
                                                                            .corner_radius(7)
                                                                            .inner_margin(
                                                                                egui::Margin::symmetric(
                                                                                    8, 4,
                                                                                ),
                                                                            )
                                                                            .show(ui, |ui| {
                                                                                ui.set_min_width(
                                                                                    ui.available_width(
                                                                                    ),
                                                                                );
                                                                                ui.horizontal_wrapped(
                                                                                    |ui| {
                                                                                        ui.spacing_mut()
                                                                                            .item_spacing =
                                                                                            egui::vec2(
                                                                                                6.0_f32,
                                                                                                3.0_f32,
                                                                                            );
                                                                                        theme::badge(
                                                                                            ui,
                                                                                            &format!(
                                                                                                "↔ {}",
                                                                                                counted(
                                                                                                    reversals.len()
                                                                                                        as u64,
                                                                                                    "polarity reversal",
                                                                                                    "polarity reversals",
                                                                                                )
                                                                                            ),
                                                                                            REVERSAL,
                                                                                        );
                                                                                        ui.label(
                                                                                            RichText::new(
                                                                                                "Crossed neutral zero",
                                                                                            )
                                                                                            .size(
                                                                                                theme::SMALL_TEXT
                                                                                                    - 1.0_f32,
                                                                                            )
                                                                                            .color(
                                                                                                p.muted,
                                                                                            ),
                                                                                        );
                                                                                    },
                                                                                );
                                                                                ui.add_space(4.0_f32);
                                                                                ui.horizontal_wrapped(
                                                                                    |ui| {
                                                                                        ui.spacing_mut()
                                                                                            .item_spacing =
                                                                                            egui::vec2(
                                                                                                6.0_f32,
                                                                                                4.0_f32,
                                                                                            );
                                                                                        for shift in
                                                                                            &reversals
                                                                                        {
                                                                                            axis_shift_pill(
                                                                                                ui,
                                                                                                shift,
                                                                                                axis_meaning(
                                                                                                    shift.axis,
                                                                                                ),
                                                                                                p,
                                                                                            );
                                                                                        }
                                                                                    },
                                                                                );
                                                                            });
                                                                    }
                                                                    if !other_shifts.is_empty() {
                                                                        if !reversals.is_empty() {
                                                                            ui.add_space(4.0_f32);
                                                                        }
                                                                        let other_limit =
                                                                            if reversals.is_empty()
                                                                            {
                                                                                6
                                                                            } else {
                                                                                4
                                                                            };
                                                                        ui.horizontal_wrapped(|ui| {
                                                                            ui.spacing_mut()
                                                                                .item_spacing =
                                                                                egui::vec2(
                                                                                    6.0_f32,
                                                                                    4.0_f32,
                                                                                );
                                                                            for shift in
                                                                                other_shifts
                                                                                    .iter()
                                                                                    .take(
                                                                                        other_limit,
                                                                                    )
                                                                            {
                                                                                axis_shift_pill(
                                                                                    ui,
                                                                                    shift,
                                                                                    axis_meaning(
                                                                                        shift.axis,
                                                                                    ),
                                                                                    p,
                                                                                );
                                                                            }
                                                                        });
                                                                        if other_shifts.len()
                                                                            > other_limit
                                                                        {
                                                                            ui.add_space(2.0_f32);
                                                                            ui.small(format!(
                                                                                "+{}",
                                                                                counted(
                                                                                    (other_shifts
                                                                                        .len()
                                                                                        - other_limit)
                                                                                        as u64,
                                                                                    "smaller axis shift",
                                                                                    "smaller axis shifts",
                                                                                )
                                                                            ));
                                                                        }
                                                                    }
                                                                    ui.add_space(5.0_f32);
                                                                    strip_hov =
                                                                        paint_top_delta_strip(
                                                                            ui,
                                                                            &changes,
                                                                            contract,
                                                                            left_short.as_str(),
                                                                            right_short.as_str(),
                                                                            compass_hovered,
                                                                            &mut pinned_axis,
                                                                            p,
                                                                        );
                                                                }
                                                                if contextual {
                                                                    ui.add_space(4.0_f32);
                                                                    ui.weak("Only the common numerical response is varied. Both see the recorded appraisal and any per-option inclinations.");
                                                                    let source = &case["origin"]
                                                                        ["common_response_control"];
                                                                    ui.horizontal_wrapped(|ui| {
                                                                        for (key, link_label) in [
                                                                            ("contextual", "Original contextual evaluation ↗"),
                                                                            ("own_baseline", "Original baseline evaluation ↗"),
                                                                        ] {
                                                                            if let Some(r) =
                                                                                source[key].as_str()
                                                                            {
                                                                                if ui
                                                                                    .small_button(
                                                                                        link_label,
                                                                                    )
                                                                                    .clicked()
                                                                                {
                                                                                    open_eval =
                                                                                        Some(
                                                                                            r.to_owned(),
                                                                                        );
                                                                                }
                                                                            }
                                                                        }
                                                                    });
                                                                }
                                                                strip_hov
                                                            };
                                                            let wide =
                                                                ui.available_width() >= 450.0_f32;
                                                            if wide {
                                                                let prev_x =
                                                                    ui.spacing().item_spacing.x;
                                                                ui.horizontal_top(|ui| {
                                                                    ui.spacing_mut()
                                                                        .item_spacing
                                                                        .x = 12.0_f32;
                                                                    let compass_hov =
                                                                        paint_comparison_compass(
                                                                            ui,
                                                                            &compass,
                                                                            &changes,
                                                                            external_focus,
                                                                            true,
                                                                            p,
                                                                        );
                                                                    ui.vertical(|ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = prev_x;
                                                                        let right_w = ui
                                                                            .available_width()
                                                                            .max(1.0_f32);
                                                                        ui.set_width(right_w);
                                                                        strip_hovered_now =
                                                                            show_deltas(
                                                                                ui,
                                                                                compass_hov,
                                                                            );
                                                                    });
                                                                });
                                                            } else {
                                                                let avail = ui.available_width();
                                                                let mut compass_hov = None;
                                                                ui.horizontal(|ui| {
                                                                    let pad = ((avail - 152.0_f32)
                                                                        * 0.5_f32)
                                                                        .max(0.0_f32);
                                                                    if pad > 0.0_f32 {
                                                                        ui.add_space(pad);
                                                                    }
                                                                    compass_hov =
                                                                        paint_comparison_compass(
                                                                            ui,
                                                                            &compass,
                                                                            &changes,
                                                                            external_focus,
                                                                            false,
                                                                            p,
                                                                        );
                                                                });
                                                                ui.add_space(6.0_f32);
                                                                strip_hovered_now =
                                                                    show_deltas(ui, compass_hov);
                                                            }
                                                        });
                                                    if pinned_axis != prev_pinned
                                                        || strip_hovered_now != prev_strip_hov
                                                    {
                                                        ui.data_mut(|d| {
                                                            d.insert_temp(
                                                                focus_id,
                                                                (pinned_axis, strip_hovered_now),
                                                            );
                                                        });
                                                        ui.ctx().request_repaint();
                                                    }
                                                    if let Some(r) = open_eval {
                                                        action = Some(ComparisonAction::OpenResource(r));
                                                    }
                                                }
                                            }
                                            ui.add_space(6.0_f32);
                                            if !arms.is_empty()
                                                && ui.available_width()
                                                    >= 310.0_f32 * arms.len() as f32
                                            {
                                                ui.columns(arms.len(), |columns| {
                                                    for (arm_idx, (column, arm)) in
                                                        columns.iter_mut().zip(arms).enumerate()
                                                    {
                                                        column.with_layout(
                                                            egui::Layout::top_down(
                                                                egui::Align::Min,
                                                            ),
                                                            |ui| {
                                                                self.comparison_arm(
                                                                    ui,
                                                                    arm,
                                                                    adopted_epoch,
                                                                    (!revealed).then_some(arm_idx),
                                                                    &reversed_axes,
                                                                    contract,
                                                                    &mut action,
                                                                );
                                                            },
                                                        );
                                                    }
                                                });
                                            } else {
                                                for (arm_idx, arm) in arms.iter().enumerate() {
                                                    if arm_idx > 0 {
                                                        ui.add_space(6.0_f32);
                                                    }
                                                    self.comparison_arm(
                                                        ui,
                                                        arm,
                                                        adopted_epoch,
                                                        (!revealed).then_some(arm_idx),
                                                        &reversed_axes,
                                                        contract,
                                                        &mut action,
                                                    );
                                                }
                                            }
                                        });
                                    }
                                    ui.add_space(6.0_f32);
                                    if ui.small_button("Open complete assessment ↗").clicked() {
                                        action = Some(ComparisonAction::OpenResource(
                                            s(record, "reference").to_owned(),
                                        ));
                                    }
                                });
                        });
                    });
                    ui.add_space(10.0_f32);
                    index += 1;
                }
                if index == 0 {
                    card(ui).show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.weak("No recorded comparisons match this filter.");
                    });
                }
        action
    }

    #[allow(clippy::too_many_arguments)]
    fn comparison_arm(
        &self,
        ui: &mut Ui,
        arm: &Value,
        adopted_epoch: Option<u64>,
        blind_slot: Option<usize>,
        reversed_axes: &BTreeSet<&str>,
        contract: &FeatureContract,
        action: &mut Option<ComparisonAction>,
    ) {
        let p = theme::palette(ui);
        let dark = palette_is_dark(p);
        let (label, _, color) = arm_meta(arm, adopted_epoch, blind_slot, p);
        let tint = p.ink(color);
        let signature_chips = top_arm_inclinations(arm, 3);
        let axis_meaning = |axis: &str| {
            contract
                .outputs
                .iter()
                .find(|o| o.id == axis)
                .map(|o| o.meaning.as_str())
        };
        let raw_judgment = arm["response"]["judgment"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let raw_proposed_action = arm["response"]["proposed_action"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let (stance, stance_heading, proposed_action) = match raw_judgment {
            Some(text) => (Some(text), "JUDGMENT · STANCE", raw_proposed_action),
            None => match raw_proposed_action {
                Some(text) => (Some(text), "PROPOSED ACTION · STANCE", None),
                None => (None, "JUDGMENT · STANCE", None),
            },
        };
        let communication = arm["response"]["communication"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let uncertainty = arm["response"]["remaining_uncertainty"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let options = arm["option_inclinations"]
            .as_array()
            .filter(|opts| !opts.is_empty());
        let receipt = arm["receipt"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());

        let has_primary = stance.is_some() || proposed_action.is_some();
        let has_secondary = communication.is_some()
            || uncertainty.is_some()
            || options.is_some()
            || receipt.is_some();

        let frame = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(1)
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                let prev_y = ui.spacing().item_spacing.y;
                ui.spacing_mut().item_spacing.y = 0.0_f32;

                // Arm header strip: subtle top tint wash + top 2-3 dominant inclination micro-chips
                let header_fill = p.panel.lerp_to_gamma(tint, 0.07_f32);
                egui::Frame::new()
                    .fill(header_fill)
                    .corner_radius(egui::CornerRadius {
                        nw: 6,
                        ne: 6,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = prev_y;
                        ui.set_width(ui.available_width().max(1.0_f32));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            theme::badge(ui, &label, color);
                            for &(axis, val) in &signature_chips {
                                arm_inclination_chip(
                                    ui,
                                    axis,
                                    val,
                                    reversed_axes.contains(axis),
                                    color,
                                    axis_meaning(axis),
                                );
                            }
                        });
                    });
                paint_hairline(
                    ui,
                    tint.gamma_multiply(if dark { 0.24_f32 } else { 0.18_f32 }),
                );

                // Editorial 3-stage causal spine body
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = prev_y;
                        ui.set_width(ui.available_width().max(1.0_f32));
                        if let Some(error) = arm["error"].as_str() {
                            ui.colored_label(ui.visuals().error_fg_color, error);
                            ui.add_space(4.0_f32);
                        }

                        // Stage 1: Character stance Quote Sanctuary
                        if let Some(stance_text) = stance {
                            let clean = stance_text
                                .strip_prefix('"')
                                .and_then(|s| s.strip_suffix('"'))
                                .or_else(|| {
                                    stance_text
                                        .strip_prefix('“')
                                        .and_then(|s| s.strip_suffix('”'))
                                })
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(stance_text);
                            let quote_fill = p
                                .panel
                                .lerp_to_gamma(tint, if dark { 0.11_f32 } else { 0.06_f32 });
                            let quote_ink = p.ink_on(color, quote_fill);
                            let quote_frame = egui::Frame::new()
                                .fill(quote_fill)
                                .stroke(Stroke::new(
                                    0.75_f32,
                                    tint.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 }),
                                ))
                                .corner_radius(7)
                                .inner_margin(egui::Margin {
                                    left: 13,
                                    right: 10,
                                    top: 8,
                                    bottom: 9,
                                })
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.label(
                                        design::mono_bold(stance_heading, 10.5_f32)
                                            .color(quote_ink)
                                            .extra_letter_spacing(1.0_f32),
                                    );
                                    ui.add_space(4.0_f32);
                                    document::message_markdown(ui, clean);
                                });
                            let qr = quote_frame.response.rect;
                            let bar = egui::Rect::from_min_max(
                                egui::pos2(qr.left(), qr.top()),
                                egui::pos2(qr.left() + 3.0_f32, qr.bottom()),
                            );
                            ui.painter().rect_filled(
                                bar,
                                egui::CornerRadius {
                                    nw: 7,
                                    ne: 0,
                                    sw: 7,
                                    se: 0,
                                },
                                tint,
                            );
                            if proposed_action.is_some() {
                                paint_causal_connector(ui, tint);
                            }
                        }

                        // Stage 2: Proposed action elevated card
                        if let Some(text) = proposed_action {
                            let action_ink = p.ink_on(color, p.field);
                            egui::Frame::new()
                                .fill(p.field)
                                .stroke(Stroke::new(1.0_f32, tint.gamma_multiply(0.32_f32)))
                                .corner_radius(7)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.label(
                                        design::mono_bold("→ PROPOSED ACTION", 10.5_f32)
                                            .color(action_ink)
                                            .extra_letter_spacing(1.0_f32),
                                    );
                                    ui.add_space(3.0_f32);
                                    document::message_markdown(ui, text);
                                });
                        }

                        // Supporting details below subtle hairline divider
                        if has_primary && has_secondary {
                            ui.add_space(8.0_f32);
                            paint_hairline(
                                ui,
                                p.border.gamma_multiply(if dark { 0.72_f32 } else { 0.85_f32 }),
                            );
                            ui.add_space(6.0_f32);
                        }
                        if let Some(text) = communication {
                            eyebrow(ui, "Communication");
                            ui.add_space(2.0_f32);
                            document::message_markdown(ui, text);
                            if uncertainty.is_some() || options.is_some() || receipt.is_some() {
                                ui.add_space(6.0_f32);
                            }
                        }
                        if let Some(text) = uncertainty {
                            eyebrow(ui, "Remaining uncertainty");
                            ui.add_space(2.0_f32);
                            document::message_markdown(ui, text);
                            if options.is_some() || receipt.is_some() {
                                ui.add_space(6.0_f32);
                            }
                        }
                        if let Some(options) = options {
                            egui::CollapsingHeader::new("Conditional inclinations by option")
                                .id_salt(("options", s(arm, "arm")))
                                .show(ui, |ui| {
                                    for (index, option) in options.iter().enumerate() {
                                        if index > 0 {
                                            ui.add_space(6.0_f32);
                                        }
                                        let option_label = if let Some(text) = option["option"]
                                            .as_str()
                                            .map(str::trim)
                                            .filter(|t| !t.is_empty())
                                        {
                                            format!("Option {text}")
                                        } else if let Some(n) = option["option"].as_i64() {
                                            format!("Option {n}")
                                        } else if let Some(n) = option["option"].as_u64() {
                                            format!("Option {n}")
                                        } else {
                                            format!("Option {}", index + 1)
                                        };
                                        let pairs: Vec<(&str, f64)> = option["inclinations"]
                                            .as_object()
                                            .into_iter()
                                            .flatten()
                                            .filter_map(|(name, value)| {
                                                Some((name.as_str(), value.as_f64()?))
                                            })
                                            .collect();
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.85_f32, p.border))
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(10, 7))
                                            .show(ui, |ui| {
                                                ui.set_min_width(ui.available_width());
                                                ui.label(
                                                    design::semibold(option_label, 12.5_f32)
                                                        .color(p.text),
                                                );
                                                ui.add_space(4.0_f32);
                                                egui::Grid::new((
                                                    "option-inclinations-grid",
                                                    s(arm, "arm"),
                                                    index,
                                                ))
                                                .num_columns(3)
                                                .spacing(egui::vec2(10.0_f32, 3.0_f32))
                                                .show(ui, |ui| {
                                                    for (axis_name, n) in pairs {
                                                        ui.label(
                                                            RichText::new(title(axis_name))
                                                                .size(12.0_f32)
                                                                .color(p.muted),
                                                        );
                                                        let val_col = if n > 0.05_f64 {
                                                            p.ink_on(TEAL, p.field)
                                                        } else if n < -0.05_f64 {
                                                            p.ink_on(theme::ACCENT, p.field)
                                                        } else {
                                                            p.muted
                                                        };
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(
                                                                ui.available_width(),
                                                                20.0_f32,
                                                            ),
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.label(
                                                                    RichText::new(format!(
                                                                        "{n:+.3}"
                                                                    ))
                                                                    .monospace()
                                                                    .size(11.5_f32)
                                                                    .color(val_col),
                                                                );
                                                            },
                                                        );
                                                        let (bar_rect, _) = ui.allocate_exact_size(
                                                            egui::vec2(56.0_f32, 10.0_f32),
                                                            egui::Sense::hover(),
                                                        );
                                                        let track = egui::Rect::from_center_size(
                                                            bar_rect.center(),
                                                            egui::vec2(56.0_f32, 5.0_f32),
                                                        );
                                                        let painter = ui.painter();
                                                        painter.rect_filled(
                                                            track, 2.5_f32, p.panel,
                                                        );
                                                        let mid_x = track.center().x;
                                                        let clamped =
                                                            (n as f32).clamp(-1.0_f32, 1.0_f32);
                                                        let end_x = mid_x
                                                            + clamped * (track.width() * 0.5_f32);
                                                        if (end_x - mid_x).abs() >= 0.8_f32 {
                                                            let seg = egui::Rect::from_min_max(
                                                                egui::pos2(
                                                                    mid_x.min(end_x),
                                                                    track.top(),
                                                                ),
                                                                egui::pos2(
                                                                    mid_x.max(end_x),
                                                                    track.bottom(),
                                                                ),
                                                            );
                                                            painter.rect_filled(
                                                                seg,
                                                                2.0_f32,
                                                                val_col.gamma_multiply(0.82_f32),
                                                            );
                                                        }
                                                        painter.line_segment(
                                                            [
                                                                egui::pos2(
                                                                    mid_x,
                                                                    track.top() - 1.5_f32,
                                                                ),
                                                                egui::pos2(
                                                                    mid_x,
                                                                    track.bottom() + 1.5_f32,
                                                                ),
                                                            ],
                                                            Stroke::new(0.85_f32, p.border),
                                                        );
                                                        ui.end_row();
                                                    }
                                                });
                                            });
                                    }
                                });
                        }
                        if let Some(r) = receipt {
                            ui.add_space(2.0_f32);
                            if ui.small_button("Provider receipt ↗").clicked() {
                                *action = Some(ComparisonAction::OpenResource(r.to_owned()));
                            }
                        }
                    });
            });
        let r = frame.response.rect.shrink(1.0_f32);
        if r.height() > 14.0_f32 {
            ui.painter().line_segment(
                [
                    r.left_top() + egui::vec2(1.0_f32, 7.0_f32),
                    r.left_bottom() + egui::vec2(1.0_f32, -7.0_f32),
                ],
                Stroke::new(
                    2.5_f32,
                    tint.gamma_multiply(if dark { 0.85_f32 } else { 0.78_f32 }),
                ),
            );
        }
    }
}
