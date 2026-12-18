use super::super::*;
use super::{disposition_color, paint_identity_triptych, scroll_or_inline, tip_badge};

#[derive(Clone)]
pub(in crate::desktop::neural) struct RungStatus {
    pub(in crate::desktop::neural) number: u8,
    pub(in crate::desktop::neural) title: &'static str,
    pub(in crate::desktop::neural) evidenced: bool,
    pub(in crate::desktop::neural) detail: String,
}

#[derive(Clone)]
pub(in crate::desktop::neural) struct SixRungProof {
    pub(in crate::desktop::neural) rungs: [RungStatus; 6],
}

impl SixRungProof {
    pub(in crate::desktop::neural) fn highest_evidenced_index(&self) -> Option<usize> {
        self.rungs.iter().rposition(|r| r.evidenced)
    }

    pub(in crate::desktop::neural) fn lens_tab_label(&self, epoch: u64) -> String {
        match self.highest_evidenced_index() {
            Some(5) => "Revisions · Frontier Carried".to_owned(),
            Some(4) => "Revisions · Craft Evidenced".to_owned(),
            Some(3) => "Revisions · Blind Diverged".to_owned(),
            Some(2) => "Revisions · Live Desk".to_owned(),
            Some(1) => "Revisions · Needle Shifted".to_owned(),
            Some(0) => "Revisions · Weights Moved".to_owned(),
            None | Some(_) if epoch > 1 => format!("Revisions · E{epoch} Unproven"),
            None | Some(_) => "Revisions & Proof".to_owned(),
        }
    }

    pub(in crate::desktop::neural) fn stage_summary(&self, epoch: u64) -> String {
        match self.highest_evidenced_index() {
            Some(i) => format!("Gate {} · {}", self.rungs[i].number, self.rungs[i].title),
            None if epoch > 1 => format!("E{epoch} · unproven gates"),
            None if epoch == 1 => "E1 · no weight change yet".to_owned(),
            None => "Unactivated".to_owned(),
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
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                eyebrow(ui, "Six-rung proof staircase");
                ui.label(
                    RichText::new("Each rung is an independent gate — never a scalar maturity score")
                        .size(10.5_f32)
                        .color(p.muted),
                );
            });
            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 4.0_f32);
                for (idx, rung) in proof.rungs.iter().enumerate() {
                    if idx > 0 {
                        ui.label(
                            RichText::new("≠")
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                    }
                    let (marker, tone) = if rung.evidenced {
                        ("●", TEAL)
                    } else {
                        ("○", p.muted)
                    };
                    let state_text = if rung.evidenced {
                        "Evidenced"
                    } else {
                        "Not yet evidenced / unrun"
                    };
                    let chip = format!("{marker} {} · {}", rung.number, rung.title);
                    let tip = format!(
                        "Rung {} · {}\nStatus: {state_text}\n{}\n\nProving an earlier rung never implies a later rung.",
                        rung.number, rung.title, rung.detail
                    );
                    tip_badge(ui, &chip, tone, Some(&tip));
                }
            });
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
        d["maintenance"]["detailed"].get("archive"),
        d.get("asset_maintenance"),
    ];
    for cand in candidates.into_iter().flatten() {
        if cand.is_object() && cand["kind"].as_str().is_some_and(|k| k != "no_change") {
            return Some(cand);
        }
    }
    None
}

