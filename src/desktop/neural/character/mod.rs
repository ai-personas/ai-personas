use super::*;
use ai_personas::persona_model::Evaluation;

mod appraisal;
mod cathedral;
mod compass;
mod data_cache;
mod evolution;
mod follow_ups;
mod stance;
mod vad;
mod what_if;

use appraisal::Basis;
use compass::{paint_hero_compass, resolve_hero_e1_eval};
pub(super) use data_cache::InputView;
pub(in crate::desktop::neural) use data_cache::peek_cached_canonical_proof;
pub(super) use super::geom::{
    cubic_bezier_point, paint_arc, paint_bezier_arrowhead, point_to_bezier_dist_sq,
    sample_bezier_into,
};
pub(super) use super::radar::standard_contract as fast_contract;
use stance::{parse_poles, show_poles_strip, LatestStance};
use vad::{estimate_vad_meter_height, show_mind_stage_vad_meter};
use what_if::{resolve_what_if_eval, WhatIfSynthState};

fn scroll_or_inline<R>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    split: bool,
    max_height: Option<f32>,
    draw: impl FnOnce(&mut Ui) -> R,
) -> R {
    if split {
        let mut area = egui::ScrollArea::vertical().id_salt(id);
        if let Some(h) = max_height {
            area = area.max_height(h);
        }
        area.show(ui, draw).inner
    } else {
        ui.push_id(id, draw).inner
    }
}

const GHOST_BRONZE: Color32 = Color32::from_rgb(196, 152, 108);
pub(in crate::desktop::neural) const ROLLBACK_CORAL_CRIMSON: Color32 =
    Color32::from_rgb(224, 96, 108);
pub(in crate::desktop::neural) const ADOPTION_ANTIQUE_BRASS: Color32 =
    Color32::from_rgb(212, 168, 92);

pub(in crate::desktop::neural) fn short_digest(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("object:").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return "—".to_owned();
    }
    let short: String = trimmed.chars().take(10).collect();
    if trimmed.chars().count() > 10 {
        format!("{short}…")
    } else {
        short
    }
}

fn short_digest_8(raw: &str) -> Option<String> {
    let trimmed = raw.trim().strip_prefix("object:").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(8).collect())
}

pub(in crate::desktop::neural) fn parse_persona_origin(
    person: &Value,
) -> ai_personas::neural::protocol::PersonaOrigin {
    person
        .get("origin")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

pub(in crate::desktop::neural) fn paint_persona_origin_badge(
    ui: &mut Ui,
    origin: &ai_personas::neural::protocol::PersonaOrigin,
    epoch: u64,
    p: theme::Palette,
) {
    use ai_personas::neural::protocol::PersonaOrigin;
    let retired_suffix = if epoch >= 1 {
        "\nStarting seed prose is retired to historical origin provenance at Epoch ≥ 1 (never injected as a ghost second system prompt)."
    } else {
        ""
    };
    match origin {
        PersonaOrigin::FreshSeed => {
            let tip = format!(
                "Origin: Fresh Seed · Epoch 1 compass authored from the starting profile.{retired_suffix}"
            );
            tip_badge(ui, "Origin · Fresh Seed", TEAL, Some(&tip));
        }
        PersonaOrigin::ImportedProse { source } => {
            let src = if source.trim().is_empty() {
                "external prose".to_owned()
            } else {
                source.trim().to_owned()
            };
            let tip = format!(
                "Origin: Imported Prose ({src}) · bio retired to origin archive once Epoch 1 compass is active.{retired_suffix}"
            );
            tip_badge(ui, "Origin · Imported Prose", PURPLE, Some(&tip));
        }
        PersonaOrigin::ImportedCompass {
            package_digest,
            source,
        } => {
            let src = if source.trim().is_empty() {
                "external compass".to_owned()
            } else {
                source.trim().to_owned()
            };
            let tip = format!(
                "Origin: Imported Compass ({}) from {src} · exact weights preserved at Epoch 1; fresh live proof is still required in this workspace.{retired_suffix}",
                short_digest(package_digest)
            );
            tip_badge(ui, "Origin · Imported Compass", p.amber, Some(&tip));
        }
    }
}

pub(in crate::desktop::neural) fn paint_identity_triptych(
    ui: &mut Ui,
    wrapper_hash: &str,
    weight_digest: Option<&str>,
    output_diff_label: &str,
    output_diff_tone: Color32,
    extra_tip: Option<&str>,
    p: theme::Palette,
) {
    let wrap_short = short_digest_8(wrapper_hash).unwrap_or_else(|| "—".to_owned());
    let weight_clean = weight_digest.map(str::trim).filter(|s| !s.is_empty());
    let mut tip = format!(
        "Wrapper Hash ≠ Weight Digest ≠ Output Diff\n• Wrapper hash (metadata + intent + evidence): {}\n• Weight digest (canonical sparse U, c, b, W, V): {}\n• Output diff (input-dependent): {output_diff_label}",
        if wrapper_hash.trim().is_empty() { "—" } else { wrapper_hash.trim() },
        weight_clean.unwrap_or("uncomputed / unavailable"),
    );
    if let Some(extra) = extra_tip.filter(|s| !s.trim().is_empty()) {
        tip.push_str("\n\n");
        tip.push_str(extra);
    }
    let wrap_label = format!("Wrap {wrap_short}");
    let (weight_label, weight_tone) = match weight_clean.and_then(short_digest_8) {
        Some(h) => (format!("Wgt {h}"), TEAL),
        None => ("Weights uncomputed".to_owned(), p.amber),
    };
    let measure_badge = |ui: &Ui, text: &str| -> f32 {
        let g = egui::WidgetText::from(RichText::new(text).size(theme::SMALL_TEXT))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
        g.size().x + 12.0_f32
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 2.0_f32);
        let sep_w = egui::WidgetText::from(RichText::new("≠").size(10.5_f32))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
            .size()
            .x;
        let row_left = ui.max_rect().left();
        let row_right = ui.max_rect().right();
        let wrap_before_pair = |ui: &mut Ui, next_badge_w: f32| {
            let need = sep_w + 4.0_f32 + next_badge_w + 4.0_f32;
            let rem = (row_right - ui.cursor().left()).max(0.0_f32);
            if ui.cursor().left() > row_left + 1.0_f32 && rem < need {
                ui.end_row();
            }
        };
        tip_badge(ui, &wrap_label, p.muted, Some(&tip));
        wrap_before_pair(ui, measure_badge(ui, &weight_label));
        ui.label(RichText::new("≠").size(10.5_f32).color(p.muted));
        tip_badge(ui, &weight_label, weight_tone, Some(&tip));
        wrap_before_pair(ui, measure_badge(ui, output_diff_label));
        ui.label(RichText::new("≠").size(10.5_f32).color(p.muted));
        tip_badge(ui, output_diff_label, output_diff_tone, Some(&tip));
    });
}

fn bezier_bounds(ctrl: [egui::Pos2; 4]) -> [f32; 4] {
    let mut min_x = ctrl[0].x;
    let mut max_x = ctrl[0].x;
    let mut min_y = ctrl[0].y;
    let mut max_y = ctrl[0].y;
    for pt in &ctrl[1..] {
        min_x = min_x.min(pt.x);
        max_x = max_x.max(pt.x);
        min_y = min_y.min(pt.y);
        max_y = max_y.max(pt.y);
    }
    [min_x, max_x, min_y, max_y]
}

fn tip_badge(ui: &mut Ui, text: &str, color: Color32, tip: Option<&str>) {
    let p = theme::palette(ui);
    let tint = p.ink(color);
    let fill = tint.gamma_multiply(0.10_f32);
    let ink = p.ink_on(color, fill);
    let rich = RichText::new(text).size(theme::SMALL_TEXT).color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, tint.gamma_multiply(0.28_f32)))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .corner_radius(6);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let natural = text_size + frame.total_margin().sum();
    let max_width = ui.available_width().max(40.0_f32);
    let capped = natural.x > max_width;
    let desired = egui::vec2(natural.x.min(max_width), natural.y);
    let inner = ui
        .allocate_ui_with_layout(
            desired,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                frame.show(ui, |ui| {
                    ui.add(
                        egui::Label::new(rich)
                            .wrap_mode(if capped {
                                egui::TextWrapMode::Truncate
                            } else {
                                egui::TextWrapMode::Extend
                            })
                            .selectable(false),
                    )
                })
            },
        )
        .inner;
    if let Some(tip) = tip {
        inner.response.union(inner.inner).on_hover_text(tip);
    } else if capped {
        inner.response.union(inner.inner).on_hover_text(text);
    }
}

