use super::*;
use super::super::revision_uses::{
    is_pre_4_tray_archive_error, render_pre_4_tray_archive_note,
};
use ai_personas::neural::{character_paths::Query, revision_uses::inspect_follow_up};
use std::{collections::VecDeque, path::Path, sync::OnceLock};

type Read = Arc<OnceLock<Result<Value, String>>>;
type FollowUpKey = (String, String, usize);

const FOLLOW_UP_CACHE_MAX: usize = 16;

fn follow_up_cache_id() -> egui::Id {
    egui::Id::new("development-follow-up-cache")
}

#[derive(Clone, Default)]
struct FollowUpCache {
    root: PathBuf,
    entries: VecDeque<(FollowUpKey, Read)>,
}

// The question revision and entry index identify immutable input. Only the
// selected entry of an expanded question starts a read.
fn comparison(ui: &Ui, root: &Path, owner: &str, question: &str, index: usize) -> Read {
    let cache_id = follow_up_cache_id();
    let key: FollowUpKey = (owner.to_owned(), question.to_owned(), index);
    let ctx = ui.ctx();
    ui.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<FollowUpCache>(cache_id);
        if cache.root.as_path() != root {
            cache.root = root.to_path_buf();
            cache.entries.clear();
        }
        if let Some(pos) = cache.entries.iter().position(|(k, _)| *k == key) {
            let found = cache.entries[pos].1.clone();
            if pos + 1 != cache.entries.len() {
                if let Some(item) = cache.entries.remove(pos) {
                    cache.entries.push_back(item);
                }
            }
            return found;
        }
        while cache.entries.len() >= FOLLOW_UP_CACHE_MAX {
            cache.entries.pop_front();
        }
        let result = Read::default();
        let slot = result.clone();
        let (root, owner, question, ctx) = (
            root.to_owned(),
            owner.to_owned(),
            question.to_owned(),
            ctx.clone(),
        );
        std::thread::spawn(move || {
            let read = super::data::open(&root)
                .and_then(|db| inspect_follow_up(&db, &owner, &question, index));
            let _ = slot.set(read.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
        cache.entries.push_back((key, result.clone()));
        result
    })
}

fn clear_comparison(ui: &Ui, root: &Path, owner: &str, question: &str, index: usize) {
    let cache_id = follow_up_cache_id();
    ui.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<FollowUpCache>(cache_id);
        if cache.root.as_path() == root {
            cache
                .entries
                .retain(|((o, q, i), _)| !(o == owner && q == question && *i == index));
        }
    });
}

fn relation(value: &str) -> String {
    match value {
        "later_in_activity" => "Later event in the same activity".into(),
        "later_elsewhere" => "Later event in another activity".into(),
        "direct_reply" => "Direct reply to this choice".into(),
        "outside_report" => "Human report on the original request".into(),
        "operation_result" => "Result of this choice’s operation".into(),
        "delivery_feedback" => "Feedback on the issued package".into(),
        "receiving_check" => "Receiving run on the issued package".into(),
        "delivery_review" | "requester_review" => "Review of the issued package".into(),
        "asset_feedback" => "Feedback on the exact file".into(),
        "feedback_reply" => "Reply to the file feedback".into(),
        value => title(value),
    }
}

fn origin(report: &Value) -> (String, bool) {
    let kind = s(report, "outcome_kind");
    if report["outcome_invocation"].is_null() {
        match kind {
            "user_message" => return ("Human message".into(), true),
            "user_acceptance" => return ("Human review".into(), true),
            "requirements_amended" => return ("Human amendment".into(), true),
            "human_request_progress" => return ("Human update".into(), true),
            _ => {}
        }
    }
    (title(kind), false)
}

fn short_hash(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("object:").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return "—".to_owned();
    }
    let head: String = trimmed.chars().take(10).collect();
    if trimmed.chars().count() > 10 {
        format!("{head}…")
    } else {
        head
    }
}

fn classify_follow_up_transfer(row: &Value, note: &Value) -> Option<usize> {
    let explicit = row
        .get("transfer_classification")
        .or_else(|| row.get("transfer_gauge"))
        .or_else(|| note.get("transfer_outcome"))
        .or_else(|| note.get("transfer_classification"))
        .and_then(Value::as_str);
    if let Some(tag) = explicit {
        return match tag {
            "helpful_transfer" => Some(0),
            "no_shift" => Some(1),
            "overcorrection" => Some(2),
            "missed_cue" => Some(3),
            _ => None,
        };
    }
    match row["disposition"].as_str() {
        Some("helpful_transfer" | "supported" | "confirmed" | "consistent") => Some(0),
        Some("no_shift" | "unchanged" | "no_effect") => Some(1),
        Some("overcorrection" | "regressed" | "contrary") => Some(2),
        Some("missed_cue" | "refuted") => Some(3),
        _ => None,
    }
}

