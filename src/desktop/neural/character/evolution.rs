use super::super::*;
use super::follow_ups::{collect_contrary_evidence, collect_protected_non_goals};
use super::{
    disposition_color, paint_identity_triptych, short_digest, ADOPTION_ANTIQUE_BRASS,
    ROLLBACK_CORAL_CRIMSON,
};
use ai_personas::neural::revision_uses::staircase::{
    RungStatus as CanonicalRungStatus, StaircaseReport, StaircaseVerdict,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop::neural) enum RungState {
    Verified,
    Failed,
    MissingEvidence,
    NotObserved,
    Unrun,
}

impl From<CanonicalRungStatus> for RungState {
    fn from(status: CanonicalRungStatus) -> Self {
        match status {
            CanonicalRungStatus::Verified => Self::Verified,
            CanonicalRungStatus::Failed => Self::Failed,
            CanonicalRungStatus::MissingEvidence => Self::MissingEvidence,
            CanonicalRungStatus::NotObserved => Self::NotObserved,
            CanonicalRungStatus::Unrun => Self::Unrun,
        }
    }
}

impl RungState {
    fn label(self) -> &'static str {
        match self {
            Self::Verified => "Verified",
            Self::Failed => "Failed / Regressed",
            Self::MissingEvidence => "Missing evidence / confounded",
            Self::NotObserved => "Not observed",
            Self::Unrun => "Unrun",
        }
    }
}

#[derive(Clone)]
pub(in crate::desktop::neural) struct RungStatus {
    pub(in crate::desktop::neural) number: u8,
    pub(in crate::desktop::neural) title: &'static str,
    pub(in crate::desktop::neural) state: RungState,
    pub(in crate::desktop::neural) detail: String,
}

impl RungStatus {
    pub(in crate::desktop::neural) fn is_verified(&self) -> bool {
        self.state == RungState::Verified
    }
}

#[derive(Clone)]
pub(in crate::desktop::neural) struct SixRungProof {
    pub(in crate::desktop::neural) rungs: [RungStatus; 6],
    pub(in crate::desktop::neural) verdict: Option<StaircaseVerdict>,
    pub(in crate::desktop::neural) verdict_reason: String,
    pub(in crate::desktop::neural) provider_changed: bool,
    pub(in crate::desktop::neural) initial_birth: bool,
    pub(in crate::desktop::neural) canonical: bool,
    pub(in crate::desktop::neural) loading: bool,
    pub(in crate::desktop::neural) backfilling: bool,
}

impl SixRungProof {
    pub(in crate::desktop::neural) fn from_report(report: &StaircaseReport) -> Self {
        Self {
            rungs: [
                RungStatus {
                    number: 1,
                    title: "Weights Moved",
                    state: report.rung_1.status.into(),
                    detail: report.rung_1.reason.clone(),
                },
                RungStatus {
                    number: 2,
                    title: "Needle Shifted",
                    state: report.rung_2.status.into(),
                    detail: report.rung_2.reason.clone(),
                },
                RungStatus {
                    number: 3,
                    title: "Reached Live Desk",
                    state: report.rung_3.status.into(),
                    detail: report.rung_3.reason.clone(),
                },
                RungStatus {
                    number: 4,
                    title: "Diverged Blind",
                    state: report.rung_4.status.into(),
                    detail: report.rung_4.reason.clone(),
                },
                RungStatus {
                    number: 5,
                    title: "Craft Improved",
                    state: report.rung_5.status.into(),
                    detail: report.rung_5.reason.clone(),
                },
                RungStatus {
                    number: 6,
                    title: "Carried to New Frontier",
                    state: report.rung_6.status.into(),
                    detail: report.rung_6.reason.clone(),
                },
            ],
            verdict: Some(report.verdict),
            verdict_reason: report.verdict_reason.clone(),
            provider_changed: report.rung_5.provider_changed,
            initial_birth: report.rung_1.initial_birth,
            canonical: true,
            loading: false,
            backfilling: false,
        }
    }

    pub(in crate::desktop::neural) fn unactivated() -> Self {
        let detail = "Persona is at Epoch 0 (unborn seed) — no character package activated yet."
            .to_owned();
        Self {
            rungs: [
                RungStatus { number: 1, title: "Weights Moved", state: RungState::Unrun, detail: detail.clone() },
                RungStatus { number: 2, title: "Needle Shifted", state: RungState::Unrun, detail: detail.clone() },
                RungStatus { number: 3, title: "Reached Live Desk", state: RungState::Unrun, detail: detail.clone() },
                RungStatus { number: 4, title: "Diverged Blind", state: RungState::Unrun, detail: detail.clone() },
                RungStatus { number: 5, title: "Craft Improved", state: RungState::Unrun, detail: detail.clone() },
                RungStatus { number: 6, title: "Carried to New Frontier", state: RungState::Unrun, detail: detail.clone() },
            ],
            verdict: Some(StaircaseVerdict::Unrun),
            verdict_reason: detail,
            provider_changed: false,
            initial_birth: true,
            canonical: true,
            loading: false,
            backfilling: false,
        }
    }

    pub(in crate::desktop::neural) fn rolled_back_to_e1(epoch: u64) -> Self {
        let detail = format!(
            "Epoch {epoch} rolled back to Epoch 1 weights — no revised post-Epoch-1 package is active."
        );
        Self {
            rungs: [
                RungStatus { number: 1, title: "Weights Moved", state: RungState::NotObserved, detail: detail.clone() },
                RungStatus { number: 2, title: "Needle Shifted", state: RungState::NotObserved, detail: detail.clone() },
                RungStatus { number: 3, title: "Reached Live Desk", state: RungState::NotObserved, detail: detail.clone() },
                RungStatus { number: 4, title: "Diverged Blind", state: RungState::NotObserved, detail: detail.clone() },
                RungStatus { number: 5, title: "Craft Improved", state: RungState::NotObserved, detail: detail.clone() },
                RungStatus { number: 6, title: "Carried to New Frontier", state: RungState::NotObserved, detail: detail.clone() },
            ],
            verdict: Some(StaircaseVerdict::Unrun),
            verdict_reason: detail,
            provider_changed: false,
            initial_birth: true,
            canonical: true,
            loading: false,
            backfilling: false,
        }
    }

    pub(in crate::desktop::neural) fn has_failure(&self) -> bool {
        self.verdict == Some(StaircaseVerdict::Regression)
            || self.rungs.iter().any(|r| r.state == RungState::Failed)
    }

    pub(in crate::desktop::neural) fn highest_evidenced_index(&self) -> Option<usize> {
        self.rungs.iter().rposition(RungStatus::is_verified)
    }

    pub(in crate::desktop::neural) fn lens_tab_label(&self, epoch: u64) -> String {
        if self.has_failure() {
            return "Revisions · Regressed".to_owned();
        }
        if self.backfilling && !self.canonical {
            return "Revisions · Backfilling…".to_owned();
        }
        if epoch <= 1 || self.initial_birth {
            return "Revisions & Proof".to_owned();
        }
        match self.highest_evidenced_index() {
            Some(5) => "Revisions · Frontier Carried".to_owned(),
            Some(4) => "Revisions · Craft Evidenced".to_owned(),
            Some(3) => "Revisions · Blind Diverged".to_owned(),
            Some(2) => "Revisions · Live Desk".to_owned(),
            Some(1) => "Revisions · Needle Shifted".to_owned(),
            Some(0) => "Revisions · Weights Moved".to_owned(),
            None | Some(_) => format!("Revisions · E{epoch} Unproven"),
        }
    }

    pub(in crate::desktop::neural) fn stage_summary(&self, epoch: u64) -> String {
        if self.has_failure() {
            if let Some(failed) = self.rungs.iter().rfind(|r| r.state == RungState::Failed) {
                return format!("R{} · Failed", failed.number);
            }
            return "Regressed".to_owned();
        }
        if self.backfilling && !self.canonical {
            return "Backfilling history…".to_owned();
        }
        if epoch == 0 {
            return "Unactivated".to_owned();
        }
        if epoch == 1 || self.initial_birth {
            return if epoch > 1 {
                format!("E{epoch} · restored E1")
            } else {
                "E1 · initial compass".to_owned()
            };
        }
        if self.provider_changed {
            return "Confounded · provider changed".to_owned();
        }
        match self.highest_evidenced_index() {
            Some(i) => {
                let evidenced_count = self.rungs.iter().filter(|r| r.is_verified()).count();
                if evidenced_count == i + 1 {
                    format!("R{} · {}", self.rungs[i].number, self.rungs[i].title)
                } else {
                    let ids: Vec<String> = self
                        .rungs
                        .iter()
                        .filter(|r| r.is_verified())
                        .map(|r| format!("R{}", r.number))
                        .collect();
                    format!("{} ({evidenced_count}/6)", ids.join(", "))
                }
            }
            None => format!("E{epoch} · unproven gates"),
        }
    }
}