fn freshness_pill(ui: &mut Ui, age: u64) {
    if age == 0 {
        tip_badge(
            ui,
            "Fresh appraisal",
            TEAL,
            Some("Recorded with 0 subsequent accepted decisions"),
        );
    } else {
        let turns = if age == 1 {
            "1 turn ago".to_owned()
        } else {
            format!("{age} turns ago")
        };
        let tip = format!(
            "{} accepted since this situational appraisal was recorded",
            counted(age, "decision", "decisions")
        );
        tip_badge(
            ui,
            &format!("Reused · {turns}"),
            theme::palette(ui).amber,
            Some(&tip),
        );
    }
}

fn output_meaning<'a>(contract: &'a FeatureContract, axis: &str) -> Option<&'a str> {
    contract
        .outputs
        .iter()
        .find(|a| a.id == axis)
        .map(|a| a.meaning.as_str())
}

pub(in crate::desktop::neural) fn adoption_body(rec: &Value) -> &Value {
    rec.get("body").filter(|b| b.is_object()).unwrap_or(rec)
}

pub(in crate::desktop::neural) fn adoption_handle(rec: &Value) -> Option<String> {
    if let Some(h) = rec["reference"].as_str().filter(|v| !v.trim().is_empty()) {
        return Some(h.to_owned());
    }
    let id = rec["reference"]["id"]
        .as_str()
        .filter(|v| !v.trim().is_empty())?;
    let rev = rec["reference"]["revision"].as_i64()?;
    let kind = rec["reference"]["kind"]
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("adoption");
    Some(format!("{kind}:{id}@{rev}"))
}

pub(in crate::desktop::neural) fn find_adoption<'a>(
    adoptions: &'a [Value],
    owner: &str,
    epoch: u64,
) -> Option<&'a Value> {
    if owner.is_empty() || epoch == 0 {
        return None;
    }
    adoptions.iter().rev().find(|rec| {
        let body = adoption_body(rec);
        body["owner"].as_str() == Some(owner) && body["epoch"].as_u64() == Some(epoch)
    })
}

pub(in crate::desktop::neural) fn adoption_status_badge(
    status: &str,
    p: theme::Palette,
) -> (String, Color32) {
    match status {
        "active_under_observation" => {
            ("Active under observation".to_owned(), ADOPTION_ANTIQUE_BRASS)
        }
        "supported" => ("Supported".to_owned(), TEAL),
        "regressed" => ("Regressed".to_owned(), ROLLBACK_CORAL_CRIMSON),
        "rolled_back" => ("Rolled back".to_owned(), ROLLBACK_CORAL_CRIMSON),
        other => (title(other), p.muted),
    }
}

pub(in crate::desktop::neural) fn paint_adoption_status_badge(
    ui: &mut Ui,
    adoption: &Value,
    p: theme::Palette,
) {
    let body = adoption_body(adoption);
    let status = body["status"].as_str().map(str::trim).unwrap_or("");
    if status.is_empty() {
        return;
    }
    let (label, tone) = adoption_status_badge(status, p);
    let mut tip = format!("Adoption lifecycle status: {label}");
    if let Some(handle) = adoption_handle(adoption) {
        tip.push_str(&format!("\nRecord: {handle}"));
    }
    if let Some(sup) = body["superseded_by_adoption"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        tip.push_str(&format!("\nSuperseded by: {sup}"));
    }
    if let Some(reason) = body["status_reason"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        tip.push_str(&format!("\nReason: {reason}"));
    }
    tip_badge(ui, &label, tone, Some(&tip));
}

pub(in crate::desktop::neural) fn paint_adoption_details(
    ui: &mut Ui,
    adoption: &Value,
    p: theme::Palette,
    open_ref: &mut Option<String>,
) {
    let body = adoption_body(adoption);
    let status_reason = body["status_reason"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let superseded = body["superseded_by_adoption"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let handle = adoption_handle(adoption);

    if status_reason.is_none() && superseded.is_none() && handle.is_none() {
        return;
    }
    if let Some(reason) = status_reason {
        ui.add_space(2.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(format!("Adoption status note: {reason}"))
                    .size(11.0_f32)
                    .color(p.muted),
            )
            .wrap(),
        );
    }
    if handle.is_some() || superseded.is_some() {
        ui.add_space(2.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
            if let Some(h) = &handle {
                if ui
                    .small_button(format!("{h} ↗"))
                    .on_hover_text("Open first-class adoption record")
                    .clicked()
                {
                    *open_ref = Some(h.clone());
                }
            }
            if let Some(sup) = superseded {
                if ui
                    .small_button(format!("Superseded by {sup} ↗"))
                    .on_hover_text("Open superseding rollback adoption record")
                    .clicked()
                {
                    *open_ref = Some(sup.to_owned());
                }
            }
        });
    }
}