fn render_transfer_gauges_strip(ui: &mut Ui, active_idx: Option<usize>, p: theme::Palette) {
    const GAUGES: [(&str, &str); 4] = [
        (
            "Helpful Transfer",
            "Adopted revision improved craft on the target cue without harming guardrails.",
        ),
        (
            "No Shift",
            "Observed behavior stayed equivalent to the prior epoch on this encounter.",
        ),
        (
            "Overcorrection",
            "Revision overshot or degraded a non-goal / counterexample constraint.",
        ),
        (
            "Missed Cue",
            "Revision failed to respond to the situational cue it was meant to catch.",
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
            let is_active = active_idx == Some(idx);
            let tone = if !is_active {
                p.muted
            } else {
                match idx {
                    0 => TEAL,
                    1 => p.muted,
                    2 => theme::ACCENT,
                    _ => p.amber,
                }
            };
            let chip_text = if is_active {
                format!("● {label}")
            } else {
                format!("○ {label}")
            };
            design::pill_tag(ui, &chip_text, tone, false, is_active).on_hover_text(*tip);
        }
        if active_idx.is_none() {
            ui.label(
                RichText::new("unclassified")
                    .size(10.5_f32)
                    .color(p.muted),
            );
        }
    });
}

fn paragraph(ui: &mut Ui, label: &str, value: &Value) {
    if let Some(text) = value.as_str().filter(|s| !s.trim().is_empty()) {
        ui.label(design::semibold(label, theme::SMALL_TEXT).color(theme::palette(ui).text));
        document::message_markdown(ui, text);
    }
}