pub(in crate::desktop::neural) fn paint_six_rung_staircase(
    ui: &mut Ui,
    proof: &SixRungProof,
    p: theme::Palette,
) {
    let dark = p.dark;
    egui::Frame::new()
        .fill(if dark { p.plinth } else { p.field })
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 2.0_f32);
                eyebrow(ui, "Six-rung proof staircase");
                if proof.backfilling && !proof.canonical {
                    design::pill_tag(ui, "Backfilling history…", p.amber, false, false);
                } else if proof.loading && !proof.canonical {
                    design::pill_tag(ui, "Evaluating proof…", p.muted, false, false);
                } else if let Some(verdict) = proof.verdict {
                    let (v_lbl, v_tone) = match verdict {
                        StaircaseVerdict::SupportedBenefit => {
                            ("Supported Benefit", ADOPTION_ANTIQUE_BRASS)
                        }
                        StaircaseVerdict::Regression => ("Regression", ROLLBACK_CORAL_CRIMSON),
                        StaircaseVerdict::NoEffect => ("No Effect", p.muted),
                        StaircaseVerdict::InsufficientOpportunity => {
                            ("Insufficient Opportunity", p.amber)
                        }
                        StaircaseVerdict::MissingEvidence => {
                            if proof.provider_changed {
                                ("Confounded · Provider Changed", p.amber)
                            } else {
                                ("Missing Evidence", p.amber)
                            }
                        }
                        StaircaseVerdict::Unrun => ("Unrun", p.muted),
                    };
                    let tag = design::pill_tag(
                        ui,
                        v_lbl,
                        v_tone,
                        false,
                        matches!(
                            verdict,
                            StaircaseVerdict::SupportedBenefit | StaircaseVerdict::Regression
                        ),
                    );
                    if !proof.verdict_reason.trim().is_empty() {
                        tag.on_hover_text(proof.verdict_reason.as_str());
                    }
                }
                ui.label(
                    RichText::new("Independent gates — never a scalar maturity score")
                        .size(10.5_f32)
                        .color(p.muted),
                );
            });
            ui.add_space(4.0_f32);

            let avail_w = ui.available_width().max(240.0_f32);
            let cols: usize = if avail_w >= 620.0_f32 { 6 } else { 3 };
            let rows: usize = 6 / cols;
            let sep_w = 14.0_f32;
            let tread_w = ((avail_w - sep_w * (cols - 1) as f32) / cols as f32).max(56.0_f32);
            let tread_h = 34.0_f32;
            let step_rise = if cols == 6 { 2.0_f32 } else { 2.5_f32 };
            let row_rise_span = (cols - 1) as f32 * step_rise;
            let row_h = tread_h + row_rise_span;
            let row_gap = 6.0_f32;
            let total_h = rows as f32 * row_h + (rows - 1) as f32 * row_gap;

            let (strip_rect, _) =
                ui.allocate_exact_size(egui::vec2(avail_w, total_h), egui::Sense::hover());
            let painter = ui.painter_at(strip_rect);

            let tier_color = |number: u8| -> Color32 {
                match number {
                    1..=2 => TEAL,
                    3 => ADOPTION_ANTIQUE_BRASS,
                    4 => p.blue,
                    5 => TEAL,
                    _ => ADOPTION_ANTIQUE_BRASS,
                }
            };

            for (idx, rung) in proof.rungs.iter().enumerate() {
                let row = idx / cols;
                let col = idx % cols;
                let x = strip_rect.left() + col as f32 * (tread_w + sep_w);
                let row_top = strip_rect.top() + row as f32 * (row_h + row_gap);
                let y = row_top + (cols - 1 - col) as f32 * step_rise;
                let tread_rect = egui::Rect::from_min_size(
                    egui::pos2(x, y),
                    egui::vec2(tread_w, tread_h),
                );

                let tier_col = tier_color(rung.number);
                let active_tone = match rung.state {
                    RungState::Verified => tier_col,
                    RungState::Failed => ROLLBACK_CORAL_CRIMSON,
                    RungState::MissingEvidence => p.amber,
                    RungState::NotObserved | RungState::Unrun => p.muted,
                };
                let lit = matches!(
                    rung.state,
                    RungState::Verified | RungState::Failed | RungState::MissingEvidence
                );
                let tone_ink = p.ink(active_tone);
                let fill = match rung.state {
                    RungState::Verified => p
                        .panel
                        .lerp_to_gamma(tone_ink, if dark { 0.14_f32 } else { 0.08_f32 }),
                    RungState::Failed => p.wash(ROLLBACK_CORAL_CRIMSON),
                    RungState::MissingEvidence => p.wash(p.amber),
                    RungState::NotObserved | RungState::Unrun => {
                        if dark { p.field } else { p.panel }
                    }
                };
                let border_col = if lit {
                    p.border_for(active_tone)
                } else if dark {
                    p.hairline
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                };
                painter.rect(
                    tread_rect,
                    5.0_f32,
                    fill,
                    Stroke::new(if lit { 1.05_f32 } else { 0.8_f32 }, border_col),
                    egui::StrokeKind::Inside,
                );
                // Top state/tier color rail
                let rail_col = if lit { tone_ink } else { p.ink(tier_col) };
                let rail_alpha = match rung.state {
                    RungState::Verified | RungState::Failed => 0.94_f32,
                    RungState::MissingEvidence => 0.80_f32,
                    RungState::NotObserved | RungState::Unrun => {
                        if dark { 0.36_f32 } else { 0.52_f32 }
                    }
                };
                painter.line_segment(
                    [
                        egui::pos2(tread_rect.left() + 4.0_f32, tread_rect.top() + 1.5_f32),
                        egui::pos2(tread_rect.right() - 4.0_f32, tread_rect.top() + 1.5_f32),
                    ],
                    Stroke::new(2.2_f32, rail_col.gamma_multiply(rail_alpha)),
                );

                // Status indicator + Rung number
                let num_y = tread_rect.top() + 11.5_f32;
                let dot_c = egui::pos2(tread_rect.left() + 9.0_f32, num_y);
                let dot_ink = p.ink_on(active_tone, fill);
                match rung.state {
                    RungState::Verified => {
                        painter.circle_filled(dot_c, 3.6_f32, dot_ink.gamma_multiply(0.24_f32));
                        painter.circle_filled(dot_c, 2.3_f32, dot_ink);
                    }
                    RungState::Failed => {
                        painter.circle_filled(dot_c, 3.8_f32, dot_ink.gamma_multiply(0.22_f32));
                        painter.line_segment(
                            [
                                egui::pos2(dot_c.x - 2.1_f32, dot_c.y - 2.1_f32),
                                egui::pos2(dot_c.x + 2.1_f32, dot_c.y + 2.1_f32),
                            ],
                            Stroke::new(1.4_f32, dot_ink),
                        );
                        painter.line_segment(
                            [
                                egui::pos2(dot_c.x + 2.1_f32, dot_c.y - 2.1_f32),
                                egui::pos2(dot_c.x - 2.1_f32, dot_c.y + 2.1_f32),
                            ],
                            Stroke::new(1.4_f32, dot_ink),
                        );
                    }
                    RungState::MissingEvidence => {
                        painter.circle_stroke(dot_c, 2.5_f32, Stroke::new(1.15_f32, dot_ink));
                        painter.circle_filled(dot_c, 1.1_f32, dot_ink);
                    }
                    RungState::NotObserved | RungState::Unrun => {
                        painter.circle_stroke(
                            dot_c,
                            2.2_f32,
                            Stroke::new(1.0_f32, p.muted.gamma_multiply(0.75_f32)),
                        );
                    }
                }
                painter.text(
                    egui::pos2(tread_rect.left() + 16.0_f32, num_y),
                    egui::Align2::LEFT_CENTER,
                    format!("R{}", rung.number),
                    FontId::monospace(9.5_f32),
                    if lit {
                        dot_ink
                    } else {
                        p.ink_on(p.muted, fill)
                    },
                );

                // Truncated tread title
                let title_col = match rung.state {
                    RungState::Verified | RungState::Failed => p.ink_on(p.text, fill),
                    RungState::MissingEvidence => p.ink_on(p.amber, fill),
                    RungState::NotObserved | RungState::Unrun => p.ink_on(p.muted, fill),
                };
                let title_rich = if matches!(rung.state, RungState::Verified | RungState::Failed) {
                    design::semibold(rung.title, 10.5_f32).color(title_col)
                } else {
                    RichText::new(rung.title).size(10.5_f32).color(title_col)
                };
                let title_g = egui::WidgetText::from(title_rich).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    (tread_w - 10.0_f32).max(24.0_f32),
                    egui::FontSelection::Default,
                );
                let title_sz = title_g.size();
                painter.galley(
                    egui::pos2(
                        tread_rect.left() + 6.0_f32,
                        tread_rect.bottom() - 9.5_f32 - title_sz.y * 0.5_f32,
                    ),
                    title_g,
                    title_col,
                );

                // Strictly between treads in the same row (never dangling at line end!)
                if col + 1 < cols {
                    let sep_x = tread_rect.right() + sep_w * 0.5_f32;
                    let sep_y = tread_rect.center().y - step_rise * 0.5_f32;
                    painter.text(
                        egui::pos2(sep_x, sep_y),
                        egui::Align2::CENTER_CENTER,
                        "≠",
                        FontId::monospace(10.5_f32),
                        p.muted.gamma_multiply(0.85_f32),
                    );
                }

                let state_text = rung.state.label();
                let resp = ui.interact(
                    tread_rect,
                    ui.id().with(("six-rung-tread", rung.number)),
                    egui::Sense::hover(),
                );
                if resp.hovered() {
                    let verdict_line = if !proof.verdict_reason.trim().is_empty() {
                        format!("\nVerdict: {}", proof.verdict_reason)
                    } else {
                        String::new()
                    };
                    resp.on_hover_text(format!(
                        "Rung {} · {}\nStatus: {state_text}\n{}{verdict_line}\n\nProving an earlier rung never implies a later rung.",
                        rung.number, rung.title, rung.detail
                    ));
                }
            }

            // Crisp coral bottom firewall hairline
            ui.add_space(5.0_f32);
            let firewall_col = p.ink(ROLLBACK_CORAL_CRIMSON);
            let (fw_rect, _) =
                ui.allocate_exact_size(egui::vec2(avail_w, 2.0_f32), egui::Sense::hover());
            ui.painter().line_segment(
                [
                    egui::pos2(fw_rect.left(), fw_rect.center().y),
                    egui::pos2(fw_rect.right(), fw_rect.center().y),
                ],
                Stroke::new(
                    1.25_f32,
                    firewall_col.gamma_multiply(if dark { 0.65_f32 } else { 0.72_f32 }),
                ),
            );
            ui.add_space(2.0_f32);
            ui.label(
                RichText::new("No shortcut — proving rung k never proves k+1")
                    .size(10.0_f32)
                    .color(firewall_col.gamma_multiply(if dark { 0.88_f32 } else { 0.92_f32 })),
            );
        });
}

fn is_weather_refresh(d: &Value) -> bool {
    d["next_appraisal"]["kind"] == "refresh"
        || d["next_context"]["appraisal"]["kind"] == "refresh"
}

fn archive_maintenance_of(d: &Value) -> Option<&Value> {
    let candidates = [
        d.get("archive_maintenance"),
        d["maintenance"].get("archive"),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|&cand| cand.is_object() && cand["kind"].as_str().is_some_and(|k| k != "no_change"))
}

fn has_archive_maintenance(d: &Value) -> bool {
    if d["has_archive_ops"].as_bool() == Some(true) {
        return true;
    }
    if archive_maintenance_of(d).is_some() {
        return true;
    }
    d["operations"].as_array().is_some_and(|ops| {
        ops.iter().any(|op| {
            op["tool"]
                .as_str()
                .is_some_and(|tool| tool.starts_with("archive.") || tool.starts_with("asset."))
        })
    })
}