fn disposition_color(kind: &str, p: theme::Palette) -> Color32 {
    match kind {
        "supported" | "confirmed" | "consistent" => TEAL,
        "adopted" | "change" | "activate" | "adopted_and_under_observation" => {
            ADOPTION_ANTIQUE_BRASS
        }
        "observed" | "assessed" | "revisit" => PURPLE,
        "refuted" | "rejected" | "regressed" | "contrary" | "rollback" => ROLLBACK_CORAL_CRIMSON,
        "closed" | "closed_no_change" | "no_change" => theme::ACCENT,
        "defer" | "deferred" | "open" | "undecided" | "investigating" | "awaiting_evidence" => {
            theme::BLUE
        }
        "uncertain" | "inconclusive" => p.amber,
        _ => p.muted,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NetworkNode {
    Input(usize),
    Hidden(usize),
    Output(usize),
}

impl App {
    fn appraisal_origin(&mut self, ui: &mut Ui, compact: bool) {
        let key = (self.work.clone(), self.persona.clone());
        let part = self.participation(&self.persona);
        let provenance = self.snapshot.appraisal_provenance.get(&key);
        let opened = ui
            .push_id(("appraisal-origin", &key), |ui| {
                appraisal::panel(ui, &part, provenance, compact, |id| {
                    self.label(id).to_owned()
                })
            })
            .inner;
        if let Some(reference) = opened {
            self.open_resource(ui.ctx(), reference);
        }
    }

    fn character_view_options(&mut self, ui: &mut Ui, observed_basis: Basis) {
        self.sync_character_input(ui);
        let manual_id = egui::Id::new((
            "character-input-manual",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let (next_label, next_tip) = if observed_basis == Basis::Baseline {
            (
                "Next (baseline)",
                "Next scheduled decision currently falls back to Enduring Climate baseline (no contextual appraisal active)",
            )
        } else {
            (
                "Next weather",
                "Passing Weather (v, (value, known), VAD) — evaluate active Enduring Climate (U, c, b, W, V) on the next scheduled decision input",
            )
        };
        let mut manual_click = false;
        for (view, label, tip) in [
            (InputView::Next, next_label, next_tip),
            (
                InputView::Recorded,
                "Recorded weather",
                "Passing Weather (v, (value, known), VAD) — evaluate active Enduring Climate (U, c, b, W, V) on the latest saved contextual appraisal",
            ),
            (
                InputView::Baseline,
                "Climate baseline",
                "Enduring Climate (U, c, b, W, V) at rest — evaluate with all situational inputs unknown (0.00, known=0)",
            ),
        ] {
            let resp = ui
                .selectable_value(&mut self.character_input, view, label)
                .on_hover_text(tip);
            if resp.clicked() || resp.changed() {
                manual_click = true;
            }
        }
        if manual_click {
            ui.data_mut(|data| data.insert_temp(manual_id, self.character_input));
        }
    }

    pub(super) fn character(&mut self, ui: &mut Ui) {
        let p = theme::palette(ui);
        let dark = p.dark;
        let work_filter_owned = (!self.work.is_empty()).then(|| self.work.clone());

        // --- ROW 1: Compact 40px Blender Studio Mind Control Ribbon ---
        let mut toggle_appraisal_drawer = false;
        let appraisal_drawer_id = egui::Id::new((
            "mind-studio-appraisal-drawer",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let drawer_open = ui
            .data(|d| d.get_temp::<bool>(appraisal_drawer_id))
            .unwrap_or(false);
        let ribbon_what_if = self.character_tab == 5;

        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    // Persona switcher: compact popup when > 4 personas, inline pills when <= 4 (zero JSON clones!)
                    let personas = self.records("personas");
                    let mut picked_persona: Option<String> = None;
                    if personas.len() > 4 {
                        let sel_rec = personas.iter().find(|r| s(&r["body"], "id") == self.persona);
                        let sel_label = sel_rec
                            .map(|r| s(&r["body"], "label"))
                            .filter(|l| !l.is_empty())
                            .unwrap_or_else(|| self.label(&self.persona))
                            .to_owned();
                        let sel_ep = sel_rec
                            .and_then(|r| r["body"]["epoch"].as_u64())
                            .unwrap_or(0);
                        let raw_hue = self.color(&self.persona);
                        let btn_fill = p.selection;
                        let btn_stroke = Stroke::new(
                            1.1_f32,
                            p.ink_on(raw_hue, btn_fill).gamma_multiply(0.75_f32),
                        );
                        let btn_resp = egui::Frame::new()
                            .fill(btn_fill)
                            .stroke(btn_stroke)
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(7, 3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    let (s_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(18.0_f32, 18.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    self.paint_persona_sigil(
                                        ui,
                                        s_rect,
                                        &self.persona,
                                        work_filter_owned.as_deref(),
                                    );
                                    ui.label(
                                        design::semibold(sel_label.as_str(), 12.5_f32)
                                            .color(p.ink_on(p.text, btn_fill)),
                                    );
                                    let (ep_lbl, ep_col) = if sel_ep == 0 {
                                        ("E0 · Seed".to_owned(), p.ink_on(p.muted, btn_fill))
                                    } else if sel_ep == 1 {
                                        ("E1".to_owned(), p.ink_on(TEAL, btn_fill))
                                    } else {
                                        (
                                            format!("E{sel_ep}"),
                                            p.ink_on(ADOPTION_ANTIQUE_BRASS, btn_fill),
                                        )
                                    };
                                    ui.label(
                                        RichText::new(ep_lbl)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(ep_col),
                                    );
                                    ui.label(
                                        RichText::new(format!("· {} ▾", personas.len()))
                                            .size(11.0_f32)
                                            .color(p.ink_on(p.muted, btn_fill)),
                                    );
                                });
                            })
                            .response;
                        let toggle = ui
                            .interact(
                                btn_resp.rect,
                                ui.id().with("mind-persona-switcher"),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Switch persona ({} in workspace)",
                                personas.len()
                            ));
                        toggle.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::ComboBox,
                                true,
                                format!("Persona switcher: {sel_label}"),
                            )
                        });
                        egui::Popup::from_toggle_button_response(&toggle)
                            .id(ui.id().with("mind-persona-switcher-popup"))
                            .gap(4.0_f32)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show(|ui| {
                                ui.set_min_width(210.0_f32);
                                egui::ScrollArea::vertical()
                                    .id_salt("mind-persona-switcher-scroll")
                                    .max_height(320.0_f32)
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 3.0_f32;
                                        for person_rec in personas {
                                            let b = &person_rec["body"];
                                            let id = s(b, "id");
                                            let ep = b["epoch"].as_u64().unwrap_or(0);
                                            let is_sel = self.persona == id;
                                            let row_hue = self.color(id);
                                            let row_fill = if is_sel {
                                                p.selection
                                            } else {
                                                p.field
                                            };
                                            let row_stroke = if is_sel {
                                                Stroke::new(
                                                    1.0_f32,
                                                    p.ink_on(row_hue, row_fill)
                                                        .gamma_multiply(0.75_f32),
                                                )
                                            } else {
                                                Stroke::new(0.75_f32, p.hairline)
                                            };
                                            let row_resp = egui::Frame::new()
                                                .fill(row_fill)
                                                .stroke(row_stroke)
                                                .corner_radius(5)
                                                .inner_margin(egui::Margin::symmetric(7, 4))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                        let (s_rect, _) = ui.allocate_exact_size(
                                                            egui::vec2(18.0_f32, 18.0_f32),
                                                            egui::Sense::hover(),
                                                        );
                                                        self.paint_persona_sigil(
                                                            ui,
                                                            s_rect,
                                                            id,
                                                            work_filter_owned.as_deref(),
                                                        );
                                                        ui.label(
                                                            design::semibold(s(b, "label"), 12.5_f32)
                                                                .color(if is_sel {
                                                                    p.ink_on(p.text, row_fill)
                                                                } else {
                                                                    p.ink_on(row_hue, row_fill)
                                                                }),
                                                        );
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                let (ep_lbl, ep_col) = if ep == 0 {
                                                                    (
                                                                        "E0 · Seed".to_owned(),
                                                                        p.ink_on(p.muted, row_fill),
                                                                    )
                                                                } else if ep == 1 {
                                                                    (
                                                                        "E1".to_owned(),
                                                                        p.ink_on(TEAL, row_fill),
                                                                    )
                                                                } else {
                                                                    (
                                                                        format!("E{ep}"),
                                                                        p.ink_on(
                                                                            ADOPTION_ANTIQUE_BRASS,
                                                                            row_fill,
                                                                        ),
                                                                    )
                                                                };
                                                                ui.label(
                                                                    RichText::new(ep_lbl)
                                                                        .monospace()
                                                                        .size(10.5_f32)
                                                                        .color(ep_col),
                                                                );
                                                            },
                                                        );
                                                    });
                                                })
                                                .response;
                                            let click = ui
                                                .interact(
                                                    row_resp.rect,
                                                    ui.id().with(("mind-persona-popup-item", id)),
                                                    egui::Sense::click(),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                                            if click.clicked() {
                                                picked_persona = Some(id.to_owned());
                                                ui.close();
                                            }
                                        }
                                    });
                            });
                    } else {
                        for person_rec in personas {
                            let b = &person_rec["body"];
                            let id = s(b, "id");
                            let ep = b["epoch"].as_u64().unwrap_or(0);
                            let is_sel = self.persona == id;
                            let raw_hue = self.color(id);
                            let chip_fill = if is_sel { p.selection } else { p.field };
                            let chip_hue_ink = p.ink_on(raw_hue, chip_fill);
                            let chip_stroke = if is_sel {
                                Stroke::new(1.1_f32, chip_hue_ink.gamma_multiply(0.75_f32))
                            } else {
                                Stroke::new(0.85_f32, p.border)
                            };
                            let resp = egui::Frame::new()
                                .fill(chip_fill)
                                .stroke(chip_stroke)
                                .corner_radius(6)
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                        let (s_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(18.0_f32, 18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            s_rect,
                                            id,
                                            work_filter_owned.as_deref(),
                                        );
                                        ui.label(
                                            design::semibold(s(b, "label"), 12.5_f32).color(
                                                if is_sel {
                                                    p.ink_on(p.text, chip_fill)
                                                } else {
                                                    chip_hue_ink
                                                },
                                            ),
                                        );
                                        let (ep_lbl, ep_col) = if ep == 0 {
                                            ("E0 · Seed".to_owned(), p.ink_on(p.muted, chip_fill))
                                        } else if ep == 1 {
                                            ("E1".to_owned(), p.ink_on(TEAL, chip_fill))
                                        } else {
                                            (
                                                format!("E{ep}"),
                                                p.ink_on(ADOPTION_ANTIQUE_BRASS, chip_fill),
                                            )
                                        };
                                        ui.label(
                                            RichText::new(ep_lbl)
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(ep_col),
                                        );
                                    });
                                })
                                .response;
                            let click = ui
                                .interact(
                                    resp.rect,
                                    ui.id().with(("mind-persona-pill", id)),
                                    egui::Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if click.clicked() {
                                picked_persona = Some(id.to_owned());
                            }
                        }
                    }
                    if let Some(pid) = picked_persona {
                        self.persona = pid;
                    }

                    if self.home_index.activities.len() > 1 {
                        ui.separator();
                        let cur_title = widgets::short_text(self.task_title(), 32);
                        let mut picked_work = None;
                        egui::ComboBox::from_id_salt("character-lab-activity")
                            .selected_text(cur_title)
                            .width(205.0_f32)
                            .show_ui(ui, |ui| {
                                for act in &self.home_index.activities {
                                    if ui
                                        .selectable_label(
                                            act.id == self.work,
                                            widgets::short_text(&act.title, 48),
                                        )
                                        .on_hover_text(&act.title)
                                        .clicked()
                                    {
                                        picked_work = Some(act.id.clone());
                                    }
                                }
                            });
                        if let Some(work) = picked_work {
                            self.select_activity(&work);
                        }
                    }

                    ui.separator();
                    let key = (self.work.clone(), self.persona.clone());
                    let part = self.participation(&self.persona);
                    let provenance = self.snapshot.appraisal_provenance.get(&key);
                    let observed_basis = Basis::observed(&part, provenance);
                    let reconsider_due =
                        provenance.is_some_and(|v| v["reconsideration"]["due"] == true);
                    let (basis_tag, basis_col) = match observed_basis {
                        Basis::Contextual => ("Contextual", TEAL),
                        Basis::Baseline => ("Baseline", theme::ACCENT),
                        Basis::Pending => ("Pending", p.muted),
                        Basis::NoParticipation => ("Inactive", p.muted),
                        Basis::Unknown => ("Appraisal", p.muted),
                    };

                    if ribbon_what_if {
                        self.sync_character_input(ui);
                        let ribbon_synth_id =
                            egui::Id::new(("what-if-synth-state", &self.root, &self.persona));
                        let what_if_n = ui
                            .data(|d| d.get_temp::<WhatIfSynthState>(ribbon_synth_id))
                            .map_or(0, |s| s.values.len());
                        let total_inputs = fast_contract().inputs.len();
                        let sandbox_label =
                            format!("What-If Sandbox · {what_if_n}/{total_inputs}");
                        design::pill_tag(ui, &sandbox_label, PURPLE, false, true)
                            .on_hover_text(format!(
                                "What-If Synth sandbox override active ({what_if_n}/{total_inputs} channels set) — live compass & VAD reflect local faders instead of workspace appraisal ({basis_tag}). Switch tabs to inspect workspace weather."
                            ));
                    } else {
                        self.character_view_options(ui, observed_basis);

                        // Collapsible Appraisal Provenance Drawer Chip (replaces the 175px dead wall!)
                        let chevron = if drawer_open { "▴" } else { "▾" };
                        let chip_text = if reconsider_due {
                            format!("● {basis_tag} · Due {chevron}")
                        } else {
                            format!("Appraisal · {basis_tag} {chevron}")
                        };
                        let raw_chip_hue = if reconsider_due {
                            theme::ACCENT
                        } else {
                            basis_col
                        };
                        let chip_tint = p.ink(raw_chip_hue);
                        let chip_fill = if drawer_open {
                            p.selection
                        } else if dark {
                            chip_tint.gamma_multiply(0.13_f32)
                        } else {
                            p.panel.lerp_to_gamma(chip_tint, 0.14_f32)
                        };
                        let chip_text_col = if drawer_open {
                            p.ink_on(p.text, chip_fill)
                        } else {
                            p.ink_on(raw_chip_hue, chip_fill)
                        };
                        let drawer_btn = egui::Button::new(
                            RichText::new(chip_text)
                                .size(11.5_f32)
                                .color(chip_text_col),
                        )
                        .small()
                        .fill(chip_fill)
                        .stroke(Stroke::new(
                            if dark { 0.85_f32 } else { 1.0_f32 },
                            chip_tint.gamma_multiply(if drawer_open {
                                0.72_f32
                            } else if dark {
                                0.40_f32
                            } else {
                                0.55_f32
                            }),
                        ));
                        if ui
                            .add(drawer_btn)
                            .on_hover_text("Toggle next decision appraisal inputs, conditions, and provenance history")
                            .clicked()
                        {
                            toggle_appraisal_drawer = true;
                        }
                    }
                });
            });

        if toggle_appraisal_drawer {
            ui.data_mut(|d| d.insert_temp(appraisal_drawer_id, !drawer_open));
        }

        let person = self.selected_person();
        let Some(character) = self.snapshot.characters.get(&self.persona).map(Arc::clone) else {
            ui.add_space(6.0_f32);
            let mut e0_lens = if matches!(self.character_tab, 6 | 8) {
                1usize
            } else {
                0usize
            };
            let e0_tabs: [(usize, &str, Option<usize>); 2] = [
                (0, "Seed & Origin", None),
                (1, "Life & Bonds", None),
            ];
            if design::segmented_tabs(
                ui,
                ("character-lab-e0-lenses", &self.persona),
                &mut e0_lens,
                &e0_tabs,
                Some(self.color(&self.persona)),
            ) {
                self.character_tab = if e0_lens == 1 { 6 } else { 0 };
            }
            ui.add_space(6.0_f32);
            if e0_lens == 1 {
                let avail_h = ui.available_height().max(180.0_f32);
                let split = ui.available_width() >= 920.0_f32 && avail_h >= 420.0_f32;
                self.character_life_bonds_lens(ui, avail_h, split);
                return;
            }
            let hue = self.color(&self.persona);
            let label = s(&person, "label");
            let display_name = if label.is_empty() {
                self.label(&self.persona).to_owned()
            } else {
                label.to_owned()
            };
            let seed_text = s(&person, "seed").trim().to_owned();
            let seed_author = s(&person, "seed_author").trim().to_owned();
            let provider_model = s(&person["provider"], "model").trim().to_owned();
            let origin = parse_persona_origin(&person);
            let origin_desc = match &origin {
                ai_personas::neural::protocol::PersonaOrigin::FreshSeed => {
                    "Fresh seed (Birth Sanctum — awaiting initial E1 compass activation)".to_owned()
                }
                ai_personas::neural::protocol::PersonaOrigin::ImportedProse { source } => {
                    format!("Imported prose seed ({source})")
                }
                ai_personas::neural::protocol::PersonaOrigin::ImportedCompass {
                    package_digest,
                    source,
                } => format!(
                    "Imported compass ({source} · {})",
                    short_digest(package_digest)
                ),
            };
            card(ui)
                .inner_margin(egui::Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 4.0_f32);
                        ui.label(
                            design::semibold(display_name.as_str(), 16.0_f32).color(p.ink(hue)),
                        );
                        design::pill_tag(ui, "E0 · Seed", p.muted, true, false);
                        if !provider_model.is_empty() {
                            design::pill_tag(ui, provider_model.as_str(), p.blue, false, false);
                        }
                    });
                    ui.add_space(4.0_f32);
                    ui.label(
                        RichText::new(origin_desc)
                            .size(12.0_f32)
                            .color(p.muted),
                    );
                    if !seed_author.is_empty() {
                        ui.small(format!("Seed author: {seed_author}"));
                    }
                    if !seed_text.is_empty() {
                        ui.add_space(8.0_f32);
                        eyebrow(ui, "Seed & initial orientation");
                        ui.add_space(3.0_f32);
                        document::message_markdown(ui, &seed_text);
                    } else {
                        ui.add_space(6.0_f32);
                        ui.weak("This unborn persona has not adopted its Epoch 1 numerical character model yet. Once activated, its 18→12 Synaptic Cathedral, Compass, and What-If Synth will unlock here.");
                    }
                    ui.add_space(8.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Open Life & Bonds →").clicked() {
                            self.character_tab = 6;
                        }
                    });
                });
            return;
        };

        let epoch = person["epoch"].as_u64().unwrap_or(0);
        let counts = self.character_counts(ui, epoch);
        let revision_count = counts.revision_count;
        let dev_questions = counts.dev_questions;

        // Smart default: if evolved persona has 0 switches/proposals on selected task while
        // workspace-wide history has switches/proposals, default Development to Across all tasks.
        self.sync_development_scope(
            ui,
            counts.task_has_evolution,
            counts.any_task_has_evolution,
        );

        let dev_decisions = if self.development_all_work {
            counts.dev_decisions_all
        } else {
            counts.dev_decisions_task
        };
        let development_count = if dev_decisions > 0 {
            dev_decisions
        } else {
            dev_questions
        };
        let comparison_count = counts.comparison_count;

        // Optional expandable Appraisal Provenance Drawer (0px tall when collapsed or overridden by What-If!)
        if drawer_open && !ribbon_what_if {
            ui.add_space(6.0_f32);
            self.appraisal_origin(ui, true);
        }

        ui.add_space(6.0_f32);

        // --- ROW 2: 5 Unified Sculptural Inspection Lenses (Studio segmented_tabs) ---
        let active_lens: usize = match self.character_tab {
            0 => 0,
            1 | 2 | 9 => 1,
            3 | 4 | 7 | 10 => 2,
            5 => 3,
            6 | 8 => 4,
            _ => 0,
        };
        let proof_summary = self.cached_six_rung_proof(ui, &character, epoch);
        let revision_lens_label = proof_summary.lens_tab_label(epoch);
        let matching_rfc_count = self
            .fabric
            .pending_proposals
            .iter()
            .filter(|prop| prop.actor == self.persona)
            .count();
        let mut selected_lens = active_lens;
        let lens_items: [(usize, &str, Option<usize>); 5] = [
            (0, "Stance & Voice", None),
            (
                1,
                "Synaptic Cathedral",
                Some(character.model.parameters.len()),
            ),
            (
                2,
                revision_lens_label.as_str(),
                (matching_rfc_count > 0).then_some(matching_rfc_count),
            ),
            (3, "What-If Synth", None),
            (4, "Life & Bonds", None),
        ];
        if design::segmented_tabs(
            ui,
            ("character-lab-lenses", &self.persona),
            &mut selected_lens,
            &lens_items,
            Some(self.color(&self.persona)),
        ) {
            self.character_tab = match selected_lens {
                0 => 0,
                1 => 1,
                2 => {
                    if comparison_count > 0 || epoch > 1 || matching_rfc_count > 0 {
                        10
                    } else {
                        4
                    }
                }
                3 => 5,
                4 => 6,
                _ => 0,
            };
        }
        ui.add_space(4.0_f32);

        // Lens 2 (Synaptic Cathedral) gets 100% full width so all 18 inputs + VAD + H + 12 outputs
        // and the 2-pane Parameter Matrix + Heatmap shine unclipped above the fold!
        if matches!(self.character_tab, 1 | 2 | 9) {
            self.character_cathedral_lens(
                ui,
                &person,
                &character,
                epoch,
                counts.latest_char_use_decision.as_ref(),
            );
            return;
        }

        // Compute canonical evaluation + memoized live What-If override for the Persistent Left Mind Stage
        let contract = fast_contract();
        let synth_id = egui::Id::new(("what-if-synth-state", &self.root, &self.persona));
        let synth_state = ui
            .data(|d| d.get_temp::<WhatIfSynthState>(synth_id))
            .unwrap_or_default();
        let live_what_if = self.character_tab == 5;
        let what_if_cache_id = egui::Id::new(("what-if-eval-cache", &self.root, &self.persona));
        let what_if_eval: Option<(Evaluation, bool)> = if live_what_if {
            let cached = resolve_what_if_eval(
                ui,
                what_if_cache_id,
                &character,
                contract,
                &synth_state.values,
            );
            let is_ctx = !synth_state.values.is_empty();
            cached.current.ok().map(|ev| ((*ev).clone(), is_ctx))
        } else {
            None
        };

        let base_eval_pair = self.evaluation(self.character_input);
        let stage_eval_pair = what_if_eval.as_ref().or(base_eval_pair.as_ref());
        let stage_provenance_age = if !live_what_if
            && stage_eval_pair.is_some_and(|(_, contextual)| *contextual)
        {
            let prov_key = (self.work.clone(), self.persona.clone());
            self.snapshot
                .appraisal_provenance
                .get(&prov_key)
                .and_then(|v| v["accepted_decisions_since"].as_u64())
        } else {
            None
        };
        let history = if live_what_if {
            None
        } else {
            self.character_history_from_refs(ui, &counts.recent_history_refs)
        };
        let stage_character_state = self.cached_character_state(
            ui,
            &character,
            contract,
            stage_eval_pair,
            live_what_if,
            history.as_ref(),
            stage_provenance_age,
        );

        // --- PERSISTENT SPLIT-STAGE LIVING MIND STUDIO ---
        let avail_w = ui.available_width();
        let raw_h = ui.available_height();
        let avail_h = raw_h.max(180.0_f32);
        let split = avail_w >= 920.0_f32 && raw_h >= 420.0_f32;

        if split {
            let left_w = (avail_w * 0.30_f32).clamp(300.0_f32, 344.0_f32);
            let right_w = (avail_w - left_w - 26.0_f32).max(360.0_f32);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0_f32;
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(left_w);
                        egui::ScrollArea::vertical()
                            .id_salt(("mind-stage-left", &self.persona))
                            .max_height(avail_h)
                            .show(ui, |ui| {
                                self.paint_left_mind_stage(
                                    ui,
                                    &person,
                                    &character,
                                    contract,
                                    epoch,
                                    stage_eval_pair,
                                    stage_character_state.as_deref(),
                                    stage_provenance_age,
                                    live_what_if,
                                    synth_state.values.len(),
                                    Some(avail_h),
                                );
                            });
                    },
                );
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(right_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(right_w);
                        self.character_right_lens(
                            ui,
                            &person,
                            &character,
                            contract,
                            epoch,
                            proof_summary.as_ref(),
                            revision_count,
                            dev_questions,
                            development_count,
                            comparison_count,
                            base_eval_pair.as_ref(),
                            stage_character_state.as_deref(),
                            counts.latest_stance.as_ref(),
                            &counts.recent_activation_indices,
                            synth_id,
                            avail_h,
                            true,
                        );
                    },
                );
            });
        } else {
            egui::ScrollArea::vertical()
                .id_salt(("mind-stage-stacked", &self.persona, self.character_tab))
                .show(ui, |ui| {
                    self.paint_left_mind_stage(
                        ui,
                        &person,
                        &character,
                        contract,
                        epoch,
                        stage_eval_pair,
                        stage_character_state.as_deref(),
                        stage_provenance_age,
                        live_what_if,
                        synth_state.values.len(),
                        None,
                    );
                    ui.add_space(10.0_f32);
                    ui.separator();
                    ui.add_space(6.0_f32);
                    self.character_right_lens(
                        ui,
                        &person,
                        &character,
                        contract,
                        epoch,
                        proof_summary.as_ref(),
                        revision_count,
                        dev_questions,
                        development_count,
                        comparison_count,
                        base_eval_pair.as_ref(),
                        stage_character_state.as_deref(),
                        counts.latest_stance.as_ref(),
                        &counts.recent_activation_indices,
                        synth_id,
                        avail_h,
                        false,
                    );
                });
        }
    }

    fn sync_development_scope(
        &mut self,
        ui: &Ui,
        task_has_evolution: bool,
        any_task_has_evolution: bool,
    ) {
        let manual_id = egui::Id::new((
            "dev-scope-manual",
            &self.root,
            &self.persona,
            &self.work,
        ));
        if ui
            .data(|d| d.get_temp::<bool>(manual_id))
            .unwrap_or(false)
        {
            return;
        }
        if !task_has_evolution && any_task_has_evolution {
            self.development_all_work = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_left_mind_stage(
        &mut self,
        ui: &mut Ui,
        person: &Value,
        character: &data::Character,
        contract: &FeatureContract,
        epoch: u64,
        eval_pair: Option<&(Evaluation, bool)>,
        character_state: Option<&Value>,
        provenance_age: Option<u64>,
        is_what_if: bool,
        what_if_known_count: usize,
        rail_h: Option<f32>,
    ) {
        let stage_top_y = ui.cursor().top();
        let p = theme::palette(ui);
        let dark = p.dark;
        let person_label = s(person, "label");
        let display_name = if person_label.is_empty() {
            self.label(&self.persona).to_owned()
        } else {
            person_label.to_owned()
        };
        let hue = self.color(&self.persona);
        let hue_ink = p.ink(hue);
        let work_filter = (!self.work.is_empty()).then_some(self.work.as_str());
        let tight_stage = rail_h.is_some_and(|h| h < 680.0_f32);
        let stage_gap = if tight_stage { 2.0_f32 } else { 6.0_f32 };
        let sigil_sz = if tight_stage { 42.0_f32 } else { 48.0_f32 };
        let name_size = if tight_stage { 20.0_f32 } else { 22.0_f32 };

        // 1. Hero Sculptural Identity Plate
        card(ui)
            .inner_margin(egui::Margin::symmetric(10, if tight_stage { 5 } else { 8 }))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().interact_size.y = if tight_stage { 21.0_f32 } else { 24.0_f32 };
                ui.horizontal(|ui| {
                    let (av_rect, av_resp) = ui.allocate_exact_size(
                        egui::vec2(sigil_sz, sigil_sz),
                        egui::Sense::hover(),
                    );
                    if is_what_if {
                        if let Some((ev, ctx_active)) = eval_pair {
                            let mut spec = design::PersonaSigilSpec::seeded(&self.persona);
                            spec.epoch = epoch;
                            spec.contextual = *ctx_active;
                            let mut inc = [0.0_f32; 12];
                            let mut base = [0.0_f32; 12];
                            for (i, ax) in contract.outputs.iter().take(12).enumerate() {
                                inc[i] = ev
                                    .outputs
                                    .get(&ax.id)
                                    .map(|o| o.value as f32)
                                    .unwrap_or(0.0_f32);
                                base[i] = character
                                    .baseline
                                    .outputs
                                    .get(&ax.id)
                                    .map(|o| o.value as f32)
                                    .unwrap_or(0.0_f32);
                            }
                            spec.inclinations = Some(inc);
                            spec.baseline = Some(base);
                            let read_vad = |k: &str| {
                                ev.appraisal
                                    .features
                                    .get(k)
                                    .and_then(|f| f.value)
                                    .filter(|v| v.is_finite())
                                    .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
                            };
                            let (v_opt, a_opt, d_opt) = (
                                read_vad("valence"),
                                read_vad("arousal"),
                                read_vad("dominance"),
                            );
                            if v_opt.is_some() || a_opt.is_some() || d_opt.is_some() {
                                spec.vad = Some([
                                    v_opt.unwrap_or(0.0_f32),
                                    a_opt.unwrap_or(0.0_f32),
                                    d_opt.unwrap_or(0.0_f32),
                                ]);
                            }
                            design::persona_sigil(ui, av_rect, &display_name, hue, &spec);
                        } else {
                            self.paint_persona_sigil(ui, av_rect, &self.persona, work_filter);
                        }
                    } else {
                        self.paint_persona_sigil(ui, av_rect, &self.persona, work_filter);
                    }
                    av_resp.on_hover_text(format!("{display_name} · live Optical Astrolabe sigil"));
                    ui.add_space(6.0_f32);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        ui.horizontal_wrapped(|ui| {
                            // Pure persona name only inside safe display serif (never arrows!)
                            ui.label(design::safe_display_serif(&display_name, name_size, hue_ink));
                            if epoch > 0 {
                                theme::badge(ui, &format!("Epoch {epoch}"), hue);
                            } else {
                                theme::badge(ui, "Unactivated", p.muted);
                            }
                        });
                        let persona_origin = parse_persona_origin(person);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 2.0_f32);
                            paint_persona_origin_badge(ui, &persona_origin, epoch, p);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{}\u{00A0}in · {}\u{00A0}hid · {}\u{00A0}out · {}\u{00A0}coeff",
                                        contract.inputs.len(),
                                        character.model.hidden_units,
                                        contract.outputs.len(),
                                        character.model.parameters.len(),
                                    ))
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        });
                    });
                });
                ui.add_space(4.0_f32);
                let (diff_label, diff_tone, diff_extra) = if let Some((ev, is_ctx)) = eval_pair {
                    if *is_ctx {
                        let shifted = contract
                            .outputs
                            .iter()
                            .filter(|ax| {
                                let cur = ev.outputs.get(&ax.id).map(|o| o.value).unwrap_or(0.0);
                                let base = character
                                    .baseline
                                    .outputs
                                    .get(&ax.id)
                                    .map(|o| o.value)
                                    .unwrap_or(0.0);
                                (cur - base).abs() >= 1e-4_f64
                            })
                            .count();
                        (
                            format!("Out Δ {shifted}/{} vs base", contract.outputs.len()),
                            if shifted > 0 { PURPLE } else { p.muted },
                            Some("Passing Weather (v, (value, known), VAD) shifting Enduring Climate (U, c, b, W, V)."),
                        )
                    } else if let Some(e1_base) = &character.epoch1_baseline {
                        let shifted = contract
                            .outputs
                            .iter()
                            .filter(|ax| {
                                let cur = ev.outputs.get(&ax.id).map(|o| o.value).unwrap_or(0.0);
                                let e1 = e1_base.outputs.get(&ax.id).map(|o| o.value).unwrap_or(0.0);
                                (cur - e1).abs() >= 1e-4_f64
                            })
                            .count();
                        (
                            format!("Base Δ {shifted}/{} vs E1", contract.outputs.len()),
                            if shifted > 0 { PURPLE } else { p.amber },
                            Some("Baseline uses all-unknown inputs (0.00, known=0): zero baseline diff does not rule out contextual weight shifts."),
                        )
                    } else {
                        (
                            "Out Δ baseline only".to_owned(),
                            p.muted,
                            Some("All-unknown baseline (0.00, known=0); contextual inputs move Passing Weather needles."),
                        )
                    }
                } else {
                    ("Out Δ —".to_owned(), p.muted, None)
                };
                paint_identity_triptych(
                    ui,
                    &character.baseline.model,
                    Some(&character.numerical),
                    &diff_label,
                    diff_tone,
                    diff_extra,
                    p,
                );
            });

        ui.add_space(stage_gap);

        let Some((evaluation, contextual)) = eval_pair else {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "Evaluation unavailable",
                "No numerical evaluation is available for the selected basis.",
                |_| {},
            );
            return;
        };

        let view = self.character_input;
        let same_model = evaluation.model == character.baseline.model;

        let e1_available = epoch > 1 && character.epoch1.is_some();
        let ghost_toggle_id = egui::Id::new((
            "hero-compass-e1-ghost",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let e1_cache_id = egui::Id::new((
            "hero-compass-e1-eval",
            &self.root,
            &self.persona,
            &self.work,
        ));
        let state_summary = character_state
            .and_then(|st| st.get("summary"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());

        // 2. Unclipped 12-Axis Character Compass Card
        card(ui)
            .inner_margin(egui::Margin::symmetric(10, if tight_stage { 5 } else { 7 }))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 3.0_f32;
                let mut show_e1_ghost = e1_available
                    && ui.data(|d| {
                        d.get_temp::<bool>(ghost_toggle_id)
                            .unwrap_or(is_what_if && e1_available)
                    });
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 22.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                        eyebrow(ui, "12-axis compass");
                        if is_what_if {
                            theme::badge(
                                ui,
                                &format!("Synth · {what_if_known_count}/18"),
                                PURPLE,
                            );
                        }
                        if e1_available {
                            let ghost_tint = p.ink(GHOST_BRONZE);
                            let chip_fill = if show_e1_ghost {
                                ghost_tint.gamma_multiply(if dark { 0.18_f32 } else { 0.13_f32 })
                            } else {
                                p.field
                            };
                            let chip_text_col = if show_e1_ghost {
                                p.ink_on(GHOST_BRONZE, chip_fill)
                            } else {
                                p.ink_on(p.muted, chip_fill)
                            };
                            let chip = egui::Button::new(
                                design::medium("┄ E1 ghost", 11.0_f32).color(chip_text_col),
                            )
                            .small()
                            .fill(chip_fill)
                            .stroke(Stroke::new(
                                if show_e1_ghost { 1.0_f32 } else { 0.85_f32 },
                                if show_e1_ghost {
                                    ghost_tint.gamma_multiply(0.65_f32)
                                } else {
                                    p.border
                                },
                            ))
                            .wrap_mode(egui::TextWrapMode::Extend);
                            if ui
                                .add(chip)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(if show_e1_ghost {
                                    "Hide Epoch 1 genesis dashed overlay and radial drift stems"
                                } else {
                                    "Overlay Epoch 1 genesis dashed silhouette and radial drift stems"
                                })
                                .clicked()
                            {
                                show_e1_ghost = !show_e1_ghost;
                                ui.data_mut(|d| d.insert_temp(ghost_toggle_id, show_e1_ghost));
                            }
                        }
                    });
                });
                let e1_resolved = if show_e1_ghost {
                    resolve_hero_e1_eval(
                        ui,
                        e1_cache_id,
                        character,
                        contract,
                        evaluation,
                        *contextual,
                    )
                } else {
                    None
                };
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 16.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                        ui.label(
                            RichText::new(if is_what_if {
                                if *contextual {
                                    "● Passing Weather (What-If)"
                                } else {
                                    "● Enduring Climate (baseline)"
                                }
                            } else if *contextual {
                                "● Passing Weather (contextual)"
                            } else {
                                "● Enduring Climate (baseline)"
                            })
                            .size(10.5_f32)
                            .color(hue_ink),
                        );
                        if *contextual {
                            ui.label(
                                RichText::new("○ Climate baseline")
                                    .size(10.5_f32)
                                    .color(p.muted),
                            );
                        }
                        if let Some((_, same_app)) = &e1_resolved {
                            ui.label(
                                RichText::new(if *same_app { "┄ E1 (same)" } else { "┄ E1 (base)" })
                                    .size(10.5_f32)
                                    .color(p.ink(GHOST_BRONZE)),
                            );
                        }
                    });
                });
                let mut active_vials = 0usize;
                let mut neutral_vials = 0usize;
                for axis in &contract.inputs {
                    if let Some(v) = evaluation
                        .appraisal
                        .features
                        .get(&axis.id)
                        .and_then(|f| f.value)
                        .filter(|v| v.is_finite())
                    {
                        if v.abs() < 1e-6_f64 {
                            neutral_vials += 1;
                        } else {
                            active_vials += 1;
                        }
                    }
                }
                let total_channels = contract.inputs.len();
                let untested_vials = total_channels.saturating_sub(active_vials + neutral_vials);
                let has_recorded_contextual = !is_what_if
                    && view == InputView::Next
                    && active_vials == 0
                    && neutral_vials == 0
                    && self.evaluation(InputView::Recorded).is_some_and(|(ev, ctx)| {
                        ctx && ev.appraisal.features.values().any(|f| f.value.is_some())
                    });

                ui.add_space(if tight_stage { 1.0_f32 } else { 3.0_f32 });
                let max_well_h = rail_h.map(|avail_h| {
                    let used_above = (ui.cursor().top() - stage_top_y).max(0.0_f32);
                    let row_w = ui.available_width().max(220.0_f32);
                    let estimate_pole_rows =
                        |label_chars: usize, poles: &[(&str, f64)], tag_relative_low: bool| -> usize {
                            if poles.is_empty() {
                                return 0;
                            }
                            let mut rows = 1usize;
                            let mut x = label_chars as f32 * 7.2_f32;
                            for &(axis, val) in poles {
                                let extra = if tag_relative_low && val > -0.20_f64 {
                                    6usize
                                } else {
                                    0usize
                                };
                                let chip_w =
                                    (axis.len() + 6 + extra) as f32 * 7.2_f32 + 16.0_f32;
                                if x > 0.0_f32 && x + 5.0_f32 + chip_w > row_w {
                                    rows += 1;
                                    x = chip_w;
                                } else {
                                    x += if x > 0.0_f32 { 5.0_f32 + chip_w } else { chip_w };
                                }
                            }
                            rows
                        };
                    let (dom_rows, res_rows) = character_state
                        .map(|st| {
                            let dom = parse_poles(st, "dominant_poles");
                            let res = parse_poles(st, "restrained_poles");
                            let res_heading_len = if res.iter().all(|(_, v)| *v > -0.20_f64) {
                                "Relative low".len()
                            } else {
                                "Restrained".len()
                            };
                            (
                                estimate_pole_rows("Dominant".len(), &dom, false),
                                estimate_pole_rows(res_heading_len, &res, true),
                            )
                        })
                        .unwrap_or((0, 0));
                    let rows_h = |r: usize| -> f32 {
                        if r == 0 {
                            0.0_f32
                        } else {
                            r as f32 * 22.0_f32 + (r - 1) as f32 * 3.0_f32
                        }
                    };
                    let poles_h = if dom_rows > 0 || res_rows > 0 {
                        11.0_f32
                            + rows_h(dom_rows)
                            + rows_h(res_rows)
                            + if dom_rows > 0 && res_rows > 0 {
                                4.5_f32
                            } else {
                                0.0_f32
                            }
                    } else {
                        0.0_f32
                    };
                    let vad_h = estimate_vad_meter_height(
                        evaluation,
                        character_state,
                        is_what_if,
                        tight_stage,
                    );
                    let freshness_h = if !is_what_if
                        && (view == InputView::Baseline
                            || view == InputView::Recorded
                            || character_state
                                .and_then(|st| st.get("appraisal_age_decisions"))
                                .and_then(Value::as_u64)
                                .or(provenance_age)
                                .is_some())
                    {
                        if tight_stage { 24.0_f32 } else { 28.0_f32 }
                    } else {
                        0.0_f32
                    };
                    // 3-vial weather channel strip (~26px) replaces the ~195px redundant abbreviation card
                    let vials_h =
                        26.0_f32 + if has_recorded_contextual { 26.0_f32 } else { 0.0_f32 };
                    let card_pad_and_gap = if tight_stage { 10.0_f32 } else { 16.0_f32 };
                    let below_well =
                        vials_h + poles_h + card_pad_and_gap + vad_h + freshness_h + 6.0_f32;
                    let well_floor = if tight_stage { 224.0_f32 } else { 228.0_f32 };
                    (avail_h - used_above - below_well).clamp(well_floor, 240.0_f32)
                });
                let focus_id = egui::Id::new((
                    "stance-inline-path-axis",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));
                let cathedral_pin_id = egui::Id::new((
                    "synaptic-cathedral-pin",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));
                let cathedral_pinned_axis: Option<String> = ui
                    .data(|d| d.get_temp::<Option<NetworkNode>>(cathedral_pin_id).flatten())
                    .and_then(|node| match node {
                        NetworkNode::Output(idx) => contract.outputs.get(idx).map(|o| o.id.clone()),
                        _ => None,
                    });
                let default_compass_axis: Option<String> = contract
                    .outputs
                    .iter()
                    .filter_map(|ax| {
                        let v = evaluation.outputs.get(&ax.id)?.value;
                        v.is_finite().then_some((ax.id.as_str(), v.abs()))
                    })
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(id, _)| id.to_owned());
                let active_focus_axis = ui
                    .data(|d| d.get_temp::<String>(focus_id))
                    .filter(|id| contract.outputs.iter().any(|o| o.id == *id))
                    .or_else(|| cathedral_pinned_axis.clone())
                    .or(default_compass_axis);
                let selected_from_compass = paint_hero_compass(
                    ui,
                    contract,
                    evaluation,
                    &character.baseline,
                    *contextual,
                    e1_resolved.as_ref().map(|(ev, same)| (ev, *same)),
                    active_focus_axis.as_deref(),
                    state_summary,
                    max_well_h,
                    tight_stage,
                    hue,
                    p,
                );
                if let Some(clicked_axis) = selected_from_compass {
                    ui.data_mut(|d| {
                        d.insert_temp(focus_id, clicked_axis.clone());
                        if cathedral_pinned_axis.is_some() {
                            if let Some(out_idx) = contract
                                .outputs
                                .iter()
                                .position(|o| o.id == clicked_axis)
                            {
                                d.insert_temp(cathedral_pin_id, Some(NetworkNode::Output(out_idx)));
                            }
                        }
                    });
                    ui.ctx().request_repaint();
                }

                // Compact 3-Vial Weather Channel Strip (Untested k=0 · Checked Neutral k=1 · Active v≠0, k=1)
                ui.add_space(4.0_f32);
                let strip_w = ui.available_width().max(200.0_f32);
                let (vial_rect, vial_resp) =
                    ui.allocate_exact_size(egui::vec2(strip_w, 22.0_f32), egui::Sense::hover());
                let vp = ui.painter_at(vial_rect);
                let vial_bg = if dark { p.plinth } else { p.field };
                vp.rect(
                    vial_rect,
                    5.0_f32,
                    vial_bg,
                    Stroke::new(0.85_f32, p.border),
                    egui::StrokeKind::Inside,
                );
                let col_w = strip_w / 3.0_f32;
                let cy = vial_rect.center().y;
                let sapph_ink = p.ink_on(p.blue, vial_bg);
                let em_ink = p.ink_on(TEAL, vial_bg);
                let muted_ink = p.ink_on(p.muted, vial_bg);
                let vials = [
                    (0usize, format!("{untested_vials} k=0"), muted_ink, untested_vials > 0),
                    (1usize, format!("{neutral_vials} 0.00·k=1"), sapph_ink, neutral_vials > 0),
                    (2usize, format!("{active_vials} v≠0·k=1"), em_ink, active_vials > 0),
                ];
                for (slot_i, label, col, lit) in vials {
                    let x0 = vial_rect.left() + slot_i as f32 * col_w;
                    if slot_i > 0 {
                        vp.line_segment(
                            [
                                egui::pos2(x0, vial_rect.top() + 4.0_f32),
                                egui::pos2(x0, vial_rect.bottom() - 4.0_f32),
                            ],
                            Stroke::new(0.75_f32, p.hairline),
                        );
                    }
                    let text_col = if lit {
                        col
                    } else if dark {
                        muted_ink.gamma_multiply(0.72_f32)
                    } else {
                        p.muted_subtle()
                    };
                    let g = vp.layout_no_wrap(label, FontId::monospace(9.5_f32), text_col);
                    let total_w = 11.0_f32 + g.size().x;
                    let start_x = x0 + ((col_w - total_w) * 0.5_f32).max(4.0_f32);
                    let dot_c = egui::pos2(start_x + 3.5_f32, cy);
                    match slot_i {
                        0 => {
                            widgets::paint_dashed_circle(
                                &vp,
                                dot_c,
                                3.1_f32,
                                Stroke::new(
                                    1.0_f32,
                                    if lit {
                                        col
                                    } else {
                                        muted_ink.gamma_multiply(if dark {
                                            0.55_f32
                                        } else {
                                            0.70_f32
                                        })
                                    },
                                ),
                                6,
                            );
                        }
                        1 => {
                            let c = if lit {
                                col
                            } else {
                                sapph_ink.gamma_multiply(if dark { 0.42_f32 } else { 0.70_f32 })
                            };
                            vp.circle_filled(dot_c, 3.2_f32, c);
                            vp.circle_filled(dot_c, 1.1_f32, vial_bg);
                        }
                        _ => {
                            let c = if lit {
                                col
                            } else {
                                em_ink.gamma_multiply(if dark { 0.42_f32 } else { 0.70_f32 })
                            };
                            if lit {
                                vp.circle_filled(dot_c, 4.8_f32, c.gamma_multiply(0.24_f32));
                            }
                            vp.circle_filled(dot_c, 3.1_f32, c);
                        }
                    }
                    vp.galley(
                        egui::pos2(start_x + 10.5_f32, cy - g.size().y * 0.5_f32),
                        g,
                        text_col,
                    );
                }
                vial_resp.on_hover_text(format!(
                    "Passing Weather channel breakdown ({total_channels} channels):\n• {untested_vials} untested (k=0, hollow dashed) — omitted from evaluation\n• {neutral_vials} checked neutral (0.00 · k=1, sapphire) — explicitly evaluated at zero\n• {active_vials} active (v≠0 · k=1, emerald) — nonzero observed weather"
                ));

                if has_recorded_contextual {
                    ui.add_space(4.0_f32);
                    let mut load_recorded = false;
                    ui.scope(|ui| {
                        ui.spacing_mut().interact_size.y = 22.0_f32;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                            design::pill_tag(
                                ui,
                                &format!("{untested_vials}/{total_channels} untested (k=0) · baseline"),
                                p.amber,
                                true,
                                false,
                            );
                            if ui
                                .small_button("Load last recorded weather")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Switch to the latest saved contextual appraisal to inspect Passing Weather over Enduring Climate",
                                )
                                .clicked()
                            {
                                load_recorded = true;
                            }
                        });
                    });
                    if load_recorded {
                        self.character_input = InputView::Recorded;
                        let manual_id = egui::Id::new((
                            "character-input-manual",
                            &self.root,
                            &self.persona,
                            &self.work,
                        ));
                        ui.data_mut(|d| d.insert_temp(manual_id, InputView::Recorded));
                        ui.ctx().request_repaint();
                    }
                }
                if let Some(state) = character_state {
                    show_poles_strip(ui, state, contract, hue, p);
                }
            });

        ui.add_space(stage_gap);

        // 3. Recorded / Live-What-If VAD 3-Dial Tri-Meter (real finite data ONLY!)
        show_mind_stage_vad_meter(
            ui,
            evaluation,
            character_state,
            contract,
            (&character.model, epoch),
            is_what_if,
            tight_stage,
        );

        // 4. Compact Freshness Footer
        if !is_what_if {
            let freshness_age = if view == InputView::Baseline {
                None
            } else {
                character_state
                    .and_then(|st| st.get("appraisal_age_decisions"))
                    .and_then(Value::as_u64)
                    .or(provenance_age)
            };
            if freshness_age.is_some() || view == InputView::Baseline || view == InputView::Recorded {
                ui.add_space(if tight_stage { 2.0_f32 } else { 5.0_f32 });
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 22.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        if let Some(age) = freshness_age {
                            freshness_pill(ui, age);
                        }
                        let note = if view == InputView::Recorded {
                            if same_model {
                                "Saved numerical evaluation"
                            } else {
                                "Saved evaluation (earlier model)"
                            }
                        } else if view == InputView::Baseline {
                            "All appraisal inputs unknown"
                        } else {
                            "Next decision input"
                        };
                        ui.label(RichText::new(note).size(11.0_f32).color(p.muted));
                    });
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn character_right_lens(
        &mut self,
        ui: &mut Ui,
        person: &Value,
        character: &data::Character,
        contract: &FeatureContract,
        epoch: u64,
        proof: &evolution::SixRungProof,
        revision_count: usize,
        dev_questions: usize,
        development_count: usize,
        comparison_count: usize,
        base_eval_pair: Option<&(Evaluation, bool)>,
        character_state: Option<&Value>,
        latest_stance: Option<&LatestStance>,
        recent_activation_indices: &[usize],
        synth_id: egui::Id,
        avail_h: f32,
        split: bool,
    ) {
        match self.character_tab {
            0 => self.character_stance_lens(
                ui,
                person,
                character,
                contract,
                base_eval_pair,
                character_state,
                latest_stance,
                avail_h,
                split,
            ),
            3 | 4 | 7 | 10 => self.character_evolution_lens(
                ui,
                character,
                epoch,
                proof,
                revision_count,
                dev_questions,
                development_count,
                comparison_count,
                recent_activation_indices,
                avail_h,
                split,
            ),
            5 => self.character_what_if_lens(
                ui,
                character,
                contract,
                epoch,
                synth_id,
                avail_h,
                split,
            ),
            6 | 8 => self.character_life_bonds_lens(ui, avail_h, split),
            _ => self.character_stance_lens(
                ui,
                person,
                character,
                contract,
                base_eval_pair,
                character_state,
                latest_stance,
                avail_h,
                split,
            ),
        }
    }

    /// Lens 5: `Life & Bonds` — Unified Life Chronicle + Peer Relationships with compact
    /// right-aligned header toggle chips (zero 3rd stacked tab row!).
    fn character_life_bonds_lens(&mut self, ui: &mut Ui, avail_h: f32, split: bool) {
        let p = theme::palette(ui);
        let hue = self.color(&self.persona);
        let on_bonds = self.character_tab == 8;
        let toggle_chip = |ui: &mut Ui, label: &str, active: bool| -> bool {
            let fill = if active { p.wash(hue) } else { p.field };
            let ink = if active { p.ink_on(hue, fill) } else { p.muted };
            let border = if active { p.border_for(hue) } else { p.hairline };
            let rt = if active {
                design::semibold(label, 11.5_f32).color(ink)
            } else {
                design::medium(label, 11.5_f32).color(ink)
            };
            ui.add(
                egui::Button::new(rt)
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(5)
                    .small(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        };
        ui.horizontal(|ui| {
            eyebrow(
                ui,
                if on_bonds {
                    "Peer Relationships"
                } else {
                    "Life Chronicle"
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if toggle_chip(ui, "Peer Relationships", on_bonds) {
                    self.character_tab = 8;
                }
                if toggle_chip(ui, "Life Chronicle", !on_bonds) {
                    self.character_tab = 6;
                }
            });
        });
        ui.add_space(4.0_f32);
        design::divider_h(ui);
        ui.add_space(4.0_f32);
        if split {
            match self.character_tab {
                8 => self.show_relationships(ui),
                _ => self.life_history(ui),
            }
        } else {
            let pane_w = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::vec2(pane_w, avail_h.max(380.0_f32)),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_width(pane_w);
                    match self.character_tab {
                        8 => self.show_relationships(ui),
                        _ => self.life_history(ui),
                    }
                },
            );
        }
    }
}