fn has_archive_maintenance(d: &Value) -> bool {
    if archive_maintenance_of(d).is_some() {
        return true;
    }
    d["operations"].as_array().is_some_and(|ops| {
        ops.iter().any(|op| {
            op["tool"].as_str().is_some_and(|tool| {
                tool.starts_with("archive.")
                    || tool.starts_with("asset.")
                    || tool.starts_with("memory.")
            })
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
    let stages: [(&str, &str, &str, String, Option<usize>, usize, Color32); 4] = [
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
            if proof.highest_evidenced_index().is_some() {
                TEAL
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
    let wire_col = if epoch > 1 {
        p.ink(TEAL).gamma_multiply(0.55_f32)
    } else {
        p.muted.gamma_multiply(0.55_f32)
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

fn format_action_summary(action: &Value) -> String {
    match action["kind"].as_str() {
        Some("reply") => "Reply in this decision".to_owned(),
        Some("operation") => {
            let tool = action["tool"].as_str().filter(|s| !s.is_empty());
            let id = action["id"].as_str().filter(|s| !s.is_empty());
            match (tool, id) {
                (Some(t), Some(i)) => format!("Operation · {t} ({i})"),
                (Some(t), None) => format!("Operation · {t}"),
                (None, Some(i)) => format!("Operation ({i})"),
                (None, None) => "Named operation".to_owned(),
            }
        }
        Some(other) => title(other),
        None => {
            if let Some(obj) = action.as_object() {
                let parts: Vec<String> = obj
                    .iter()
                    .take(4)
                    .map(|(k, v)| match v.as_str() {
                        Some(sv) => format!("{}: {}", title(k), excerpt(sv, 48)),
                        None => format!("{}: {v}", title(k)),
                    })
                    .collect();
                if parts.is_empty() {
                    "Recorded action".to_owned()
                } else {
                    parts.join(" · ")
                }
            } else {
                "Recorded action".to_owned()
            }
        }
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
        for rec in self.records("adoptions") {
            let body = super::adoption_body(rec);
            if body["owner"].as_str() != Some(self.persona.as_str()) {
                continue;
            }
            let Some(ep) = body["epoch"].as_u64() else {
                continue;
            };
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
        for ev in self.events.iter().rev() {
            if ev["kind"] == "model_changed" && ev["actor"] == self.persona {
                let b = &ev["body"];
                let ev_ep = b["epoch"].as_u64();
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
            }
        }
        if !weights_moved {
            if let Some(prev) = &character.previous {
                if let Ok(prev_num) = prev.numerical_digest(contract) {
                    if prev_num != character.numerical {
                        weights_moved = true;
                    } else if epoch > 1 {
                        metadata_rewrap_only = true;
                    }
                }
            }
        }
        if !weights_moved {
            if let Some(e1) = &character.epoch1 {
                if let Ok(e1_num) = e1.numerical_digest(contract) {
                    if e1_num != character.numerical {
                        weights_moved = true;
                    } else if epoch > 1 {
                        metadata_rewrap_only = true;
                    }
                }
            }
        }
        let rung1 = RungStatus {
            number: 1,
            title: "Weights Moved",
            evidenced: weights_moved,
            detail: if weights_moved {
                "Canonical sparse weights (U, c, b, W, V) changed relative to a prior epoch."
                    .to_owned()
            } else if metadata_rewrap_only {
                "Not yet evidenced — wrapper hash changed across epochs, but canonical numerical weights remained identical."
                    .to_owned()
            } else {
                "Not yet evidenced / unrun — no distinct weight digest recorded beyond initial activation."
                    .to_owned()
            },
        };

        // Rung 2: Needle Shifted (forward inclination outputs moved on a recorded or compared input)
        let mut needle_shifted = false;
        if let Some(e1_base) = &character.epoch1_baseline {
            if weights_moved
                && contract.outputs.iter().any(|ax| {
                    let a = e1_base.outputs.get(&ax.id).map(|o| o.value);
                    let b = character.baseline.outputs.get(&ax.id).map(|o| o.value);
                    matches!((a, b), (Some(va), Some(vb)) if (vb - va).abs() >= 1e-4_f64)
                })
            {
                needle_shifted = true;
            }
        }
        // Only real weight-revision comparisons (`candidate` vs `active`) may evidence Rung 2
        // or Rung 4; exclude Passing Weather (`contextual_response`) and bare-engine controls
        // (`current_character`) that run on unchanged weights.
        let own_assessments: Vec<&Value> = self
            .snapshot
            .assessments
            .iter()
            .filter(|r| {
                r["owner"] == self.persona
                    && match r["kind"].as_str() {
                        Some("contextual_response" | "current_character") => false,
                        None | Some("candidate_revision") => true,
                        Some(_) => false,
                    }
            })
            .collect();
        if !needle_shifted && weights_moved {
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
        let rung2 = RungStatus {
            number: 2,
            title: "Needle Shifted",
            evidenced: needle_shifted,
            detail: if needle_shifted {
                "Forward inclination outputs shifted measurably between compared models on a shared input."
                    .to_owned()
            } else if weights_moved {
                "Not yet evidenced on baseline (0.00, known=0) — weights changed, but contextual inputs are needed to verify input-driven needle shifts."
                    .to_owned()
            } else {
                "Not yet evidenced / unrun — no forward inclination delta observed."
                    .to_owned()
            },
        };

        // Rung 3: Reached Live Desk (adopted revised package actually supplied to an accepted live decision)
        let current_matches_epoch1 = character
            .epoch1
            .as_ref()
            .and_then(|e1| e1.numerical_digest(contract).ok())
            .is_some_and(|e1_num| e1_num == character.numerical);
        let current_epoch_restored_epoch1 = current_epoch_is_rollback
            && (current_epoch_restored_from == Some(1) || current_matches_epoch1);
        let active_epoch_eligible = epoch > 1
            && weights_moved
            && !current_epoch_rolled_back
            && !current_epoch_restored_epoch1
            && !current_matches_epoch1;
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
        let reached_live_desk = epoch > 1
            && weights_moved
            && !current_epoch_rolled_back
            && !current_epoch_restored_epoch1
            && !current_matches_epoch1
            && live_desk_count > 0;
        let rung3 = RungStatus {
            number: 3,
            title: "Reached Live Desk",
            evidenced: reached_live_desk,
            detail: if reached_live_desk {
                format!(
                    "Epoch {epoch} package was supplied to {} accepted live {}.",
                    live_desk_count,
                    if live_desk_count == 1 { "decision" } else { "decisions" }
                )
            } else if epoch <= 1 {
                "Not yet evidenced — persona is at Epoch 1; no post-revision package has reached the live desk."
                    .to_owned()
            } else if current_epoch_rolled_back {
                format!(
                    "Not yet evidenced — Epoch {epoch} adoption was rolled back and cannot satisfy live-desk proof."
                )
            } else if current_epoch_restored_epoch1 {
                format!(
                    "Not yet evidenced — Epoch {epoch} rolled back to Epoch 1 weights; no revised post-Epoch-1 package is active on the live desk."
                )
            } else if !weights_moved || current_matches_epoch1 {
                format!(
                    "Not yet evidenced — Epoch {epoch} did not move canonical numerical weights relative to Epoch 1 (metadata-only rewrap cannot satisfy Rung 3)."
                )
            } else {
                format!(
                    "Not yet evidenced — Epoch {epoch} is active, but no accepted live decision with character_use is recorded after adoption."
                )
            },
        };

        // Rung 4: Diverged Blind (completed matched blind twin trial where candidate vs active
        // responses diverged under a real weight revision)
        let mut diverged_blind = false;
        if weights_moved {
            'assess_blind: for rec in &own_assessments {
                if rec["completed"] != true || rec["interruption"].is_string() {
                    continue;
                }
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
                                || s(r0, "communication").trim() != s(r1, "communication").trim())
                        {
                            diverged_blind = true;
                            break 'assess_blind;
                        }
                    }
                }
            }
        }
        let rung4 = RungStatus {
            number: 4,
            title: "Diverged Blind",
            evidenced: diverged_blind,
            detail: if diverged_blind {
                "Completed matched blind twin arms diverged on a shared frozen scenario (divergence alone does not prove craft improvement)."
                    .to_owned()
            } else {
                "Not yet evidenced / unrun — no completed matched blind trial shows arm divergence."
                    .to_owned()
            },
        };

        // Rung 5: Craft Improved & Rung 6: Carried to New Frontier
        let mut craft_improved = false;
        let mut carried_new_frontier = false;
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
                let transfer = fu["transfer_classification"]
                    .as_str()
                    .or_else(|| fu["interpretation"]["transfer_outcome"].as_str())
                    .unwrap_or("");
                let has_outcome = fu["observation"]["outcome"]
                    .as_str()
                    .is_some_and(|o| !o.trim().is_empty());
                let is_positive = matches!(
                    disp,
                    "supported" | "confirmed" | "consistent" | "helpful_transfer"
                ) || transfer == "helpful_transfer";
                if !has_outcome || !is_positive {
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
                    || (!fu_transition.is_empty() && rolled_back_refs.contains(fu_transition))
                    || (fu_epoch.is_none()
                        && fu_adoption_dec.is_empty()
                        && fu_transition.is_empty()
                        && (current_epoch_rolled_back || current_epoch_restored_epoch1));
                if fu_rolled_back {
                    skipped_rolled_back_follow_ups += 1;
                    continue;
                }
                if !active_epoch_eligible
                    || !fu_epoch.is_some_and(|ep| ep > 1)
                    || fu["observation"]["numerical_comparison"]["numerical_change"] == false
                {
                    continue;
                }
                craft_improved = true;
                let dec_work = s(&fu["observation"], "decision_work");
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
        let rung5 = RungStatus {
            number: 5,
            title: "Craft Improved",
            evidenced: craft_improved,
            detail: if craft_improved {
                "Post-adoption follow-up recorded an independent outcome with a supported / helpful-transfer judgment."
                    .to_owned()
            } else if skipped_rolled_back_follow_ups > 0 {
                "Not yet evidenced — prior follow-up evidence belonged to a rolled-back epoch and is excluded."
                    .to_owned()
            } else if epoch > 1 && (!weights_moved || current_matches_epoch1) {
                format!(
                    "Not yet evidenced — Epoch {epoch} did not move canonical numerical weights relative to Epoch 1 (metadata-only rewrap cannot satisfy Rung 5)."
                )
            } else {
                "Not yet evidenced / unrun — requires an independent post-adoption outcome and craft judgment."
                    .to_owned()
            },
        };
        let rung6 = RungStatus {
            number: 6,
            title: "Carried to New Frontier",
            evidenced: carried_new_frontier,
            detail: if carried_new_frontier {
                "Post-adoption improvement transferred across a distinct activity / frontier beyond the originating task."
                    .to_owned()
            } else if skipped_rolled_back_follow_ups > 0 {
                "Not yet evidenced — prior transfer evidence belonged to a rolled-back epoch and is excluded."
                    .to_owned()
            } else if epoch > 1 && (!weights_moved || current_matches_epoch1) {
                format!(
                    "Not yet evidenced — Epoch {epoch} did not move canonical numerical weights relative to Epoch 1 (metadata-only rewrap cannot satisfy Rung 6)."
                )
            } else {
                "Not yet evidenced / unrun — requires evidenced post-adoption transfer on a distinct task or frontier."
                    .to_owned()
            },
        };

        SixRungProof {
            rungs: [rung1, rung2, rung3, rung4, rung5, rung6],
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
        let proof = self.six_rung_proof_summary(character, epoch);

        let _ = dev_questions;
        if let Some(target) = paint_causal_evolution_arc(
            ui,
            epoch,
            development_count,
            comparison_count,
            revision_count,
            &proof,
            self.character_tab,
            hue,
            p,
        ) {
            self.character_tab = target;
        }
        ui.add_space(5.0_f32);
        paint_six_rung_staircase(ui, &proof, p);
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
                scroll_or_inline(
                    ui,
                    scroll_id,
                    split,
                    Some((avail_h - 102.0_f32).max(200.0_f32)),
                    |ui| {
                        // 1. Active Development Question Highlight
                        let questions: Vec<Value> = self
                            .records("development")
                            .iter()
                            .filter(|q| q["body"]["owner"] == self.persona)
                            .cloned()
                            .collect();
                        if let Some(q) = questions.first() {
                            let body = &q["body"];
                            let detail = &body["interpretation"];
                            let q_text = s(detail, "question");
                            let disp = detail["disposition"].as_str().unwrap_or("investigating");
                            let disp_hue = disposition_color(disp, p);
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

                        // 2. Featured Matched Behavioral Comparison (Comparison Compass + Reversal Beams!)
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
                                card(ui)
                                    .inner_margin(egui::Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal_wrapped(|ui| {
                                            theme::badge(
                                                ui,
                                                &format!("Epoch {}", b["epoch"]),
                                                if kind_lbl == "Rollback" { PURPLE } else { TEAL },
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
                                        let weight_digest = b["numerical"].as_str();
                                        let (diff_lbl, diff_tone) =
                                            match b["numerical_change"].as_bool() {
                                                Some(true) => ("Weights moved", TEAL),
                                                Some(false) => {
                                                    ("Metadata rewrap · weights unchanged", p.amber)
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
                                        if kind_lbl == "Rollback" {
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
                                ui.add_space(5.0_f32);
                            }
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
        let width = ui.available_width();
        let scroll_id = egui::Id::new((
            "character-development",
            &self.persona,
            &self.work,
            &self.development_anchor,
            self.development_filter,
            self.development_all_work,
        ));
        scroll_or_inline(ui, scroll_id, split, None, |ui| {
            ui.set_max_width(width.min(ui.available_width()));
            self.character_development_contents(ui);
        });
    }

    fn character_development_contents(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let questions: Vec<_> = self
            .records("development")
            .iter()
            .filter(|q| q["body"]["owner"] == self.persona)
            .cloned()
            .collect();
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
            let applications: Vec<_> = self
                .records("question_applications")
                .iter()
                .filter(|r| r["question_id"] == id)
                .cloned()
                .collect();
            let text = s(detail, "question");
            let pending = applications
                .iter()
                .flat_map(|a| a["linked_responses_now"].as_array().into_iter().flatten())
                .filter(|r| r["interpretations"].as_array().is_some_and(Vec::is_empty))
                .count();
            let closed = matches!(
                detail["disposition"].as_str(),
                Some("closed_no_change" | "closed" | "no_change")
            );
            let follow_ups = body["follow_ups"].as_array().map_or(0, Vec::len);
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
                        if follow_ups > 0 {
                            theme::badge(
                                ui,
                                &counted(follow_ups as u64, "follow-up", "follow-ups"),
                                PURPLE,
                            );
                        }
                        if !applications.is_empty() {
                            theme::badge(
                                ui,
                                &counted(applications.len() as u64, "application", "applications"),
                                p.muted,
                            );
                        }
                        if pending > 0 {
                            theme::badge(
                                ui,
                                &format!(
                                    "{} without finding",
                                    counted(pending as u64, "return", "returns")
                                ),
                                theme::ACCENT,
                            );
                        }
                    });
                    ui.add_space(4.0_f32);
                    let heading = document::excerpt(
                        text,
                        if ui.available_width() < 510.0_f32 { 54 } else { 88 },
                    );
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
                        .show(ui, |ui| {
                            document::message_markdown(ui, text);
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
                            if let Some(condition) = detail["revisit"]["condition"]
                                .as_str()
                                .filter(|t| !t.trim().is_empty())
                            {
                                let label = if closed {
                                    "Previous revisit condition"
                                } else {
                                    "Revisit when"
                                };
                                ui.label(
                                    design::semibold(label, theme::SMALL_TEXT).color(p.muted),
                                );
                                document::message_markdown(ui, condition);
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
                            for application in &applications {
                                ui.add_space(6.0_f32);
                                egui::Frame::new()
                                    .fill(p.field)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .corner_radius(6)
                                    .inner_margin(8)
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        let work = self
                                            .records("work")
                                            .iter()
                                            .find(|w| w["body"]["id"] == application["work"])
                                            .map(|w| activity_title(&w["body"]))
                                            .unwrap_or("Activity");
                                        let role = if application["action"].is_object() {
                                            "Tried an action"
                                        } else {
                                            "Examined this question"
                                        };
                                        ui.horizontal_wrapped(|ui| {
                                            if let Some(ep) = application["epoch"]
                                                .as_u64()
                                                .filter(|&ep| ep > 0)
                                            {
                                                theme::badge(
                                                    ui,
                                                    &format!("Epoch {ep}"),
                                                    TEAL,
                                                );
                                            }
                                            ui.label(
                                                design::semibold(
                                                    format!("{role} in {}", excerpt(work, 88)),
                                                    14.0_f32,
                                                )
                                                .color(p.text),
                                            );
                                        });
                                        let watch = s(application, "watch_for");
                                        if !watch.is_empty() {
                                            document::message_markdown(ui, watch);
                                        }
                                        if ui
                                            .small_button("Application record ↗")
                                            .on_hover_text(s(application, "reference"))
                                            .clicked()
                                        {
                                            self.open_resource(
                                                ui.ctx(),
                                                s(application, "reference").into(),
                                            );
                                        }
                                        for feedback in application["linked_responses_now"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                        {
                                            let relation = title(s(feedback, "relation"));
                                            ui.horizontal_wrapped(|ui| {
                                                if ui
                                                    .small_button(format!(
                                                        "{relation} #{} from {} ↗",
                                                        feedback["sequence"],
                                                        self.label(s(feedback, "author"))
                                                    ))
                                                    .on_hover_text(s(feedback, "experience"))
                                                    .clicked()
                                                {
                                                    self.open_resource(
                                                        ui.ctx(),
                                                        s(feedback, "experience").into(),
                                                    );
                                                }
                                                if let Some(interpretations) =
                                                    feedback["interpretations"].as_array()
                                                {
                                                    if interpretations.is_empty() {
                                                        ui.weak("No recorded question finding");
                                                    }
                                                    for decision in interpretations
                                                        .iter()
                                                        .filter_map(Value::as_str)
                                                    {
                                                        if ui
                                                            .small_button("Interpreted ↗")
                                                            .on_hover_text(decision)
                                                            .clicked()
                                                        {
                                                            self.open_resource(
                                                                ui.ctx(),
                                                                decision.into(),
                                                            );
                                                        }
                                                    }
                                                }
                                            });
                                        }
                                        for item in body["question_observations"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .filter(|o| {
                                                o["observation"]["application"]
                                                    == application["reference"]
                                            })
                                        {
                                            let note = &item["observation"];
                                            let finding = s(note, "finding");
                                            ui.add_space(4.0_f32);
                                            ui.horizontal_wrapped(|ui| {
                                                theme::badge(
                                                    ui,
                                                    &title(finding),
                                                    disposition_color(finding, p),
                                                );
                                                if ui.small_button("Observed outcome ↗").clicked() {
                                                    self.open_resource(
                                                        ui.ctx(),
                                                        s(note, "outcome").into(),
                                                    );
                                                }
                                            });
                                            let interpretation = s(note, "interpretation");
                                            if !interpretation.trim().is_empty() {
                                                document::message_markdown(ui, interpretation);
                                            }
                                        }
                                    });
                            }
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
        let legacy_trials = decisions
            .iter()
            .filter(|d| d["maintenance"]["kind"] == "trial")
            .count();
        let legacy_behavior = decisions.iter().any(|d| d["behavior"].is_object());
        let legacy_before_action = decisions
            .iter()
            .any(|d| d["next_appraisal"]["kind"] == "before_action" || d["pre_action"].is_object());
        let edits = legacy_trials
            + decisions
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
        let mut filter_options: Vec<(usize, &'static str)> = vec![
            (0, "All choices"),
            (1, "No change"),
            (2, "Declared change"),
            (3, "Deferred"),
            (7, "Weather refresh"),
            (8, "Archive maintenance"),
        ];
        if legacy_trials > 0 {
            filter_options.push((4, "Personal trials (legacy)"));
        }
        if legacy_behavior {
            filter_options.push((5, "Behavior after a result (legacy)"));
        }
        if legacy_before_action {
            filter_options.push((6, "Before acting (legacy)"));
        }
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
                4 => d["maintenance"]["kind"] == "trial",
                5 => d["behavior"].is_object(),
                6 => d["next_appraisal"]["kind"] == "before_action" || d["pre_action"].is_object(),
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
                        TEAL
                    } else if next == "rollback" {
                        theme::ACCENT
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
                                "activate" => theme::badge(ui, "Model switch · Activate", TEAL),
                                "rollback" => {
                                    theme::badge(ui, "Model switch · Rollback", theme::ACCENT)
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
                        let behavior = &decision["behavior"];
                        if let Some(scope) = behavior["kind"].as_str() {
                            ui.add_space(5.0_f32);
                            let scope_label = match scope {
                                "local" => "Kept this result local",
                                "undecided" => "Reserved judgment",
                                "next_time" => "Experiment for a later occasion",
                                "practice" => "Tried an approach in this decision",
                                _ => "Behavioral choice",
                            };
                            theme::badge(ui, scope_label, disposition_color(scope, p));
                            if let Some(reason) = behavior["reason"]
                                .as_str()
                                .filter(|r| !r.trim().is_empty())
                            {
                                document::message_markdown(ui, reason);
                            }
                            let plan = &behavior["plan"];
                            if plan.is_object() {
                                for (label, key) in [
                                    ("When", "when"),
                                    ("Approach", "approach"),
                                    ("Alternative", "alternative"),
                                    ("Prediction", "watch_for"),
                                    ("Worth preserving", "preserve"),
                                ] {
                                    if let Some(text) =
                                        plan[key].as_str().filter(|t| !t.trim().is_empty())
                                    {
                                        ui.label(
                                            design::semibold(label, theme::SMALL_TEXT)
                                                .color(p.muted),
                                        );
                                        document::message_markdown(ui, text);
                                    }
                                }
                                if let Some(r) = plan["outcome"].as_str() {
                                    if ui
                                        .small_button("Observed consequence →")
                                        .on_hover_text(r)
                                        .clicked()
                                    {
                                        self.open_resource(ui.ctx(), r.into());
                                    }
                                }
                                if behavior["action"].is_object() {
                                    let summary = format_action_summary(&behavior["action"]);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("Action tried: {summary}"))
                                                .size(13.0_f32)
                                                .color(p.text),
                                        )
                                        .wrap(),
                                    );
                                    ui.collapsing("Raw action JSON", |ui| {
                                        let pretty = serde_json::to_string_pretty(&behavior["action"])
                                            .unwrap_or_else(|_| behavior["action"].to_string());
                                        design::code_block(ui, Some("Action JSON"), &pretty, true);
                                    });
                                }
                                ui.weak("A forecast, not a finding. Look for a later observation and the author’s interpretation.");
                            }
                        }
                        if maintenance["kind"] == "trial" {
                            ui.add_space(6.0_f32);
                            egui::Frame::new()
                                .fill(p.field)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(6)
                                .inner_margin(8)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    let q_text = s(maintenance, "question");
                                    if !q_text.trim().is_empty() {
                                        document::message_markdown(ui, q_text);
                                    }
                                    if maintenance.get("outcome").is_some_and(Value::is_null) {
                                        ui.label("Based on the earlier choice itself; no outcome cited.");
                                    }
                                    for (label, key) in [
                                        ("Prediction", "prediction"),
                                        ("Worth preserving", "preserve"),
                                        ("Other possible cause", "alternative_explanation"),
                                    ] {
                                        let val = s(maintenance, key);
                                        if !val.trim().is_empty() {
                                            ui.label(
                                                design::semibold(label, theme::SMALL_TEXT)
                                                    .color(p.muted),
                                            );
                                            document::message_markdown(ui, val);
                                        }
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        for (label, key) in [
                                            ("Earlier choice", "decision"),
                                            ("Observed outcome", "outcome"),
                                        ] {
                                            if let Some(r) = maintenance[key].as_str() {
                                                if ui
                                                    .small_button(label)
                                                    .on_hover_text(r)
                                                    .clicked()
                                                {
                                                    self.open_resource(ui.ctx(), r.into());
                                                }
                                            }
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        for (label, key) in [
                                            ("Candidate as proposed", "candidate"),
                                            ("Personal question", "development"),
                                            ("Before & after on recorded inputs", "result"),
                                        ] {
                                            if let Some(r) = decision["trial"][key].as_str() {
                                                if ui
                                                    .small_button(label)
                                                    .on_hover_text(r)
                                                    .clicked()
                                                {
                                                    self.open_resource(ui.ctx(), r.into());
                                                }
                                            }
                                        }
                                    });
                                    ui.weak("Proposed numerical experiment. Comparison, adoption and benefit are separate observations.");
                                });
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
                        if let Some(source) = decision["pre_action"]["source"].as_str() {
                            ui.label(
                                design::semibold("Received the pre-action appraisal", 14.0_f32)
                                    .color(p.text),
                            );
                            let judgment_reason = s(&decision["judgment"], "reason");
                            if !judgment_reason.trim().is_empty() {
                                document::message_markdown(ui, judgment_reason);
                            }
                            if ui
                                .small_button("Open earlier pause →")
                                .on_hover_text(source)
                                .clicked()
                            {
                                self.open_resource(ui.ctx(), source.to_owned());
                            }
                            ui.weak("The numerical result and its grounds reached this choice. That does not show what the person would have chosen without them.");
                        } else if let Some(error) = decision["pre_action"]["error"].as_str() {
                            ui.label(format!("Pre-action link not verified: {error}"));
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
                        } else if decision["next_appraisal"]["kind"] == "before_action" {
                            ui.label(
                                design::semibold("Paused before choosing (legacy)", 14.0_f32)
                                    .color(p.text),
                            );
                            for (index, option) in decision["next_appraisal"]["alternatives"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .enumerate()
                            {
                                if let Some(text) =
                                    option.as_str().or(option["action"].as_str())
                                {
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        ui.label(
                                            RichText::new(format!("{}.", index + 1))
                                                .color(p.muted),
                                        );
                                        ui.vertical(|ui| {
                                            ui.set_width(ui.available_width().max(1.0_f32));
                                            document::message_markdown(ui, text);
                                        });
                                    });
                                }
                            }
                            if decision["next_appraisal"]["alternatives"]
                                .as_array()
                                .is_none_or(Vec::is_empty)
                            {
                                ui.weak("No options named at the pause.");
                            } else {
                                ui.weak("These are the person's options, not actions performed by the pause.");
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