/// Interactive 4-stage Revision & Proof Arc for Lens 3, displaying active rings + live count
/// badges per stage with neutral rung-gated evidence state (zero conflated maturity scores).
/// Returns an optional sub-tab target (`3`, `4`, `7`, or `10`) when a stage node is clicked.
#[allow(clippy::too_many_arguments)]
fn paint_causal_evolution_arc(
    ui: &mut Ui,
    epoch: u64,
    development_count: usize,
    comparisons: usize,
    revisions: usize,
    proof: &SixRungProof,
    active_tab: usize,
    hue: Color32,
    p: theme::Palette,
) -> Option<usize> {
    let dark = p.dark;
    type EvolutionStageSpec<'a> = (
        &'a str,
        &'a str,
        &'a str,
        String,
        Option<usize>,
        usize,
        Color32,
    );
    let stages: [EvolutionStageSpec<'_>; 4] = [
        (
            "01",
            "Epochs",
            "Epoch Revisions",
            if epoch > 0 {
                format!("E1 → E{epoch} lineage")
            } else {
                "Pending origin".into()
            },
            (revisions > 0).then_some(revisions),
            3,
            p.muted,
        ),
        (
            "02",
            "Development",
            "Development",
            counted(development_count as u64, "choice", "choices"),
            (development_count > 0).then_some(development_count),
            4,
            p.amber,
        ),
        (
            "03",
            "Trials",
            "Blind Twin Trials",
            counted(comparisons as u64, "comparison", "comparisons"),
            (comparisons > 0).then_some(comparisons),
            7,
            PURPLE,
        ),
        (
            "04",
            "Proof",
            "Proof & Overview",
            proof.stage_summary(epoch),
            (epoch > 0).then_some(epoch as usize),
            10,
            if proof.has_failure() {
                ROLLBACK_CORAL_CRIMSON
            } else if proof.highest_evidenced_index().is_some() || epoch > 1 {
                ADOPTION_ANTIQUE_BRASS
            } else {
                hue
            },
        ),
    ];

    let avail_w = ui.available_width().max(260.0_f32);
    let grid_2x2 = avail_w < 660.0_f32;
    let pad_x = 8.0_f32;
    let pad_y = 7.0_f32;
    let col_gap = if grid_2x2 { 16.0_f32 } else { 18.0_f32 };
    let row_gap = 10.0_f32;
    let node_h = 46.0_f32;
    let height = if grid_2x2 {
        pad_y * 2.0_f32 + node_h * 2.0_f32 + row_gap
    } else {
        pad_y * 2.0_f32 + node_h
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(avail_w, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        8,
        if dark { p.plinth } else { p.field },
        Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );

    let node_w = if grid_2x2 {
        ((avail_w - pad_x * 2.0_f32 - col_gap) * 0.5_f32).max(100.0_f32)
    } else {
        ((avail_w - pad_x * 2.0_f32 - col_gap * 3.0_f32) / 4.0_f32).max(60.0_f32)
    };
    let node_rects: [egui::Rect; 4] = std::array::from_fn(|idx| {
        if grid_2x2 {
            let col = idx % 2;
            let row = idx / 2;
            let x0 = rect.left() + pad_x + col as f32 * (node_w + col_gap);
            let y0 = rect.top() + pad_y + row as f32 * (node_h + row_gap);
            egui::Rect::from_min_size(egui::pos2(x0, y0), egui::vec2(node_w, node_h))
        } else {
            let x0 = rect.left() + pad_x + idx as f32 * (node_w + col_gap);
            let y0 = rect.top() + pad_y;
            egui::Rect::from_min_size(egui::pos2(x0, y0), egui::vec2(node_w, node_h))
        }
    });
    let mut clicked_tab = None;
    let wire_alpha = if dark { 0.55_f32 } else { 0.72_f32 };
    let wire_col = if epoch > 1 {
        p.ink(TEAL).gamma_multiply(wire_alpha)
    } else {
        p.muted.gamma_multiply(wire_alpha)
    };

    for (idx, (step, title_text, full_title, detail, badge_count, tab_target, accent)) in
        stages.iter().enumerate()
    {
        let node_rect = node_rects[idx];
        let resp = ui
            .interact(
                node_rect,
                ui.id().with(("causal-arc-stage", idx)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{full_title}: {detail}\nClick to view"));
        if resp.clicked() {
            clicked_tab = Some(*tab_target);
        }
        let is_selected = active_tab == *tab_target
            || (*tab_target == 10 && !matches!(active_tab, 3 | 4 | 7));
        let ink = p.ink(*accent);
        let fill = if is_selected {
            p.panel
                .lerp_to_gamma(ink, if dark { 0.16_f32 } else { 0.11_f32 })
        } else if resp.hovered() {
            p.hover
        } else {
            p.panel
        };
        let stroke_col = if is_selected {
            ink
        } else if resp.hovered() {
            ink.gamma_multiply(0.55_f32)
        } else {
            p.border
        };
        if is_selected {
            painter.rect_stroke(
                node_rect.expand(1.5_f32),
                7.5_f32,
                Stroke::new(
                    1.6_f32,
                    ink.gamma_multiply(if dark { 0.34_f32 } else { 0.24_f32 }),
                ),
                egui::StrokeKind::Outside,
            );
        }
        painter.rect(
            node_rect,
            6,
            fill,
            Stroke::new(if is_selected { 1.5_f32 } else { 0.9_f32 }, stroke_col),
            egui::StrokeKind::Inside,
        );
        // Left jewel accent bar
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(node_rect.left() + 1.0_f32, node_rect.top() + 5.0_f32),
                egui::pos2(node_rect.left() + 3.5_f32, node_rect.bottom() - 5.0_f32),
            ),
            2,
            ink,
        );
        let badge_layout = (*badge_count).map(|cnt| {
            let badge_txt = if *tab_target == 10 {
                format!("E{cnt}")
            } else {
                cnt.to_string()
            };
            let bfill = if is_selected {
                p.panel
                    .lerp_to_gamma(ink, if dark { 0.28_f32 } else { 0.18_f32 })
            } else {
                p.field
            };
            let bink = if is_selected {
                p.ink_on(*accent, bfill)
            } else {
                p.muted
            };
            let bg = painter.layout_no_wrap(badge_txt, FontId::monospace(9.5_f32), bink);
            let bw = (bg.size().x + 8.0_f32).max(18.0_f32);
            let bh = (bg.size().y + 3.0_f32).max(14.0_f32);
            (bg, bw, bh, bfill, bink)
        });
        let badge_reserve = badge_layout
            .as_ref()
            .map_or(0.0_f32, |(_, bw, _, _, _)| *bw + 6.0_f32);
        let max_title_w = (node_rect.width() - 14.0_f32 - badge_reserve).max(24.0_f32);
        let max_detail_w = (node_rect.width() - 14.0_f32).max(24.0_f32);
        let title_g = egui::WidgetText::from(design::semibold(
            format!("{step} · {title_text}"),
            11.5_f32,
        ))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_title_w,
            egui::FontSelection::Default,
        );
        let detail_g = egui::WidgetText::from(
            RichText::new(detail.as_str()).monospace().size(10.0_f32),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_detail_w,
            egui::FontSelection::Default,
        );
        let title_col = if is_selected {
            p.ink_on(p.text, fill)
        } else {
            p.ink_on(*accent, fill)
        };
        let detail_col = p.ink_on(p.muted, fill);
        let title_h = title_g.size().y;
        let detail_h = detail_g.size().y;
        painter.galley(
            egui::pos2(
                node_rect.left() + 8.5_f32,
                node_rect.top() + 13.5_f32 - title_h * 0.5_f32,
            ),
            title_g,
            title_col,
        );
        if let Some((bg, bw, bh, bfill, bink)) = badge_layout {
            let brect = egui::Rect::from_center_size(
                egui::pos2(
                    node_rect.right() - 5.5_f32 - bw * 0.5_f32,
                    node_rect.top() + 13.5_f32,
                ),
                egui::vec2(bw, bh),
            );
            painter.rect_filled(brect, 4.0_f32, bfill);
            let bsz = bg.size();
            painter.galley(
                egui::pos2(
                    brect.center().x - bsz.x * 0.5_f32,
                    brect.center().y - bsz.y * 0.5_f32,
                ),
                bg,
                bink,
            );
        }
        painter.galley(
            egui::pos2(
                node_rect.left() + 8.5_f32,
                node_rect.bottom() - 12.5_f32 - detail_h * 0.5_f32,
            ),
            detail_g,
            detail_col,
        );

        // Directional causal connector arrow to next stage in the same row
        let draw_horiz = if grid_2x2 {
            idx == 0 || idx == 2
        } else {
            idx < 3
        };
        if draw_horiz {
            let ax0 = node_rect.right() + 2.5_f32;
            let ax1 = node_rect.right() + col_gap - 3.0_f32;
            let cy = node_rect.center().y;
            painter.line_segment(
                [egui::pos2(ax0, cy), egui::pos2(ax1 - 4.0_f32, cy)],
                Stroke::new(1.3_f32, wire_col),
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(ax1, cy),
                    egui::pos2(ax1 - 5.0_f32, cy - 3.2_f32),
                    egui::pos2(ax1 - 5.0_f32, cy + 3.2_f32),
                ],
                wire_col,
                Stroke::NONE,
            ));
        }
    }
    if grid_2x2 {
        let cx = rect.center().x;
        let y_top = node_rects[0].bottom() + 2.0_f32;
        let y_bot = node_rects[2].top() - 2.0_f32;
        if y_bot > y_top + 2.0_f32 {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(cx, y_bot),
                    egui::pos2(cx - 4.0_f32, y_top),
                    egui::pos2(cx + 4.0_f32, y_top),
                ],
                wire_col,
                Stroke::NONE,
            ));
        }
    }
    clicked_tab
}

fn scroll_or_inline_with_fade<R>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    split: bool,
    max_height: Option<f32>,
    p: theme::Palette,
    draw: impl FnOnce(&mut Ui) -> R,
) -> R {
    if split {
        let width = ui.available_width();
        let mut area = egui::ScrollArea::vertical().id_salt(id);
        if let Some(h) = max_height {
            area = area.max_height(h);
        }
        let prev_clip_margin = ui.visuals().clip_rect_margin;
        ui.visuals_mut().clip_rect_margin = 0.0_f32;
        let scroll_out = area.show(ui, |ui| {
            ui.set_max_width(width.min(ui.available_width()));
            let inner = egui::Frame::new()
                .inner_margin(egui::Margin {
                    left: 0,
                    right: 10,
                    top: 0,
                    bottom: 0,
                })
                .show(ui, draw)
                .inner;
            ui.add_space(24.0_f32);
            inner
        });
        ui.visuals_mut().clip_rect_margin = prev_clip_margin;
        let vp = scroll_out.inner_rect;
        let clip = ui.clip_rect().intersect(vp);
        let overflows_bottom =
            scroll_out.state.offset.y + clip.height() + 2.0_f32 < scroll_out.content_size.y;
        if overflows_bottom
            && vp.is_finite()
            && vp.is_positive()
            && clip.is_finite()
            && clip.is_positive()
        {
            let fade_h = 40.0_f32.min(clip.height() * 0.35_f32);
            if fade_h.is_finite() && fade_h > 1.0_f32 {
                let y0 = clip.bottom() - fade_h;
                let y1 = clip.bottom() - fade_h * 0.48_f32;
                let y2 = (clip.bottom() - 10.0_f32.min(fade_h * 0.30_f32)).max(y1);
                let y3 = clip.bottom();
                let mut mesh = egui::Mesh::default();
                let c0 =
                    Color32::from_rgba_unmultiplied(p.canvas.r(), p.canvas.g(), p.canvas.b(), 0);
                let c1 = Color32::from_rgba_unmultiplied(
                    p.canvas.r(),
                    p.canvas.g(),
                    p.canvas.b(),
                    185,
                );
                let c2 = Color32::from_rgba_unmultiplied(
                    p.canvas.r(),
                    p.canvas.g(),
                    p.canvas.b(),
                    255,
                );
                mesh.colored_vertex(egui::pos2(clip.left(), y0), c0);
                mesh.colored_vertex(egui::pos2(clip.right(), y0), c0);
                mesh.colored_vertex(egui::pos2(clip.right(), y1), c1);
                mesh.colored_vertex(egui::pos2(clip.left(), y1), c1);
                mesh.colored_vertex(egui::pos2(clip.right(), y2), c2);
                mesh.colored_vertex(egui::pos2(clip.left(), y2), c2);
                mesh.colored_vertex(egui::pos2(clip.right(), y3), c2);
                mesh.colored_vertex(egui::pos2(clip.left(), y3), c2);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                mesh.add_triangle(3, 2, 4);
                mesh.add_triangle(3, 4, 5);
                mesh.add_triangle(5, 4, 6);
                mesh.add_triangle(5, 6, 7);
                ui.painter().with_clip_rect(clip).add(mesh);
            }
        }
        scroll_out.inner
    } else {
        ui.push_id(id, draw).inner
    }
}