impl App {
    pub(super) fn development_follow_ups(&mut self, ui: &mut Ui, question: &str, body: &Value) {
        let rollbacks = body["rollbacks"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !rollbacks.is_empty() {
            let owner = s(body, "owner");
            let adoptions = body["adoptions"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            for rollback in rollbacks {
                let p = theme::palette(ui);
                let call = s(rollback, "decision");
                let from_pkg = s(rollback, "from");
                let to_pkg = s(rollback, "to");
                let reason = s(rollback, "reason").trim();
                let matching_restore = adoptions.iter().find(|a| {
                    a["kind"] == "rollback_restore"
                        && ((!call.is_empty() && a["decision"].as_str() == Some(call))
                            || (!to_pkg.is_empty() && a["model"].as_str() == Some(to_pkg)))
                });
                let new_epoch = matching_restore.and_then(|a| a["epoch"].as_u64());
                let matching_event = self.events.iter().rev().find(|e| {
                    e["kind"] == "model_changed"
                        && e["actor"] == owner
                        && ((!call.is_empty() && e["invocation"].as_str() == Some(call))
                            || (!to_pkg.is_empty()
                                && e["body"]["choice"]["kind"] == "rollback"
                                && e["body"]["model"].as_str() == Some(to_pkg)))
                });
                let event_epoch = matching_event
                    .and_then(|e| e["body"]["epoch"].as_u64())
                    .or(new_epoch);
                let restored_weight_digest: Option<String> = matching_event
                    .and_then(|e| e["body"]["numerical"].as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned);
                let restored_from_epoch = matching_restore
                    .and_then(|a| a["restored_from_epoch"].as_u64())
                    .filter(|&ep| ep > 0)
                    .or_else(|| {
                        let target_pkg = if !to_pkg.is_empty() {
                            to_pkg
                        } else {
                            matching_event
                                .and_then(|e| e["body"]["model"].as_str())
                                .unwrap_or("")
                        };
                        let norm_pkg = target_pkg
                            .trim()
                            .strip_prefix("object:")
                            .unwrap_or(target_pkg.trim());
                        if norm_pkg.is_empty() && restored_weight_digest.is_none() {
                            return None;
                        }
                        self.events
                            .iter()
                            .filter(|e| e["kind"] == "model_changed" && e["actor"] == owner)
                            .filter_map(|e| {
                                let eb = &e["body"];
                                let ep = eb["epoch"].as_u64().filter(|&ep| ep > 0)?;
                                if let Some(cur_ep) = event_epoch {
                                    if ep >= cur_ep {
                                        return None;
                                    }
                                }
                                let ev_model = s(eb, "model")
                                    .trim()
                                    .strip_prefix("object:")
                                    .unwrap_or(s(eb, "model").trim());
                                let model_match = !norm_pkg.is_empty() && ev_model == norm_pkg;
                                let weight_match = restored_weight_digest.as_deref().is_some_and(
                                    |wd| {
                                        eb["numerical"]
                                            .as_str()
                                            .map(str::trim)
                                            .filter(|v| !v.is_empty())
                                            == Some(wd)
                                    },
                                );
                                (model_match || weight_match).then_some(ep)
                            })
                            .min()
                    });
                let event_reason: Option<String> = matching_event
                    .and_then(|e| e["body"]["choice"]["reason"].as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned);
                let display_reason: Option<String> = if !reason.is_empty() {
                    Some(reason.to_owned())
                } else {
                    event_reason
                };

                let mut open_ref: Option<String> = None;
                ui.add_space(5.0_f32);
                let cord_frame = egui::Frame::new()
                    .fill(p.wash(ROLLBACK_CORAL_CRIMSON))
                    .stroke(Stroke::new(1.0_f32, p.border_for(ROLLBACK_CORAL_CRIMSON)))
                    .corner_radius(6)
                    .inner_margin(egui::Margin {
                        left: 12,
                        right: 10,
                        top: 8,
                        bottom: 8,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                            theme::badge(ui, "Rollback Cord", ROLLBACK_CORAL_CRIMSON);
                            match (restored_from_epoch, event_epoch) {
                                (Some(anc), Some(ep)) => {
                                    theme::badge(ui, &format!("Restored E{anc} → E{ep}"), TEAL);
                                }
                                (Some(anc), None) => {
                                    theme::badge(ui, &format!("Restored ancestor E{anc}"), TEAL);
                                }
                                (None, Some(ep)) => {
                                    theme::badge(ui, &format!("Epoch {ep}"), TEAL);
                                }
                                (None, None) => {}
                            }
                            if let Some(wd) = restored_weight_digest.as_deref() {
                                design::pill_tag(
                                    ui,
                                    &format!("Restored weights {}", short_hash(wd)),
                                    TEAL,
                                    false,
                                    false,
                                )
                                .on_hover_text(format!("Restored ancestral weight digest: {wd}"));
                            }
                            if !to_pkg.is_empty() {
                                design::pill_tag(
                                    ui,
                                    &format!("Ancestor pkg {}", short_hash(to_pkg)),
                                    p.muted,
                                    false,
                                    false,
                                )
                                .on_hover_text(format!(
                                    "Restored package: object:{to_pkg}\nReplaced package: {}",
                                    if from_pkg.is_empty() { "—" } else { from_pkg }
                                ));
                            }
                        });
                        if let Some(text) = display_reason.as_deref() {
                            ui.add_space(4.0_f32);
                            document::message_markdown(ui, text);
                        }
                        ui.add_space(4.0_f32);
                        ui.label(
                            RichText::new(
                                "Preservation guarantee: memories, open commitments, promises, and sleeping stops were preserved intact — rollback restores ancestral weights only without erasing workspace history or waking stopped participations.",
                            )
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            if !call.is_empty() {
                                let reference = format!("experience:{call}@1");
                                if ui
                                    .small_button("Rollback decision ↗")
                                    .on_hover_text(&reference)
                                    .clicked()
                                {
                                    open_ref = Some(reference);
                                }
                            }
                            if !to_pkg.is_empty() {
                                let pkg_ref = format!("object:{to_pkg}");
                                if ui
                                    .small_button("Restored ancestor package ↗")
                                    .on_hover_text(&pkg_ref)
                                    .clicked()
                                {
                                    open_ref = Some(pkg_ref);
                                }
                            }
                        });
                    });
                let r = cord_frame.response.rect.shrink(1.0_f32);
                if r.height() > 14.0_f32 {
                    ui.painter().line_segment(
                        [
                            r.left_top() + egui::vec2(1.5_f32, 6.0_f32),
                            r.left_bottom() + egui::vec2(1.5_f32, -6.0_f32),
                        ],
                        Stroke::new(2.5_f32, p.ink(ROLLBACK_CORAL_CRIMSON)),
                    );
                }
                if let Some(reference) = open_ref {
                    self.open_resource(ui.ctx(), reference);
                }
            }
        }
        let rows = body["follow_ups"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !rows.is_empty() {
            ui.add_space(5.);
            let selection = ui.make_persistent_id(("selected-development-follow-up", question));
            let mut index = ui
                .data(|d| d.get_temp::<usize>(selection))
                .unwrap_or(rows.len() - 1)
                .min(rows.len() - 1);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    design::semibold("Follow-up after adoption", 14.0_f32)
                        .color(theme::palette(ui).text),
                );
                if rows.len() > 1 {
                    let range = format!("{} of {}", index + 1, rows.len());
                    let (prev, next) = design::editorial_pager(
                        ui,
                        &range,
                        index > 0,
                        index + 1 < rows.len(),
                    );
                    if prev {
                        index -= 1;
                    }
                    if next {
                        index += 1;
                    }
                }
            });
            ui.data_mut(|d| d.insert_temp(selection, index));
            let p = theme::palette(ui);
            ui.push_id((question, index), |ui| {
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        self.development_follow_up(ui, question, body, index, &rows[index]);
                    });
            });
        }
        if !rows.is_empty() || !rollbacks.is_empty() {
            ui.add_space(6.);
        }
    }

    fn development_follow_up(
        &mut self,
        ui: &mut Ui,
        question: &str,
        body: &Value,
        index: usize,
        row: &Value,
    ) {
        let observation = &row["observation"];
        let note = &row["interpretation"];
        let author = s(observation, "judgment_author");
        let owner = s(body, "owner");
        let read = comparison(ui, &self.root, owner, question, index);
        ui.horizontal_wrapped(|ui| {
            let p = theme::palette(ui);
            if !author.is_empty() && matches!(read.get(), Some(Ok(_))) {
                ui.label(
                    design::semibold(format!("{}’s judgment", self.label(author)), 14.0_f32)
                        .color(p.text),
                );
            } else {
                ui.label(design::semibold("Recorded judgment", 14.0_f32).color(p.text));
                if !author.is_empty() {
                    ui.small(format!("Attributed to {}", self.label(author)));
                }
            }
            if let Some(finding) = row["disposition"].as_str() {
                theme::badge(ui, &title(finding), disposition_color(finding, p));
            }
        });
        if let Some(text) = note["observed_behavior"].as_str() {
            document::message_markdown(ui, text);
        }
        ui.add_space(3.0_f32);
        render_transfer_gauges_strip(ui, classify_follow_up_transfer(row, note), theme::palette(ui));
        ui.add_space(4.);
        match read.get() {
            None => {
                ui.horizontal(|ui| {
                    design::inline_calm_spinner(ui, 15.0_f32, theme::palette(ui).accent);
                    ui.weak("Checking the recorded choice and outcome…");
                });
            }
            Some(Err(error)) => {
                if is_pre_4_tray_archive_error(error) {
                    render_pre_4_tray_archive_note(ui, error);
                    ui.add_space(4.0_f32);
                } else {
                    let mut retry = false;
                    design::state_card(
                        ui,
                        design::StateKind::Error,
                        "Verification link could not be confirmed",
                        "The link between this judgment, its numerical input and its outcome could not be verified.",
                        |ui| {
                            if ui.small_button("Retry verification").clicked() {
                                retry = true;
                            }
                        },
                    );
                    ui.add_space(4.0_f32);
                    ui.collapsing("Verification details", |ui| {
                        ui.add(egui::Label::new(error).wrap());
                    });
                    if retry {
                        clear_comparison(ui, &self.root, owner, question, index);
                        ui.ctx().request_repaint();
                    }
                }
            }
            Some(Ok(report)) => self.follow_up_evidence(ui, body, row, report),
        }
        ui.collapsing("Scope limits, guardrails & other explanations", |ui| {
            let scope_val = note
                .get("scope_limits")
                .or_else(|| row.get("scope_limits"))
                .or_else(|| note.get("scope"))
                .unwrap_or(&Value::Null);
            if scope_val.as_str().is_some_and(|s| !s.trim().is_empty()) {
                paragraph(ui, "Scope limits", scope_val);
            } else {
                ui.label(
                    RichText::new("Scope limits: none explicitly recorded on this follow-up.")
                        .size(11.5_f32)
                        .color(theme::palette(ui).muted),
                );
            }
            if let Some(ce) = note
                .get("counterexamples")
                .or_else(|| note.get("non_goals"))
                .or_else(|| row.get("non_goals"))
            {
                if let Some(arr) = ce.as_array().filter(|a| !a.is_empty()) {
                    ui.label(
                        design::semibold("Counterexamples & non-goals", theme::SMALL_TEXT)
                            .color(theme::palette(ui).text),
                    );
                    ui.horizontal_wrapped(|ui| {
                        for item in arr {
                            if let Some(text) = item.as_str().filter(|t| !t.trim().is_empty()) {
                                design::pill_tag(ui, text, theme::palette(ui).amber, false, false);
                            }
                        }
                    });
                } else {
                    paragraph(ui, "Counterexamples & non-goals", ce);
                }
            }
            paragraph(ui, "Retained strengths", &note["retained_strengths"]);
            paragraph(ui, "Other explanations", &row["alternative_explanations"]);
            for (label, work) in [
                ("Later choice’s activity", &observation["decision_work"]),
                ("Judgment’s activity", &row["work"]),
            ] {
                if let Some(work) = work.as_str() {
                    let name = self.work_name(work);
                    ui.horizontal_wrapped(|ui| {
                        ui.small(label);
                        if ui.link(excerpt(&name, 70)).on_hover_text(&name).clicked() {
                            self.open_home_activity(work);
                        }
                    });
                }
            }
        });
    }

    fn follow_up_evidence(&mut self, ui: &mut Ui, body: &Value, row: &Value, report: &Value) {
        let o = &row["observation"];
        let decision_id = s(o, "decision").trim();
        let choice = (!decision_id.is_empty()).then(|| format!("experience:{decision_id}@1"));
        let outcome = s(o, "outcome").trim();
        let sequence = outcome
            .strip_prefix("experience:event-")
            .and_then(|r| r.strip_suffix("@1"))
            .and_then(|r| r.parse::<i64>().ok());
        ui.horizontal_wrapped(|ui| {
            let (origin, human) = origin(report);
            let caption = match sequence {
                Some(n) => format!("{origin} #{n}"),
                None => origin,
            };
            if outcome.is_empty() {
                ui.small(caption);
            } else if ui.link(caption).on_hover_text(outcome).clicked() {
                if let (Some(n), Some(work)) = (sequence, o["outcome_work"].as_str()) {
                    self.open_home_event(work, n);
                } else {
                    self.open_resource(ui.ctx(), outcome.to_owned());
                }
            }
            if let Some(by) = o["outcome_author"].as_str() {
                let by = if human { by } else { self.label(by) };
                ui.small(format!(
                    "from {by} · {}",
                    relation(s(report, "outcome_relation"))
                ));
            } else {
                ui.small(relation(s(report, "outcome_relation")));
            }
            if let Some(target) = report["linked_target"]
                .as_str()
                .filter(|r| !r.trim().is_empty())
            {
                if ui.link("Linked record").on_hover_text(target).clicked() {
                    self.open_resource(ui.ctx(), target.to_owned());
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            let basis = match report["basis"].as_str() {
                Some("baseline") => "Baseline input",
                Some("contextual") => "Contextual input",
                _ => "Recorded input",
            };
            let mut summary = report["epoch"].as_u64().map(|e|format!("Epoch {e} · {basis}")).unwrap_or_else(||basis.to_owned());
            if let Some(changes) = report["changed_outputs"].as_array() {
                let number = counted(changes.len() as u64, "inclination", "inclinations");
                summary.push_str(&format!(" · {number} changed on the same input"));
            }
            ui.add(egui::Label::new(RichText::new(summary).small()).wrap());
            if report["changed_outputs"].is_array() {
                if let (Some(before), Some(choice_ref)) =
                    (report["before"].as_str(), choice.as_deref())
                {
                    if ui.link("Inspect comparison")
                        .on_hover_text("Compare both character packages on the input supplied to this decision")
                        .clicked() {
                        let accepted = self.character_decisions.iter()
                            .find(|d| d["invocation"] == o["decision"])
                            .and_then(|d| d["accepted_utc"].as_str())
                            .unwrap_or("Recorded choice");
                        self.character_paths.open_query(
                            ui.ctx(),
                            &self.root,
                            s(body, "owner"),
                            accepted,
                            Query {
                                decision: choice_ref.to_owned(),
                                axis: None,
                                hidden_unit: None,
                                compare: Some(format!("object:{before}")),
                            },
                        );
                    }
                }
            }
        });
        let judgment_id = s(row, "decision").trim();
        let judgment = (!judgment_id.is_empty()).then(|| format!("experience:{judgment_id}@1"));
        let refs: [(&str, Option<&str>); 5] = [
            (
                "Adoption",
                Some(s(report, "transition")).filter(|r| !r.trim().is_empty()),
            ),
            ("Later decision", choice.as_deref()),
            (
                "Character use",
                Some(s(o, "character_use")).filter(|r| !r.trim().is_empty()),
            ),
            ("Judgment decision", judgment.as_deref()),
            (
                "Question at judgment",
                Some(s(report, "question_revision")).filter(|r| !r.trim().is_empty()),
            ),
        ];
        if refs.iter().any(|(_, r)| r.is_some()) {
            ui.horizontal_wrapped(|ui| {
                for (label, reference) in refs {
                    if let Some(reference) = reference {
                        if ui.small_button(label).on_hover_text(reference).clicked() {
                            self.open_resource(ui.ctx(), reference.to_owned());
                        }
                    }
                }
            });
        }
    }
}