impl App {
    pub(in crate::desktop::neural) fn six_rung_proof_summary(
        &self,
        character: &data::Character,
        epoch: u64,
    ) -> SixRungProof {
        let contract = super::fast_contract();

        // Inspect first-class adoption records for this persona so rolled-back epochs
        // never light up Rungs 3, 5, or 6.
        let mut rolled_back_epochs: BTreeSet<u64> = BTreeSet::new();
        let mut rolled_back_refs: BTreeSet<String> = BTreeSet::new();
        let mut current_epoch_rolled_back = false;
        let mut current_epoch_is_rollback = false;
        let mut current_epoch_restored_from: Option<u64> = None;
        let mut e1_adoption_numerical: Option<String> = None;
        for rec in self.records("adoptions") {
            let body = super::adoption_body(rec);
            if body["owner"].as_str() != Some(self.persona.as_str()) {
                continue;
            }
            let Some(ep) = body["epoch"].as_u64() else {
                continue;
            };
            if ep == 1 && e1_adoption_numerical.is_none() {
                e1_adoption_numerical = body["numerical_digest"]
                    .as_str()
                    .or_else(|| body["numerical"].as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned);
            }
            let is_rolled_back = body["status"].as_str() == Some("rolled_back")
                || body["superseded_by_adoption"]
                    .as_str()
                    .is_some_and(|v| !v.trim().is_empty());
            if is_rolled_back {
                rolled_back_epochs.insert(ep);
                if let Some(dec) = body["decision"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    rolled_back_refs.insert(dec.to_owned());
                    if let Some(bare) = dec
                        .strip_prefix("experience:")
                        .and_then(|rest| rest.strip_suffix("@1"))
                    {
                        rolled_back_refs.insert(bare.to_owned());
                    }
                }
                if let Some(ev_ref) = body["model_changed_event"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    rolled_back_refs.insert(ev_ref.to_owned());
                }
                if let Some(handle) = super::adoption_handle(rec) {
                    rolled_back_refs.insert(handle);
                }
                if ep == epoch {
                    current_epoch_rolled_back = true;
                }
            }
            if ep == epoch && body["transition"].as_str() == Some("rollback") {
                current_epoch_is_rollback = true;
                current_epoch_restored_from = body["restored_from_epoch"].as_u64();
            }
        }

        // Rung 1: Weights Moved (numerical weight digest actually changed across epochs)
        let mut weights_moved = false;
        let mut metadata_rewrap_only = false;
        let mut latest_switch_created: Option<i64> = None;
        let mut latest_switch_invocation: Option<String> = None;
        let mut e1_event_numerical: Option<String> = None;
        for ev in self.events.iter().rev() {
            if ev["kind"] == "model_changed" && ev["actor"] == self.persona {
                let b = &ev["body"];
                let ev_ep = b["epoch"].as_u64();
                if ev_ep == Some(1) && e1_event_numerical.is_none() {
                    e1_event_numerical = b["numerical"]
                        .as_str()
                        .or_else(|| b["numerical_digest"].as_str())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
                if b["choice"]["kind"] == "rollback" {
                    if let Some(ep) = ev_ep {
                        if ep > 1 {
                            rolled_back_epochs.insert(ep - 1);
                            if ep - 1 == epoch {
                                current_epoch_rolled_back = true;
                            }
                        }
                        if ep == epoch {
                            current_epoch_is_rollback = true;
                        }
                    }
                }
                if latest_switch_created.is_none() && ev_ep == Some(epoch) {
                    latest_switch_created = ev["created"].as_i64();
                    latest_switch_invocation = ev["invocation"]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
                if ev_ep.is_some_and(|ep| ep > 1) {
                    if b["numerical_change"] == true {
                        weights_moved = true;
                    } else if let (Some(cur_n), Some(prev_n)) =
                        (b["numerical"].as_str(), b["prior_numerical"].as_str())
                    {
                        if cur_n != prev_n {
                            weights_moved = true;
                        } else {
                            metadata_rewrap_only = true;
                        }
                    } else if b["numerical_change"] == false {
                        metadata_rewrap_only = true;
                    }
                }
            } else if e1_event_numerical.is_none()
                && ev["kind"] == "import"
                && ev["target"] == self.persona
                && ev["body"]["origin"] == "imported_compass"
                && ev["body"]["epoch"].as_u64() == Some(1)
            {
                e1_event_numerical = ev["body"]["numerical_digest"]
                    .as_str()
                    .or_else(|| ev["body"]["numerical"].as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned);
            }
        }
        let e1_numerical: Option<String> = character
            .epoch1
            .as_ref()
            .and_then(|e1| e1.numerical_digest(contract).ok())
            .or(e1_event_numerical)
            .or(e1_adoption_numerical)
            .or_else(|| {
                (epoch > 1 && character.model.predecessor.is_none())
                    .then(|| character.numerical.clone())
            });
        let current_matches_epoch1 = e1_numerical
            .as_deref()
            .is_some_and(|e1_num| e1_num == character.numerical);
        let current_epoch_restored_epoch1 = current_epoch_is_rollback
            && (current_epoch_restored_from == Some(1) || current_matches_epoch1);
        let backfilling = !self.snapshot.hydration.events_complete;
        if epoch == 0 {
            return SixRungProof::unactivated();
        }
        if current_epoch_restored_epoch1 {
            let mut rb = SixRungProof::rolled_back_to_e1(epoch);
            rb.canonical = false;
            rb.backfilling = backfilling;
            return rb;
        }
        if epoch <= 1 {
            let mut init = SixRungProof::unactivated();
            init.canonical = false;
            init.backfilling = backfilling;
            init.verdict_reason =
                "Initial character birth (E1) establishes a starting compass rather than a maturation claim."
                    .to_owned();
            for r in &mut init.rungs {
                r.state = RungState::NotObserved;
                r.detail = "Initial character birth (E1) — no post-revision weight delta yet."
                    .to_owned();
            }
            return init;
        }
        if !weights_moved {
            if let Some(prev) = &character.previous {
                if let Ok(prev_num) = prev.numerical_digest(contract) {
                    if prev_num != character.numerical {
                        weights_moved = true;
                    } else {
                        metadata_rewrap_only = true;
                    }
                }
            }
        }
        if !weights_moved {
            if let Some(e1_num) = e1_numerical.as_deref() {
                if e1_num != character.numerical {
                    weights_moved = true;
                } else {
                    metadata_rewrap_only = true;
                }
            }
        }
        let active_epoch_eligible = epoch > 1
            && weights_moved
            && !current_epoch_rolled_back
            && !current_epoch_restored_epoch1
            && !current_matches_epoch1;

        let rung1_state = if active_epoch_eligible {
            RungState::Verified
        } else if metadata_rewrap_only || (epoch > 1 && current_matches_epoch1) {
            RungState::Failed
        } else {
            RungState::NotObserved
        };
        let rung1 = RungStatus {
            number: 1,
            title: "Weights Moved",
            state: rung1_state,
            detail: if rung1_state == RungState::Verified {
                "Canonical sparse weights (U, c, b, W, V) changed relative to a prior epoch."
                    .to_owned()
            } else if rung1_state == RungState::Failed {
                "Failed — wrapper hash changed across epochs, but canonical numerical weights remained identical."
                    .to_owned()
            } else {
                "Not yet evidenced / unrun — no distinct weight digest recorded beyond initial activation."
                    .to_owned()
            },
        };

        // Rung 2: Needle Shifted (forward inclination outputs moved on a recorded or compared input)
        let mut needle_shifted = false;
        if active_epoch_eligible {
            if let Some(e1_base) = &character.epoch1_baseline {
                if contract.outputs.iter().any(|ax| {
                    let a = e1_base.outputs.get(&ax.id).map(|o| o.value);
                    let b = character.baseline.outputs.get(&ax.id).map(|o| o.value);
                    matches!((a, b), (Some(va), Some(vb)) if (vb - va).abs() >= 1e-4_f64)
                }) {
                    needle_shifted = true;
                }
            }
        }
        let active_candidate = super::find_adoption(self.records("adoptions"), &self.persona, epoch)
            .and_then(|rec| {
                super::adoption_body(rec)["candidate"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            });
        // Only real weight-revision comparisons (`candidate` vs `active`) matching the active epoch's
        // candidate (when known) may evidence Rung 2 or Rung 4.
        let own_assessments: Vec<&Value> = self
            .snapshot
            .assessments
            .iter()
            .map(Arc::as_ref)
            .filter(|r| {
                r["owner"] == self.persona
                    && match r["kind"].as_str() {
                        Some("contextual_response" | "current_character") => false,
                        None | Some("candidate_revision") => true,
                        Some(_) => false,
                    }
                    && active_candidate
                        .as_deref()
                        .is_none_or(|cand| r["candidate"].as_str() == Some(cand))
            })
            .collect();
        if !needle_shifted && active_epoch_eligible {
            'assess_needle: for rec in &own_assessments {
                for case in rec["cases"].as_array().into_iter().flatten() {
                    let arms = case["arms"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    let active_arm = arms.iter().find(|a| a["arm"].as_str() == Some("active"));
                    let candidate_arm =
                        arms.iter().find(|a| a["arm"].as_str() == Some("candidate"));
                    if let (Some(a0), Some(a1)) = (active_arm, candidate_arm) {
                        if let (Some(o0), Some(o1)) =
                            (a0["outputs"].as_object(), a1["outputs"].as_object())
                        {
                            if o0.iter().any(|(k, v0)| {
                                v0.as_f64()
                                    .zip(o1.get(k).and_then(Value::as_f64))
                                    .is_some_and(|(x, y)| (x - y).abs() > 1e-9_f64)
                            }) {
                                needle_shifted = true;
                                break 'assess_needle;
                            }
                        }
                    }
                }
            }
        }
        let rung2_state = if needle_shifted {
            RungState::Verified
        } else if rung1_state == RungState::Failed {
            RungState::Failed
        } else if active_epoch_eligible {
            RungState::MissingEvidence
        } else {
            RungState::NotObserved
        };
        let rung2 = RungStatus {
            number: 2,
            title: "Needle Shifted",
            state: rung2_state,
            detail: if needle_shifted {
                "Forward inclination outputs shifted measurably between compared models on a shared input."
                    .to_owned()
            } else if rung1_state == RungState::Failed {
                "Failed — inner numerical weights did not change, so no compass needle can shift."
                    .to_owned()
            } else if active_epoch_eligible {
                "Missing evidence on baseline (0.00, known=0) — contextual inputs or assessments are needed to verify conditional needle shifts."
                    .to_owned()
            } else {
                "Not yet evidenced / unrun — no forward inclination delta observed."
                    .to_owned()
            },
        };

        // Rung 3: Reached Live Desk (adopted revised package actually supplied to an accepted live decision)
        let mut live_desk_count = 0usize;
        if active_epoch_eligible {
            for d in &self.character_decisions {
                if d["actor"] != self.persona || !d["character_use"].is_string() {
                    continue;
                }
                if latest_switch_invocation
                    .as_deref()
                    .is_some_and(|inv| d["invocation"].as_str() == Some(inv))
                {
                    continue;
                }
                let accepted_ts = d["accepted"].as_i64().unwrap_or(0);
                if latest_switch_created.is_none_or(|sw| accepted_ts >= sw) {
                    live_desk_count += 1;
                }
            }
        }
        let reached_live_desk = active_epoch_eligible && live_desk_count > 0;
        let rung3 = RungStatus {
            number: 3,
            title: "Reached Live Desk",
            state: if reached_live_desk {
                RungState::Verified
            } else {
                RungState::NotObserved
            },
            detail: if reached_live_desk {
                format!(
                    "Epoch {epoch} package was supplied to {} accepted live {}.",
                    live_desk_count,
                    if live_desk_count == 1 { "decision" } else { "decisions" }
                )
            } else if current_epoch_rolled_back {
                format!(
                    "Not observed — Epoch {epoch} adoption was rolled back and cannot satisfy live-desk proof."
                )
            } else if !weights_moved || current_matches_epoch1 {
                format!(
                    "Not observed — Epoch {epoch} did not move canonical numerical weights relative to Epoch 1."
                )
            } else {
                format!(
                    "Not observed — Epoch {epoch} is active, but no accepted live decision with character_use is recorded after adoption."
                )
            },
        };

        // Rung 4: Diverged Blind (completed matched blind twin trial where candidate vs active
        // responses diverged under a real weight revision, including remaining_uncertainty)
        let mut diverged_blind = false;
        let mut completed_trials = 0usize;
        if active_epoch_eligible {
            'assess_blind: for rec in &own_assessments {
                if rec["completed"] != true || rec["interruption"].is_string() {
                    continue;
                }
                completed_trials += 1;
                for case in rec["cases"].as_array().into_iter().flatten() {
                    let arms = case["arms"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    let active_arm = arms.iter().find(|a| a["arm"].as_str() == Some("active"));
                    let candidate_arm =
                        arms.iter().find(|a| a["arm"].as_str() == Some("candidate"));
                    if let (Some(a0), Some(a1)) = (active_arm, candidate_arm) {
                        let r0 = &a0["response"];
                        let r1 = &a1["response"];
                        if r0.is_object()
                            && r1.is_object()
                            && (s(r0, "judgment").trim() != s(r1, "judgment").trim()
                                || s(r0, "proposed_action").trim() != s(r1, "proposed_action").trim()
                                || s(r0, "communication").trim() != s(r1, "communication").trim()
                                || s(r0, "remaining_uncertainty").trim()
                                    != s(r1, "remaining_uncertainty").trim())
                        {
                            diverged_blind = true;
                            break 'assess_blind;
                        }
                    }
                }
            }
        }
        let rung4_state = if diverged_blind {
            RungState::Verified
        } else if completed_trials > 0 {
            RungState::NotObserved
        } else {
            RungState::Unrun
        };
        let rung4 = RungStatus {
            number: 4,
            title: "Diverged Blind",
            state: rung4_state,
            detail: if diverged_blind {
                "Completed matched blind twin arms diverged on a shared frozen scenario (divergence alone does not prove craft improvement)."
                    .to_owned()
            } else if completed_trials > 0 {
                "Completed blind comparison ran, but structured responses did not diverge."
                    .to_owned()
            } else {
                "Unrun — no completed matched blind trial exists for this revision."
                    .to_owned()
            },
        };

        // Rung 5: Craft Improved & Rung 6: Carried to New Frontier
        let mut craft_improved = false;
        let mut craft_regressed = current_epoch_rolled_back;
        let mut carried_new_frontier = false;
        let mut frontier_regressed = false;
        let mut skipped_rolled_back_follow_ups = 0usize;
        let mut supported_works: BTreeSet<String> = BTreeSet::new();
        for q in self
            .records("development")
            .iter()
            .filter(|q| q["body"]["owner"] == self.persona)
        {
            let body = &q["body"];
            let origin_work = {
                let ow = s(body, "origin_work");
                if ow.is_empty() {
                    s(body, "work")
                } else {
                    ow
                }
            };
            for fu in body["follow_ups"].as_array().into_iter().flatten() {
                let disp = fu["disposition"].as_str().unwrap_or("");
                let has_outcome = fu["observation"]["outcome"]
                    .as_str()
                    .is_some_and(|o| !o.trim().is_empty());
                let is_regressed = matches!(disp, "regressed" | "refuted" | "contrary");
                let is_positive = matches!(disp, "supported" | "confirmed" | "consistent");
                if !has_outcome || (!is_positive && !is_regressed) {
                    continue;
                }
                let fu_adoption_dec = fu["observation"]["adoption"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or("");
                let fu_transition = fu["observation"]["numerical_comparison"]["transition"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or("");
                let fu_epoch = fu["observation"]["numerical_comparison"]["epoch"]
                    .as_u64()
                    .or_else(|| fu["observation"]["epoch"].as_u64())
                    .or_else(|| fu["epoch"].as_u64())
                    .or_else(|| {
                        if fu_adoption_dec.is_empty() {
                            return None;
                        }
                        body["adoptions"]
                            .as_array()?
                            .iter()
                            .find(|a| a["decision"].as_str() == Some(fu_adoption_dec))
                            .and_then(|a| a["epoch"].as_u64())
                    });
                let fu_rolled_back = fu_epoch.is_some_and(|ep| rolled_back_epochs.contains(&ep))
                    || (!fu_adoption_dec.is_empty()
                        && rolled_back_refs.contains(fu_adoption_dec))
                    || (!fu_transition.is_empty() && rolled_back_refs.contains(fu_transition));
                if fu_rolled_back {
                    skipped_rolled_back_follow_ups += 1;
                    continue;
                }
                let dec_work = s(&fu["observation"], "decision_work");
                if is_regressed && fu_epoch.is_none_or(|ep| ep == epoch) {
                    craft_regressed = true;
                    if !origin_work.is_empty() && !dec_work.is_empty() && dec_work != origin_work {
                        frontier_regressed = true;
                    }
                    continue;
                }
                if !active_epoch_eligible
                    || fu_epoch.is_none_or(|ep| ep <= 1)
                    || fu["observation"]["numerical_comparison"]["numerical_change"] == false
                {
                    continue;
                }
                craft_improved = true;
                let fu_work = s(fu, "work");
                if !dec_work.is_empty() {
                    supported_works.insert(dec_work.to_owned());
                    if !origin_work.is_empty() {
                        if dec_work != origin_work {
                            carried_new_frontier = true;
                        }
                    } else if !fu_work.is_empty() && dec_work != fu_work {
                        carried_new_frontier = true;
                    }
                }
            }
        }
        if supported_works.len() >= 2 {
            carried_new_frontier = true;
        }
        let rung5_state = if craft_regressed {
            RungState::Failed
        } else if craft_improved {
            RungState::Verified
        } else if reached_live_desk {
            RungState::MissingEvidence
        } else {
            RungState::Unrun
        };
        let rung5 = RungStatus {
            number: 5,
            title: "Craft Improved",
            state: rung5_state,
            detail: if craft_regressed {
                "Failed — regression or rollback recorded under this revision.".to_owned()
            } else if craft_improved {
                "Post-adoption follow-up recorded an independent outcome with a supported judgment."
                    .to_owned()
            } else if skipped_rolled_back_follow_ups > 0 {
                "Missing evidence — prior follow-up evidence belonged to a rolled-back epoch and is excluded."
                    .to_owned()
            } else if reached_live_desk {
                "Missing evidence — live turns observed, awaiting canonical verification of follow-ups, delivery acceptances, and peer reviews."
                    .to_owned()
            } else {
                "Unrun — requires an independent post-adoption outcome and craft judgment."
                    .to_owned()
            },
        };
        let rung6_state = if frontier_regressed {
            RungState::Failed
        } else if carried_new_frontier && !craft_regressed {
            RungState::Verified
        } else {
            RungState::NotObserved
        };
        let rung6 = RungStatus {
            number: 6,
            title: "Carried to New Frontier",
            state: rung6_state,
            detail: if frontier_regressed {
                "Failed — frontier activity recorded regression under this revision.".to_owned()
            } else if rung6_state == RungState::Verified {
                "Post-adoption improvement transferred across a distinct activity / frontier beyond the originating task."
                    .to_owned()
            } else if skipped_rolled_back_follow_ups > 0 {
                "Not observed — prior transfer evidence belonged to a rolled-back epoch and is excluded."
                    .to_owned()
            } else {
                "Not observed — requires evidenced post-adoption transfer on a distinct task or frontier."
                    .to_owned()
            },
        };

        let verdict = if craft_regressed || frontier_regressed {
            Some(StaircaseVerdict::Regression)
        } else if rung1_state == RungState::Failed {
            Some(StaircaseVerdict::NoEffect)
        } else if rung1.is_verified()
            && rung2.is_verified()
            && rung3.is_verified()
            && rung4.is_verified()
            && rung5.is_verified()
        {
            Some(StaircaseVerdict::SupportedBenefit)
        } else {
            Some(StaircaseVerdict::MissingEvidence)
        };

        SixRungProof {
            rungs: [rung1, rung2, rung3, rung4, rung5, rung6],
            verdict,
            verdict_reason: String::new(),
            provider_changed: false,
            initial_birth: false,
            canonical: false,
            loading: false,
            backfilling,
        }
    }

    /// Lens 3: `Revisions & Proof` — Unified 4-stage Revision & Proof arc + Six-Rung Proof
    /// Staircase + Revisions, Development choices, and Blind Twin Trials.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn character_evolution_lens(
        &mut self,
        ui: &mut Ui,
        character: &data::Character,
        epoch: u64,
        proof: &SixRungProof,
        revision_count: usize,
        dev_questions: usize,
        development_count: usize,
        comparison_count: usize,
        recent_activation_indices: &[usize],
        avail_h: f32,
        split: bool,
    ) {
        let p = theme::palette(ui);
        let hue = self.color(&self.persona);

        let _ = dev_questions;
        if let Some(target) = paint_causal_evolution_arc(
            ui,
            epoch,
            development_count,
            comparison_count,
            revision_count,
            proof,
            self.character_tab,
            hue,
            p,
        ) {
            self.character_tab = target;
        }
        ui.add_space(5.0_f32);
        paint_six_rung_staircase(ui, proof, p);
        ui.add_space(6.0_f32);
        design::divider_h(ui);
        ui.add_space(6.0_f32);

        match self.character_tab {
            7 => {
                if split {
                    self.comparisons(ui);
                } else {
                    let pane_w = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2(pane_w, avail_h.max(380.0_f32)),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_min_width(pane_w);
                            self.comparisons(ui);
                        },
                    );
                }
            }
            3 => {
                if split {
                    self.character_revisions(ui, character);
                } else {
                    let pane_w = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2(pane_w, avail_h.max(380.0_f32)),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_min_width(pane_w);
                            self.character_revisions(ui, character);
                        },
                    );
                }
            }
            4 => self.character_development(ui, split),
            _ => {
                // Unified Causal Overview
                let mut open_ref: Option<String> = None;
                let mut jump_tab: Option<usize> = None;
                let mut open_gen_ref: Option<String> = None;
                let scroll_id = egui::Id::new(("mind-evolution-overview", &self.persona));
                let max_h = ui.available_height().max(120.0_f32);
                scroll_or_inline_with_fade(
                    ui,
                    scroll_id,
                    split,
                    Some(max_h),
                    p,
                    |ui| {
                        // 1. Active Development Question Highlight
                        let questions: Vec<Value> = self
                            .records("development")
                            .iter()
                            .filter(|q| q["body"]["owner"] == self.persona)
                            .cloned()
                            .collect();
                        let rollback_dev_ids: BTreeSet<String> = self
                            .records("adoptions")
                            .iter()
                            .filter_map(|rec| {
                                let b = super::adoption_body(rec);
                                if b["owner"].as_str() != Some(self.persona.as_str()) {
                                    return None;
                                }
                                let is_rb = b["transition"].as_str() == Some("rollback")
                                    || b["status"].as_str() == Some("rolled_back")
                                    || b["superseded_by_adoption"]
                                        .as_str()
                                        .is_some_and(|v| !v.trim().is_empty());
                                if !is_rb {
                                    return None;
                                }
                                b["development"]
                                    .as_str()
                                    .and_then(|d| d.strip_prefix("development:"))
                                    .and_then(|rest| rest.split('@').next())
                                    .filter(|id| !id.is_empty())
                                    .map(str::to_owned)
                            })
                            .collect();
                        let question_has_rollback = |q: &Value| {
                            q["body"]["rollbacks"]
                                .as_array()
                                .is_some_and(|arr| !arr.is_empty())
                                || rollback_dev_ids.contains(s(&q["reference"], "id"))
                        };
                        let featured_question = questions
                            .iter()
                            .find(|q| question_has_rollback(q))
                            .or_else(|| questions.first());
                        if let Some(q) = featured_question {
                            let body = &q["body"];
                            let detail = &body["interpretation"];
                            let q_text = s(detail, "question");
                            let disp = detail["disposition"].as_str().unwrap_or("investigating");
                            let disp_hue = disposition_color(disp, p);
                            let has_rollbacks = question_has_rollback(q);
                            let q_id = s(&q["reference"], "id");
                            let q_ref = format!("development:{q_id}@{}", q["reference"]["revision"]);
                            card(ui)
                                .inner_margin(egui::Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                                        eyebrow(ui, "Active investigation question");
                                        theme::badge(ui, &title(disp), disp_hue);
                                        if has_rollbacks {
                                            theme::badge(
                                                ui,
                                                "Rollback Cord",
                                                ROLLBACK_CORAL_CRIMSON,
                                            );
                                        }
                                        if questions.len() > 1 {
                                            ui.small(format!("+{} more", questions.len() - 1));
                                        }
                                        if ui.small_button("Question history…").clicked() {
                                            self.question_history.open(
                                                ui.ctx(),
                                                &self.root,
                                                q_ref,
                                                q_text.to_owned(),
                                            );
                                        }
                                        if ui.small_button("All choices →").clicked() {
                                            jump_tab = Some(4);
                                        }
                                    });
                                    ui.add_space(3.0_f32);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(q_text, 13.0_f32).color(p.text),
                                        )
                                        .wrap(),
                                    );
                                });
                            ui.add_space(6.0_f32);
                        }

                        // 2. Featured Matched Behavioral Comparison (compact strip when empty so Epoch Trail fits above fold)
                        if comparison_count == 0 {
                            card(ui)
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 2.0_f32);
                                        eyebrow(ui, "Blind twin trials");
                                        ui.label(
                                            RichText::new("No recorded matched behavioral trial yet")
                                                .size(12.0_f32)
                                                .color(p.muted),
                                        )
                                        .on_hover_text(
                                            "Matched blind twin trials compare two character conditions on the exact same frozen scenario before adoption.",
                                        );
                                    });
                                });
                            ui.add_space(6.0_f32);
                        } else {
                            ui.horizontal(|ui| {
                                eyebrow(ui, "Latest matched behavioral proof");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if comparison_count > 1
                                            && ui
                                                .link(format!("All {comparison_count} comparisons →"))
                                                .clicked()
                                        {
                                            jump_tab = Some(7);
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0_f32);
                            self.comparisons_featured(ui, 1);
                            ui.add_space(8.0_f32);
                        }

                        // 3. Epoch Activation Trail Summary
                        if !recent_activation_indices.is_empty() {
                            ui.horizontal(|ui| {
                                eyebrow(ui, "Epoch activation trail");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.link("Full revision history →").clicked() {
                                            jump_tab = Some(3);
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0_f32);
                            for &ev_idx in recent_activation_indices {
                                let Some(ev) = self.events.get(ev_idx) else {
                                    continue;
                                };
                                let b = &ev["body"];
                                let reference = format!("experience:event-{}@1", ev["event"]);
                                let ev_epoch = b["epoch"].as_u64().unwrap_or(0);
                                let adoption = super::find_adoption(
                                    self.records("adoptions"),
                                    &self.persona,
                                    ev_epoch,
                                );
                                let kind_lbl = if b["choice"]["kind"] == "rollback" {
                                    "Rollback"
                                } else if b["epoch"] == 1 {
                                    "Initial activation"
                                } else {
                                    "Adopted activation"
                                };
                                let is_rollback = kind_lbl == "Rollback";
                                let ev_frame = card(ui)
                                    .fill(if is_rollback {
                                        p.wash(ROLLBACK_CORAL_CRIMSON)
                                    } else {
                                        p.panel
                                    })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if is_rollback {
                                            p.border_for(ROLLBACK_CORAL_CRIMSON)
                                        } else {
                                            p.border
                                        },
                                    ))
                                    .inner_margin(egui::Margin {
                                        left: if is_rollback { 12 } else { 10 },
                                        right: 10,
                                        top: 8,
                                        bottom: 8,
                                    })
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal_wrapped(|ui| {
                                            theme::badge(
                                                ui,
                                                &format!("Epoch {}", b["epoch"]),
                                                match kind_lbl {
                                                    "Rollback" => ROLLBACK_CORAL_CRIMSON,
                                                    "Adopted activation" => ADOPTION_ANTIQUE_BRASS,
                                                    _ => TEAL,
                                                },
                                            );
                                            ui.label(
                                                design::semibold(kind_lbl, 14.0_f32).color(p.text),
                                            );
                                            if let Some(adoption) = adoption {
                                                super::paint_adoption_status_badge(
                                                    ui, adoption, p,
                                                );
                                            }
                                            ui.small(time_label(
                                                ev["created"].as_i64().unwrap_or(0),
                                            ));
                                        });
                                        if let Some(reason) = b["choice"]["reason"].as_str() {
                                            document::message_markdown(ui, reason);
                                        }
                                        let wrapper_hash = s(b, "model");
                                        let weight_digest = b["numerical"]
                                            .as_str()
                                            .map(str::trim)
                                            .filter(|d| !d.is_empty())
                                            .or_else(|| {
                                                (wrapper_hash == character.baseline.model
                                                    && !character.numerical.is_empty())
                                                .then_some(character.numerical.as_str())
                                            });
                                        let (diff_lbl, diff_tone) =
                                            match b["numerical_change"].as_bool() {
                                                Some(true) => (
                                                    "Out Δ input-dependent · weights moved",
                                                    TEAL,
                                                ),
                                                Some(false) => {
                                                    ("Out Δ 0 · metadata rewrap", p.amber)
                                                }
                                                None => ("Output diff input-dependent", p.muted),
                                            };
                                        ui.add_space(3.0_f32);
                                        paint_identity_triptych(
                                            ui,
                                            wrapper_hash,
                                            weight_digest,
                                            diff_lbl,
                                            diff_tone,
                                            None,
                                            p,
                                        );
                                        if is_rollback {
                                            ui.add_space(2.0_f32);
                                            ui.label(
                                                RichText::new(
                                                    "Rollback preserved memories, commitments, and sleeping stops intact.",
                                                )
                                                .size(10.5_f32)
                                                .color(p.muted),
                                            );
                                        }
                                        if let Some(adoption) = adoption {
                                            super::paint_adoption_details(
                                                ui,
                                                adoption,
                                                p,
                                                &mut open_ref,
                                            );
                                        }
                                        ui.add_space(3.0_f32);
                                        ui.horizontal_wrapped(|ui| {
                                            if ui.small_button("Inspect later decisions").clicked()
                                            {
                                                open_gen_ref = Some(reference.clone());
                                            }
                                            if ui.small_button("Open event ↗").clicked() {
                                                open_ref = Some(reference);
                                            }
                                        });
                                    });
                                if is_rollback {
                                    let r = ev_frame.response.rect.shrink(1.0_f32);
                                    if r.height() > 14.0_f32 {
                                        ui.painter().line_segment(
                                            [
                                                r.left_top() + egui::vec2(1.5_f32, 6.0_f32),
                                                r.left_bottom() + egui::vec2(1.5_f32, -6.0_f32),
                                            ],
                                            Stroke::new(2.5_f32, p.ink(ROLLBACK_CORAL_CRIMSON)),
                                        );
                                    }
                                }
                                ui.add_space(5.0_f32);
                            }
                        }

                        // 4. Level-2 Organ Evolution Proposals (Homeostasis RFCs)
                        if !self.fabric.pending_proposals.is_empty() {
                            let persona_id = self.persona.as_str();
                            let mut matching_indices: Vec<usize> = Vec::new();
                            let mut other_indices: Vec<usize> = Vec::new();
                            for (idx, prop) in self.fabric.pending_proposals.iter().enumerate() {
                                if prop.actor == persona_id {
                                    matching_indices.push(idx);
                                } else {
                                    other_indices.push(idx);
                                }
                            }
                            ui.add_space(4.0_f32);
                            card(ui)
                                .inner_margin(egui::Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                        eyebrow(
                                            ui,
                                            "Level-2 Organ Evolution Proposals (Homeostasis RFCs)",
                                        );
                                        if !matching_indices.is_empty() {
                                            design::pill_tag(
                                                ui,
                                                &format!(
                                                    "{} for this persona",
                                                    matching_indices.len()
                                                ),
                                                p.amber,
                                                false,
                                                false,
                                            );
                                        }
                                        if !other_indices.is_empty() {
                                            design::pill_tag(
                                                ui,
                                                &counted(
                                                    other_indices.len() as u64,
                                                    "other persona",
                                                    "other personas",
                                                ),
                                                p.muted,
                                                false,
                                                false,
                                            );
                                        }
                                    });
                                    ui.add_space(2.0_f32);
                                    ui.label(
                                        RichText::new(
                                            "Recorded host/organ RFC log — 18→12 numerical persona weights remain invariant",
                                        )
                                        .size(10.5_f32)
                                        .color(p.muted),
                                    );
                                    if !matching_indices.is_empty() {
                                        ui.add_space(5.0_f32);
                                        for (row_idx, &idx) in matching_indices.iter().enumerate() {
                                            let prop = &self.fabric.pending_proposals[idx];
                                            if row_idx > 0 {
                                                ui.add_space(4.0_f32);
                                            }
                                            let inv_lbl = if prop.organ_switch_invariant {
                                                format!(
                                                    "{}→{} invariant · {}",
                                                    prop.input_axes,
                                                    prop.output_axes,
                                                    short_digest(&prop.model_numerical_digest)
                                                )
                                            } else {
                                                format!(
                                                    "{}→{} invariant unverified",
                                                    prop.input_axes, prop.output_axes
                                                )
                                            };
                                            let inv_tone = if prop.organ_switch_invariant {
                                                TEAL
                                            } else {
                                                ROLLBACK_CORAL_CRIMSON
                                            };
                                            let inv_tip = format!(
                                                "Contract: {}\nModel wrapper: {}\nNumerical digest: {}",
                                                prop.feature_contract_digest,
                                                prop.model_digest,
                                                prop.model_numerical_digest
                                            );
                                            let row_resp = egui::Frame::new()
                                                .fill(p.wash(p.amber))
                                                .stroke(Stroke::new(
                                                    1.0_f32,
                                                    p.border_for(p.amber),
                                                ))
                                                .corner_radius(6)
                                                .inner_margin(egui::Margin::symmetric(8, 5))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            egui::vec2(6.0_f32, 2.0_f32);
                                                        design::pill_tag(
                                                            ui,
                                                            prop.rfc_id.as_str(),
                                                            p.amber,
                                                            true,
                                                            false,
                                                        );
                                                        design::pill_tag(
                                                            ui,
                                                            &title(prop.trigger_kind.as_str()),
                                                            p.blue,
                                                            false,
                                                            false,
                                                        );
                                                        design::pill_tag(
                                                            ui,
                                                            &inv_lbl,
                                                            inv_tone,
                                                            false,
                                                            false,
                                                        )
                                                        .on_hover_text(inv_tip);
                                                        ui.label(
                                                            RichText::new(
                                                                prop.source_organ.as_str(),
                                                            )
                                                            .monospace()
                                                            .size(10.5_f32)
                                                            .color(p.muted),
                                                        );
                                                        if prop.created_unix > 0 {
                                                            ui.small(time_label(prop.created_unix));
                                                        }
                                                    });
                                                    ui.add_space(2.0_f32);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(
                                                                prop.proposed_action.as_str(),
                                                            )
                                                            .size(theme::SMALL_TEXT)
                                                            .color(p.text),
                                                        )
                                                        .wrap(),
                                                    );
                                                    if !prop.evidence_event_seqs.is_empty() {
                                                        ui.add_space(2.0_f32);
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.spacing_mut().item_spacing =
                                                                egui::vec2(4.0_f32, 2.0_f32);
                                                            ui.label(
                                                                RichText::new("Friction evidence:")
                                                                    .size(10.0_f32)
                                                                    .color(p.muted),
                                                            );
                                                            for &seq in
                                                                prop.evidence_event_seqs.iter().take(6)
                                                            {
                                                                let ev_ref = format!(
                                                                    "experience:event-{seq}@1"
                                                                );
                                                                if ui
                                                                    .small_button(format!(
                                                                        "#{seq}"
                                                                    ))
                                                                    .on_hover_text(&ev_ref)
                                                                    .clicked()
                                                                {
                                                                    open_ref = Some(ev_ref);
                                                                }
                                                            }
                                                            if prop.evidence_event_seqs.len() > 6 {
                                                                ui.small(format!(
                                                                    "+{} more",
                                                                    prop.evidence_event_seqs.len()
                                                                        - 6
                                                                ));
                                                            }
                                                        });
                                                    }
                                                })
                                                .response;
                                            if !prop.rationale.trim().is_empty() {
                                                row_resp.on_hover_text(prop.rationale.as_str());
                                            }
                                        }
                                    }
                                    if !other_indices.is_empty() {
                                        ui.add_space(5.0_f32);
                                        ui.label(
                                            RichText::new(format!(
                                                "Other personas’ proposals ({}):",
                                                other_indices.len()
                                            ))
                                            .size(10.5_f32)
                                            .color(p.muted),
                                        );
                                        ui.add_space(3.0_f32);
                                        for (row_idx, &idx) in
                                            other_indices.iter().take(4).enumerate()
                                        {
                                            let prop = &self.fabric.pending_proposals[idx];
                                            if row_idx > 0 {
                                                ui.add_space(3.0_f32);
                                            }
                                            let actor_lbl = if prop.actor.trim().is_empty() {
                                                String::new()
                                            } else {
                                                self.label(&prop.actor).to_owned()
                                            };
                                            let inv_lbl = if prop.organ_switch_invariant {
                                                format!(
                                                    "{}→{} invariant · {}",
                                                    prop.input_axes,
                                                    prop.output_axes,
                                                    short_digest(&prop.model_numerical_digest)
                                                )
                                            } else {
                                                format!(
                                                    "{}→{} invariant unverified",
                                                    prop.input_axes, prop.output_axes
                                                )
                                            };
                                            let row_resp = egui::Frame::new()
                                                .fill(p.panel)
                                                .stroke(Stroke::new(0.85_f32, p.hairline))
                                                .corner_radius(6)
                                                .inner_margin(egui::Margin::symmetric(8, 4))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            egui::vec2(6.0_f32, 2.0_f32);
                                                        design::pill_tag(
                                                            ui,
                                                            prop.rfc_id.as_str(),
                                                            p.muted,
                                                            true,
                                                            false,
                                                        );
                                                        if !actor_lbl.is_empty() {
                                                            design::pill_tag(
                                                                ui,
                                                                actor_lbl.as_str(),
                                                                self.color(&prop.actor),
                                                                false,
                                                                false,
                                                            );
                                                        }
                                                        design::pill_tag(
                                                            ui,
                                                            &title(prop.trigger_kind.as_str()),
                                                            p.muted,
                                                            false,
                                                            false,
                                                        );
                                                        design::pill_tag(
                                                            ui,
                                                            &inv_lbl,
                                                            if prop.organ_switch_invariant {
                                                                TEAL
                                                            } else {
                                                                ROLLBACK_CORAL_CRIMSON
                                                            },
                                                            false,
                                                            false,
                                                        );
                                                        ui.label(
                                                            RichText::new(
                                                                prop.source_organ.as_str(),
                                                            )
                                                            .monospace()
                                                            .size(10.5_f32)
                                                            .color(p.muted),
                                                        );
                                                        if prop.created_unix > 0 {
                                                            ui.small(time_label(prop.created_unix));
                                                        }
                                                    });
                                                    ui.add_space(2.0_f32);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(
                                                                prop.proposed_action.as_str(),
                                                            )
                                                            .size(theme::SMALL_TEXT)
                                                            .color(p.text),
                                                        )
                                                        .wrap(),
                                                    );
                                                    if !prop.evidence_event_seqs.is_empty() {
                                                        ui.add_space(2.0_f32);
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.spacing_mut().item_spacing =
                                                                egui::vec2(4.0_f32, 2.0_f32);
                                                            for &seq in
                                                                prop.evidence_event_seqs.iter().take(4)
                                                            {
                                                                let ev_ref = format!(
                                                                    "experience:event-{seq}@1"
                                                                );
                                                                if ui
                                                                    .small_button(format!(
                                                                        "#{seq}"
                                                                    ))
                                                                    .on_hover_text(&ev_ref)
                                                                    .clicked()
                                                                {
                                                                    open_ref = Some(ev_ref);
                                                                }
                                                            }
                                                        });
                                                    }
                                                })
                                                .response;
                                            if !prop.rationale.trim().is_empty() {
                                                row_resp.on_hover_text(prop.rationale.as_str());
                                            }
                                        }
                                        if other_indices.len() > 4 {
                                            ui.add_space(2.0_f32);
                                            ui.label(
                                                RichText::new(format!(
                                                    "+{} more proposals for other personas",
                                                    other_indices.len() - 4
                                                ))
                                                .size(10.5_f32)
                                                .color(p.muted),
                                            );
                                        }
                                    }
                                });
                            ui.add_space(6.0_f32);
                        }
                    },
                );
                if let Some(reference) = open_gen_ref {
                    self.open_generation(ui.ctx(), self.persona.clone(), reference, None);
                } else if let Some(reference) = open_ref {
                    self.open_resource(ui.ctx(), reference);
                } else if let Some(tab) = jump_tab {
                    self.character_tab = tab;
                }
            }
        }
    }

    fn character_development(&mut self, ui: &mut Ui, split: bool) {
        let scope = (self.persona.clone(), self.work.clone());
        if self.development_scope != scope {
            self.development_scope = scope;
            self.development_anchor.clear();
        }
        let p = theme::palette(ui);
        let max_h = ui.available_height().max(120.0_f32);
        let scroll_id = egui::Id::new((
            "character-development",
            &self.persona,
            &self.work,
            &self.development_anchor,
            self.development_filter,
            self.development_all_work,
        ));
        scroll_or_inline_with_fade(ui, scroll_id, split, Some(max_h), p, |ui| {
            self.character_development_contents(ui);
        });
    }

    fn character_development_contents(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let mut questions: Vec<_> = self
            .records("development")
            .iter()
            .filter(|q| q["body"]["owner"] == self.persona)
            .cloned()
            .collect();
        // Keep rollback-bearing questions first so Rollback Cords and follow-ups sit above the fold.
        questions.sort_by_key(|q| {
            q["body"]["rollbacks"]
                .as_array()
                .is_none_or(Vec::is_empty)
        });
        section(ui, "Development questions", &format!("{}", questions.len()));
        if questions.is_empty() {
            card(ui).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.weak("This persona has not opened a development question.");
            });
        }
        for question in questions {
            let body = &question["body"];
            let detail = &body["interpretation"];
            let id = s(&question["reference"], "id");
            let reference = format!("development:{id}@{}", question["reference"]["revision"]);
            let text = s(detail, "question");
            let closed = matches!(
                detail["disposition"].as_str(),
                Some("closed_no_change" | "closed" | "no_change")
            );
            let follow_ups = body["follow_ups"].as_array().map_or(0, Vec::len);
            let has_rollbacks = body["rollbacks"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty());
            let practice = body["disposition_subject"]["kind"] == "practice_application";
            let disp_raw = detail["disposition"].as_str().unwrap_or("");
            let disp_hue = disposition_color(disp_raw, p);
            let disposition = detail["disposition"].as_str().map(|s| match (practice, s) {
                (true, "supported") => "Practice supported".to_owned(),
                (true, _) => "Practice observed".to_owned(),
                _ => title(s),
            });
            ui.push_id(&reference, |ui| {
                let frame = card(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        if let Some(status) = &disposition {
                            theme::badge(ui, status, disp_hue);
                        }
                        if closed
                            && !matches!(
                                disposition.as_deref(),
                                Some("Closed" | "Closed no change")
                            )
                        {
                            theme::badge(ui, "Closed", theme::ACCENT);
                        }
                        if has_rollbacks {
                            theme::badge(ui, "Rollback Cord", ROLLBACK_CORAL_CRIMSON);
                        }
                        if follow_ups > 0 {
                            theme::badge(
                                ui,
                                &counted(follow_ups as u64, "follow-up", "follow-ups"),
                                PURPLE,
                            );
                        }
                    });
                    ui.add_space(4.0_f32);
                    let heading = if has_rollbacks {
                        text.trim().to_owned()
                    } else {
                        document::excerpt(
                            text,
                            if ui.available_width() < 510.0_f32 { 54 } else { 88 },
                        )
                    };
                    let heading_matches_body = heading.trim() == text.trim();
                    // CollapsingHeader's default single-line text otherwise widens the entire scroll area.
                    let wrap = (ui.available_width()
                        - ui.spacing().indent
                        - 2.0_f32 * ui.spacing().button_padding.x)
                        .max(1.0_f32);
                    let heading = egui::WidgetText::from(
                        design::semibold(heading, 14.0_f32).color(p.text),
                    )
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Wrap),
                            wrap,
                            egui::TextStyle::Button,
                        );
                    egui::CollapsingHeader::new(heading)
                        .id_salt("question")
                        .default_open(has_rollbacks)
                        .show(ui, |ui| {
                            if !heading_matches_body {
                                document::message_markdown(ui, text);
                            }
                            if let Some(status) = &disposition {
                                ui.horizontal_wrapped(|ui| {
                                    ui.small("Recorded disposition");
                                    theme::badge(ui, status, disp_hue);
                                    if let Some(call) = body["origin_decision"].as_str() {
                                        if ui.link("Opening decision").clicked() {
                                            self.open_resource(
                                                ui.ctx(),
                                                format!("experience:{call}@1"),
                                            );
                                        }
                                    }
                                });
                            }
                            if closed {
                                if let Some(reason) = body["closure"]["reason"].as_str() {
                                    ui.label(
                                        design::semibold("Closed", theme::SMALL_TEXT)
                                            .color(p.ink(theme::ACCENT)),
                                    );
                                    document::message_markdown(ui, reason);
                                    if let Some(decision) = body["closure"]["decision"].as_str() {
                                        if ui.small_button("Closure decision ↗").clicked() {
                                            self.open_resource(
                                                ui.ctx(),
                                                format!("experience:{decision}@1"),
                                            );
                                        }
                                    }
                                }
                            }
                            if practice {
                                ui.weak("This verdict is about one use of a practice, not changed weights. Trace the question history to check its evidence.");
                            }
                            self.development_follow_ups(ui, &reference, body);
                            if let Some(text) = detail["interpretation"]
                                .as_str()
                                .filter(|t| !t.trim().is_empty())
                            {
                                document::message_markdown(ui, text);
                            }
                            if let Some(text) = detail["prediction"]
                                .as_str()
                                .filter(|t| !t.trim().is_empty())
                            {
                                ui.label(
                                    design::semibold("Prediction", theme::SMALL_TEXT)
                                        .color(p.muted),
                                );
                                document::message_markdown(ui, text);
                            }
                            if let Some(text) = detail["alternatives"]
                                .as_str()
                                .filter(|t| !t.trim().is_empty())
                            {
                                ui.label(
                                    design::semibold(
                                        "Alternative considered",
                                        theme::SMALL_TEXT,
                                    )
                                    .color(p.muted),
                                );
                                document::message_markdown(ui, text);
                            }
                            let non_goals = collect_protected_non_goals(body);
                            if !non_goals.is_empty() {
                                ui.label(
                                    design::semibold("Protected non-goals", theme::SMALL_TEXT)
                                        .color(p.muted),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    for item in &non_goals {
                                        design::pill_tag(ui, item, p.amber, false, false);
                                    }
                                });
                            }
                            let contrary = collect_contrary_evidence(body);
                            if !contrary.is_empty() {
                                ui.label(
                                    design::semibold(
                                        "Retained contrary evidence",
                                        theme::SMALL_TEXT,
                                    )
                                    .color(p.muted),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    for ev in &contrary {
                                        if ui.small_button(ev).clicked() {
                                            self.open_resource(ui.ctx(), ev.clone());
                                        }
                                    }
                                });
                            }
                            if let Some(reviews) = body["candidate_reviews"]
                                .as_array()
                                .filter(|arr| !arr.is_empty())
                            {
                                ui.label(
                                    design::semibold(
                                        format!("Candidate reviews ({})", reviews.len()),
                                        theme::SMALL_TEXT,
                                    )
                                    .color(p.muted),
                                );
                                for rev in reviews {
                                    let r_disp = rev["disposition"].as_str().unwrap_or("");
                                    let r_inner = &rev["review"];
                                    egui::Frame::new()
                                        .fill(p.field)
                                        .stroke(Stroke::new(0.8_f32, p.hairline))
                                        .corner_radius(5)
                                        .inner_margin(egui::Margin::symmetric(8, 5))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.horizontal_wrapped(|ui| {
                                                if !r_disp.is_empty() {
                                                    theme::badge(
                                                        ui,
                                                        &title(r_disp),
                                                        disposition_color(r_disp, p),
                                                    );
                                                }
                                                if let Some(cand) = r_inner["candidate"]
                                                    .as_str()
                                                    .filter(|c| !c.trim().is_empty())
                                                {
                                                    if ui
                                                        .small_button("Candidate ↗")
                                                        .on_hover_text(cand)
                                                        .clicked()
                                                    {
                                                        self.open_resource(
                                                            ui.ctx(),
                                                            cand.to_owned(),
                                                        );
                                                    }
                                                }
                                                if let Some(ass) = r_inner["assessment"]
                                                    .as_str()
                                                    .filter(|a| !a.trim().is_empty())
                                                {
                                                    if ui
                                                        .small_button("Assessment ↗")
                                                        .on_hover_text(ass)
                                                        .clicked()
                                                    {
                                                        self.open_resource(
                                                            ui.ctx(),
                                                            ass.to_owned(),
                                                        );
                                                    }
                                                }
                                                if let Some(dec) = rev["decision"]
                                                    .as_str()
                                                    .filter(|d| !d.trim().is_empty())
                                                {
                                                    let dec_ref = format!("experience:{dec}@1");
                                                    if ui
                                                        .small_button("Decision ↗")
                                                        .on_hover_text(&dec_ref)
                                                        .clicked()
                                                    {
                                                        self.open_resource(ui.ctx(), dec_ref);
                                                    }
                                                }
                                            });
                                            if let Some(reason) = r_inner["reason"]
                                                .as_str()
                                                .filter(|t| !t.trim().is_empty())
                                            {
                                                document::message_markdown(ui, reason);
                                            }
                                            if let Some(scope) = r_inner["scope"]
                                                .as_str()
                                                .filter(|t| !t.trim().is_empty())
                                            {
                                                ui.small(format!("Scope: {scope}"));
                                            }
                                        });
                                    ui.add_space(3.0_f32);
                                }
                            }
                            let revisit = &detail["revisit"];
                            if revisit.is_object() {
                                let cond = revisit["condition"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty());
                                let at_unix = revisit["at_unix"].as_i64().filter(|&ts| ts > 0);
                                let event_kind = revisit["event_kind"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty());
                                let on_events: Vec<&str> = revisit["on_events"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(Value::as_str)
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty())
                                    .collect();
                                let revisit_work = revisit["work"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty());
                                if cond.is_some()
                                    || at_unix.is_some()
                                    || event_kind.is_some()
                                    || !on_events.is_empty()
                                    || revisit_work.is_some()
                                {
                                    let label = if closed {
                                        "Previous revisit trigger"
                                    } else {
                                        "Revisit trigger"
                                    };
                                    ui.label(
                                        design::semibold(label, theme::SMALL_TEXT).color(p.muted),
                                    );
                                    if let Some(condition) = cond {
                                        document::message_markdown(ui, condition);
                                    }
                                    if at_unix.is_some()
                                        || event_kind.is_some()
                                        || !on_events.is_empty()
                                        || revisit_work.is_some()
                                    {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing =
                                                egui::vec2(5.0_f32, 3.0_f32);
                                            if let Some(ts) = at_unix {
                                                design::pill_tag(
                                                    ui,
                                                    &format!("At {}", time_label(ts)),
                                                    p.blue,
                                                    false,
                                                    false,
                                                );
                                            }
                                            if let Some(ek) = event_kind {
                                                design::pill_tag(
                                                    ui,
                                                    &format!("Event: {ek}"),
                                                    PURPLE,
                                                    false,
                                                    false,
                                                );
                                            }
                                            for ek in on_events {
                                                design::pill_tag(
                                                    ui,
                                                    &format!("On: {ek}"),
                                                    PURPLE,
                                                    false,
                                                    false,
                                                );
                                            }
                                            if let Some(raw_w) = revisit_work {
                                                let wid = raw_w
                                                    .strip_prefix("work:")
                                                    .unwrap_or(raw_w)
                                                    .split('@')
                                                    .next()
                                                    .unwrap_or(raw_w);
                                                let w_name = self.work_name(wid);
                                                if ui
                                                    .link(format!(
                                                        "Work: {}",
                                                        excerpt(&w_name, 52)
                                                    ))
                                                    .on_hover_text(&w_name)
                                                    .clicked()
                                                {
                                                    self.open_home_activity(wid);
                                                }
                                            }
                                        });
                                    }
                                }
                            }
                            for r in detail["evidence"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                            {
                                if ui.small_button(r).clicked() {
                                    self.open_resource(ui.ctx(), r.into());
                                }
                            }
                            ui.horizontal_wrapped(|ui| {
                                if ui.small_button("Open full question").clicked() {
                                    self.open_resource(ui.ctx(), reference.clone());
                                }
                                if ui.small_button("Trace question history…").clicked() {
                                    self.question_history.open(
                                        ui.ctx(),
                                        &self.root,
                                        reference.clone(),
                                        text.to_owned(),
                                    );
                                }
                            });
                        });
                });
                let r = frame.response.rect.shrink(1.0_f32);
                ui.painter().line_segment(
                    [
                        r.left_top() + egui::vec2(1.0_f32, 7.0_f32),
                        r.left_bottom() + egui::vec2(1.0_f32, -7.0_f32),
                    ],
                    Stroke::new(2.5_f32, p.ink(disp_hue)),
                );
            });
            ui.add_space(8.0_f32);
        }
        ui.add_space(12.0_f32);

        ui.horizontal_wrapped(|ui| {
            if ui
                .checkbox(&mut self.development_all_work, "Across all tasks")
                .changed()
            {
                let manual_id = egui::Id::new((
                    "dev-scope-manual",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));
                ui.data_mut(|d| d.insert_temp(manual_id, true));
                self.development_anchor.clear();
            }
            ui.weak(if self.development_all_work {
                "Continuing persona history"
            } else {
                "Selected task only"
            });
        });
        let decisions: Vec<&Value> = self
            .character_decisions
            .iter()
            .rev()
            .filter(|d| {
                d["actor"] == self.persona && (self.development_all_work || d["work"] == self.work)
            })
            .collect();
        if decisions.is_empty() {
            ui.add_space(10.0_f32);
            card(ui).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.weak("No accepted character-maintenance decisions in this scope.");
            });
            return;
        }
        let no_change = decisions
            .iter()
            .filter(|d| d["maintenance"]["kind"] == "no_change")
            .count();
        let weather_refreshes = decisions.iter().filter(|d| is_weather_refresh(d)).count();
        let archive_maint = decisions
            .iter()
            .filter(|d| has_archive_maintenance(d))
            .count();
        let edits = decisions
            .iter()
            .flat_map(|d| d["operations"].as_array().into_iter().flatten())
            .filter(|op| op["tool"] == "persona.patch")
            .count();
        let bindings = decisions
            .iter()
            .filter(|d| matches!(d["next_model"]["kind"].as_str(), Some("activate" | "rollback")))
            .count();
        ui.add_space(10.0_f32);
        card(ui).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let items = [
                (
                    counted(decisions.len() as u64, "accepted decision", "accepted decisions"),
                    self.color(&self.persona),
                ),
                (
                    counted(no_change as u64, "no-change choice", "no-change choices"),
                    p.muted,
                ),
                (
                    format!(
                        "{edits} parameter {}",
                        if edits == 1 { "proposal" } else { "proposals" }
                    ),
                    PURPLE,
                ),
                (
                    format!(
                        "{bindings} model {}",
                        if bindings == 1 { "switch" } else { "switches" }
                    ),
                    TEAL,
                ),
                (
                    counted(
                        weather_refreshes as u64,
                        "weather refresh",
                        "weather refreshes",
                    ),
                    TEAL,
                ),
                (
                    counted(
                        archive_maint as u64,
                        "archive update",
                        "archive updates",
                    ),
                    p.amber,
                ),
            ];
            let columns = if ui.available_width() >= 820.0_f32 { 3 } else { 2 };
            ui.columns(columns, |columns| {
                let count = columns.len();
                for (index, (label, tint)) in items.iter().enumerate() {
                    theme::badge(&mut columns[index % count], label, *tint);
                    columns[index % count].add_space(6.0_f32);
                }
            });
            ui.add_space(6.0_f32);
            ui.weak("Includes initialization. Model switches are accepted activation or rollback choices. Counts describe decisions, not proven craft improvement; appraisals, parameter proposals, blind comparisons, and live outcomes remain distinct gates.");
        });
        ui.add_space(12.0_f32);
        let filter_options: [(usize, &'static str); 6] = [
            (0, "All choices"),
            (1, "No change"),
            (2, "Declared change"),
            (3, "Deferred"),
            (7, "Weather refresh"),
            (8, "Archive maintenance"),
        ];
        if !filter_options
            .iter()
            .any(|(idx, _)| *idx == self.development_filter)
        {
            self.development_filter = 0;
        }
        ui.horizontal_wrapped(|ui| {
            for &(index, label) in &filter_options {
                if ui
                    .selectable_value(&mut self.development_filter, index, label)
                    .changed()
                {
                    self.development_anchor.clear();
                }
            }
        });
        let visible: Vec<&Value> = decisions
            .into_iter()
            .filter(|d| match self.development_filter {
                1 => d["maintenance"]["kind"] == "no_change",
                2 => d["maintenance"]["kind"] == "change",
                3 => d["maintenance"]["kind"] == "defer",
                7 => is_weather_refresh(d),
                8 => has_archive_maintenance(d),
                _ => true,
            })
            .collect();
        const PAGE: usize = 25;
        let mut start = visible
            .iter()
            .position(|d| d["invocation"] == self.development_anchor)
            .unwrap_or(0);
        let range_text = format!(
            "{}–{} of {}",
            if visible.is_empty() { 0 } else { start + 1 },
            (start + PAGE).min(visible.len()),
            counted(
                visible.len() as u64,
                "matching decision",
                "matching decisions",
            )
        );
        let (prev_clicked, next_clicked) =
            design::editorial_pager(ui, &range_text, start > 0, start + PAGE < visible.len());
        if prev_clicked {
            start = start.saturating_sub(PAGE);
            self.development_anchor = if start == 0 {
                String::new()
            } else {
                s(visible[start], "invocation").into()
            };
        } else if next_clicked {
            start += PAGE;
            self.development_anchor = s(visible[start], "invocation").into();
        }
        // Only the visible page is copied before opening a resource can mutate
        // the editor; retaining history does not require laying it all out.
        let page: Vec<Value> = visible
            .iter()
            .skip(start)
            .take(PAGE)
            .map(|d| (*d).clone())
            .collect();
        ui.add_space(8.0_f32);
        ui.vertical(|ui| {
            if page.is_empty() {
                card(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.weak("No accepted choices match this filter.");
                });
            }
            for decision in &page {
                ui.push_id(s(decision, "invocation"), |ui| {
                    let maintenance = &decision["maintenance"];
                    let kind = s(maintenance, "kind");
                    let next = s(&decision["next_model"], "kind");
                    let disp_hue = disposition_color(kind, p);
                    let card_accent = if next == "activate" {
                        ADOPTION_ANTIQUE_BRASS
                    } else if next == "rollback" {
                        ROLLBACK_CORAL_CRIMSON
                    } else {
                        disp_hue
                    };
                    let frame = card(ui).show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            let label = if kind.is_empty() {
                                "Disposition unavailable".into()
                            } else {
                                title(kind)
                            };
                            theme::badge(ui, &label, disp_hue);
                            match next {
                                "activate" => {
                                    theme::badge(ui, "Model switch · Activate", ADOPTION_ANTIQUE_BRASS)
                                }
                                "rollback" => {
                                    theme::badge(ui, "Model switch · Rollback", ROLLBACK_CORAL_CRIMSON)
                                }
                                "" => {
                                    ui.weak("Next model unavailable");
                                }
                                other => {
                                    ui.weak(format!("Next model: {}", title(other)));
                                }
                            }
                            if let Some(basis) = decision["basis"].as_str() {
                                theme::badge(
                                    ui,
                                    &title(basis),
                                    if basis == "contextual" { TEAL } else { p.muted },
                                );
                            }
                            ui.small(
                                decision["accepted_utc"]
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("Unix {}", decision["accepted"])),
                            );
                        });
                        ui.add_space(7.0_f32);
                        let reason = s(maintenance, "reason");
                        if reason.is_empty() {
                            ui.weak(
                                "No reason is present in this retained field; inspect the exact decision.",
                            );
                        } else {
                            document::message_markdown(ui, reason);
                        }
                        for version in decision["deferred_questions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                        {
                            if let Some(reference) = version["written"].as_str() {
                                if ui
                                    .small_button("Open the question this choice retained →")
                                    .on_hover_text(reference)
                                    .clicked()
                                {
                                    self.open_resource(ui.ctx(), reference.into());
                                }
                            }
                        }
                        if let Some(arch) = archive_maintenance_of(decision) {
                            let arch_kind = s(arch, "kind");
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                theme::badge(
                                    ui,
                                    &format!("Archive maintenance · {}", title(arch_kind)),
                                    disposition_color(arch_kind, p),
                                );
                            });
                            if let Some(reason) = arch["reason"]
                                .as_str()
                                .filter(|r| !r.trim().is_empty())
                            {
                                document::message_markdown(ui, reason);
                            }
                        }
                        if is_weather_refresh(decision) {
                            let appraisal_node = if decision["next_appraisal"]["kind"] == "refresh"
                            {
                                &decision["next_appraisal"]
                            } else {
                                &decision["next_context"]["appraisal"]
                            };
                            ui.add_space(4.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                theme::badge(ui, "Weather refresh", TEAL);
                                ui.small(
                                    RichText::new(
                                        "Two-turn breaking-news weather refresh (operation-free, reply-free pass before acting)",
                                    )
                                    .color(p.muted),
                                );
                            });
                            if let Some(reason) = appraisal_node["reason"]
                                .as_str()
                                .filter(|r| !r.trim().is_empty())
                            {
                                document::message_markdown(ui, reason);
                            }
                        }
                        if let Some(choice) = decision["next_appraisal"]["kind"]
                            .as_str()
                            .filter(|k| *k != "refresh")
                        {
                            ui.small(format!("Next appraisal · {}", title(choice)));
                            if let Some(reason) = decision["next_appraisal"]["reason"]
                                .as_str()
                                .filter(|r| !r.trim().is_empty())
                            {
                                document::message_markdown(ui, reason);
                            }
                        }
                        for operation in decision["operations"].as_array().into_iter().flatten() {
                            let label = match s(operation, "tool") {
                                "persona.initialize" => "Initial parameters",
                                "persona.evaluate" => "Contextual appraisal",
                                "persona.paths" => "Recorded numerical paths",
                                "persona.replay_input" => "Preview of a prior encounter",
                                "persona.patch" => "Parameter candidate",
                                "persona.assess" => "Character comparison",
                                other => other,
                            };
                            ui.small(format!("Requested: {label}"));
                        }
                        if decision["next_model"]["kind"] != "preserve" {
                            let reason = s(&decision["next_model"], "reason");
                            if !reason.trim().is_empty() {
                                document::message_markdown(ui, reason);
                            }
                            if let Some(candidate) = decision["next_model"]["candidate"].as_str() {
                                if ui.small_button("Inspect chosen candidate →").clicked() {
                                    self.open_resource(ui.ctx(), candidate.into());
                                }
                            }
                        }
                        if self.development_all_work {
                            let work = s(decision, "work");
                            let need = self
                                .records("work")
                                .iter()
                                .find(|w| w["body"]["id"] == work)
                                .map(|w| activity_title(&w["body"]))
                                .unwrap_or(work);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Task: {}", excerpt(need, 100)))
                                        .small()
                                        .weak(),
                                )
                                .wrap(),
                            )
                            .on_hover_text(need);
                        }
                        ui.add_space(8.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            if let Some(r) = decision["character_use"].as_str() {
                                if ui.small_button("Numerical paths…").clicked() {
                                    self.character_paths.open(ui.ctx(), &self.root, decision);
                                }
                                if ui.small_button("Character supplied →").clicked() {
                                    self.open_resource(ui.ctx(), r.into());
                                }
                            }
                            if ui.small_button("Inspect decision →").clicked() {
                                self.open_resource(ui.ctx(), s(decision, "response").into());
                            }
                            if ui.small_button("Supplied context →").clicked() {
                                self.open_resource(ui.ctx(), s(decision, "request").into());
                            }
                        });
                    });
                    let r = frame.response.rect.shrink(1.0_f32);
                    ui.painter().line_segment(
                        [
                            r.left_top() + egui::vec2(1.0_f32, 7.0_f32),
                            r.left_bottom() + egui::vec2(1.0_f32, -7.0_f32),
                        ],
                        Stroke::new(2.5_f32, p.ink(card_accent)),
                    );
                });
                ui.add_space(9.0_f32);
            }
        });
    }
}
