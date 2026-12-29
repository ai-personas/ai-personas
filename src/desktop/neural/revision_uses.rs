//! Browse a character generation or try an authored candidate on exact recorded inputs.
use super::*;
use ai_personas::{
    neural::{
        character_paths,
        revision_uses::{inspect, Basis, Query},
    },
    persona_model::ModelPackage,
};
use std::{
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

pub(in crate::desktop::neural) fn is_pre_4_tray_archive_error(err: &str) -> bool {
    err.contains("missing canonical Tray 1 compass")
        || err.contains("missing provider_completion:")
}

pub(in crate::desktop::neural) fn render_pre_4_tray_archive_note(ui: &mut Ui, error: &str) {
    let p = theme::palette(ui);
    let fill = p.wash(p.amber);
    let border = p.border_for(p.amber);
    let heading_col = p.ink_on(p.amber, fill);
    let body_col = p.ink_on(p.muted, fill);
    let detail_col = p.ink_on(p.text, fill);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(6)
        .inner_margin(egui::Margin {
            left: 12,
            right: 10,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            ui.add(
                egui::Label::new(
                    design::semibold(
                        "Pre-4-tray archive · Legacy receipt format",
                        theme::SMALL_TEXT,
                    )
                    .color(heading_col),
                )
                .wrap(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Recorded before canonical 4-tray receipts; cryptographic replay applies to 4-tray workspaces.",
                    )
                    .size(12.0_f32)
                    .color(body_col),
                )
                .wrap(),
            );
            ui.add_space(1.0_f32);
            egui::CollapsingHeader::new(
                RichText::new("Archive details")
                    .size(12.0_f32)
                    .color(body_col),
            )
            .id_salt("pre-4-tray-archive-details")
            .default_open(false)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(error)
                            .size(12.0_f32)
                            .color(detail_col),
                    )
                    .wrap(),
                );
            });
        });
    let r = frame.response.rect.shrink(1.0_f32);
    if r.height() > 14.0_f32 {
        ui.painter().line_segment(
            [
                r.left_top() + egui::vec2(1.5_f32, 6.0_f32),
                r.left_bottom() + egui::vec2(1.5_f32, -6.0_f32),
            ],
            Stroke::new(2.5_f32, heading_col),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Added,
    Removed,
    Changed,
}

#[derive(Clone)]
struct WeightDiffEntry {
    tensor_symbol: &'static str,
    coordinate: String,
    kind: DiffKind,
    before: f64,
    after: f64,
    delta: f64,
}

#[derive(Clone)]
struct WeightDiff {
    before_label: String,
    after_label: String,
    before_wrapper: String,
    after_wrapper: String,
    before_numerical: Option<String>,
    after_numerical: Option<String>,
    before_hidden: usize,
    after_hidden: usize,
    added: usize,
    removed: usize,
    changed: usize,
    per_tensor: [usize; 5],
    entries: Vec<WeightDiffEntry>,
}

fn tensor_slot(tensor: Tensor) -> (usize, &'static str) {
    match tensor {
        Tensor::Hidden => (0, "U"),
        Tensor::HiddenBias => (1, "c"),
        Tensor::Bias => (2, "b"),
        Tensor::Direct => (3, "W"),
        Tensor::Output => (4, "V"),
    }
}

fn format_coordinate(
    tensor: Tensor,
    row: usize,
    column: usize,
    contract: &FeatureContract,
) -> String {
    let input_col = |c: usize| -> String {
        let axis = contract
            .inputs
            .get(c / 2)
            .map(|a| a.id.as_str())
            .unwrap_or("?");
        let chan = if c.is_multiple_of(2) { "val" } else { "known" };
        format!("{axis}.{chan}")
    };
    let output_row = |r: usize| -> &str {
        contract
            .outputs
            .get(r)
            .map(|a| a.id.as_str())
            .unwrap_or("?")
    };
    match tensor {
        Tensor::Hidden => format!("U[h{}, {}]", row + 1, input_col(column)),
        Tensor::HiddenBias => format!("c[h{}]", row + 1),
        Tensor::Bias => format!("b[{}]", output_row(row)),
        Tensor::Direct => format!("W[{}, {}]", output_row(row), input_col(column)),
        Tensor::Output => format!("V[{}, h{}]", output_row(row), column + 1),
    }
}

fn compute_weight_diff(
    before: &ModelPackage,
    after: &ModelPackage,
    before_label: impl Into<String>,
    after_label: impl Into<String>,
    contract: &FeatureContract,
) -> WeightDiff {
    let mut before_map: BTreeMap<(Tensor, usize, usize), f64> = BTreeMap::new();
    for p in &before.parameters {
        if p.value.is_finite() && p.value != 0.0_f64 {
            before_map.insert((p.tensor, p.row, p.column), p.value);
        }
    }
    let mut after_map: BTreeMap<(Tensor, usize, usize), f64> = BTreeMap::new();
    for p in &after.parameters {
        if p.value.is_finite() && p.value != 0.0_f64 {
            after_map.insert((p.tensor, p.row, p.column), p.value);
        }
    }
    let mut all_coords: BTreeSet<(Tensor, usize, usize)> = BTreeSet::new();
    all_coords.extend(before_map.keys().copied());
    all_coords.extend(after_map.keys().copied());

    let mut entries = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut changed = 0usize;
    let mut per_tensor = [0usize; 5];

    for (tensor, row, column) in all_coords {
        let bv = before_map.get(&(tensor, row, column)).copied();
        let av = after_map.get(&(tensor, row, column)).copied();
        let (kind, b_val, a_val) = match (bv, av) {
            (None, Some(a)) => {
                added += 1;
                (DiffKind::Added, 0.0_f64, a)
            }
            (Some(b), None) => {
                removed += 1;
                (DiffKind::Removed, b, 0.0_f64)
            }
            (Some(b), Some(a)) if (a - b).abs() > 1e-12_f64 => {
                changed += 1;
                (DiffKind::Changed, b, a)
            }
            _ => continue,
        };
        let (slot, sym) = tensor_slot(tensor);
        per_tensor[slot] += 1;
        entries.push(WeightDiffEntry {
            tensor_symbol: sym,
            coordinate: format_coordinate(tensor, row, column, contract),
            kind,
            before: b_val,
            after: a_val,
            delta: a_val - b_val,
        });
    }
    entries.sort_by(|a, b| {
        b.delta
            .abs()
            .total_cmp(&a.delta.abs())
            .then_with(|| a.coordinate.cmp(&b.coordinate))
    });

    WeightDiff {
        before_label: before_label.into(),
        after_label: after_label.into(),
        before_wrapper: before.digest().unwrap_or_default(),
        after_wrapper: after.digest().unwrap_or_default(),
        before_numerical: before.numerical_digest(contract).ok(),
        after_numerical: after.numerical_digest(contract).ok(),
        before_hidden: before.hidden_units,
        after_hidden: after.hidden_units,
        added,
        removed,
        changed,
        per_tensor,
        entries,
    }
}

fn render_weight_diff_card(ui: &mut Ui, id_salt: impl std::hash::Hash, diff: &WeightDiff) {
    let p = theme::palette(ui);
    let total = diff.entries.len();
    let hidden_changed = diff.before_hidden != diff.after_hidden;
    let weights_equal = diff
        .before_numerical
        .as_deref()
        .zip(diff.after_numerical.as_deref())
        .is_some_and(|(a, b)| a == b)
        || (total == 0 && !hidden_changed);

    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(9, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let heading = format!(
                "Literal coordinate weight diff · {} → {} (U, c, b, W, V)",
                diff.before_label, diff.after_label
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                ui.label(design::semibold(&heading, 12.5_f32).color(p.text));
                if weights_equal {
                    theme::badge(ui, "0 weight changes · metadata rewrap", p.amber);
                } else {
                    if diff.changed > 0 {
                        theme::badge(ui, &format!("~{} changed", diff.changed), PURPLE);
                    }
                    if diff.added > 0 {
                        theme::badge(ui, &format!("+{} added", diff.added), TEAL);
                    }
                    if diff.removed > 0 {
                        theme::badge(ui, &format!("−{} removed", diff.removed), theme::ACCENT);
                    }
                }
                if hidden_changed {
                    theme::badge(
                        ui,
                        &format!("hidden {} → {}", diff.before_hidden, diff.after_hidden),
                        PURPLE,
                    );
                }
            });
            ui.add_space(3.0_f32);
            character::paint_identity_triptych(
                ui,
                &diff.after_wrapper,
                diff.after_numerical.as_deref(),
                if weights_equal {
                    "Weight diff: 0 coords"
                } else {
                    "Weight diff: nonzero (input-dependent out Δ)"
                },
                if weights_equal { p.amber } else { TEAL },
                Some(&format!(
                    "Before wrapper: {}\nBefore weights: {}",
                    character::short_digest(&diff.before_wrapper),
                    diff.before_numerical
                        .as_deref()
                        .map(character::short_digest)
                        .unwrap_or_else(|| "—".to_owned())
                )),
                p,
            );
            if weights_equal {
                ui.add_space(2.0_f32);
                ui.weak("Every sparse coordinate in U, c, b, W, V is identical. Any difference in outer package hash is metadata/intent/evidence only.");
                return;
            }
            ui.add_space(3.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 2.0_f32);
                for (sym, count) in [
                    ("U", diff.per_tensor[0]),
                    ("c", diff.per_tensor[1]),
                    ("b", diff.per_tensor[2]),
                    ("W", diff.per_tensor[3]),
                    ("V", diff.per_tensor[4]),
                ] {
                    ui.label(
                        RichText::new(format!("{sym}: {count}"))
                            .monospace()
                            .size(10.5_f32)
                            .color(if count > 0 { p.text } else { p.muted }),
                    );
                }
            });
            ui.add_space(3.0_f32);
            egui::CollapsingHeader::new(format!(
                "Inspect {} changed coordinates (sorted by |Δ|)",
                total
            ))
            .id_salt(("weight-coord-diff", id_salt))
            .default_open(total <= 12)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("weight-coord-diff-scroll", &diff.after_wrapper, total))
                    .max_height(220.0_f32)
                    .show(ui, |ui| {
                        egui::Grid::new(("weight-coord-diff-grid", &diff.after_wrapper))
                            .striped(true)
                            .spacing([10.0_f32, 3.0_f32])
                            .show(ui, |ui| {
                                ui.small("Tensor");
                                ui.small("Coordinate");
                                ui.small("Change");
                                ui.small("Before → After");
                                ui.small("Δ");
                                ui.end_row();
                                for entry in &diff.entries {
                                    let (kind_lbl, kind_col) = match entry.kind {
                                        DiffKind::Added => ("+ added", TEAL),
                                        DiffKind::Removed => ("− removed", theme::ACCENT),
                                        DiffKind::Changed => ("~ edited", PURPLE),
                                    };
                                    ui.label(
                                        design::mono_bold(entry.tensor_symbol, 11.0_f32)
                                            .color(p.ink(kind_col)),
                                    );
                                    ui.label(
                                        RichText::new(&entry.coordinate)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new(kind_lbl)
                                            .size(10.5_f32)
                                            .color(p.ink(kind_col)),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{:+.4} → {:+.4}",
                                            entry.before, entry.after
                                        ))
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.muted),
                                    );
                                    ui.label(
                                        design::mono_bold(format!("{:+.4}", entry.delta), 11.0_f32)
                                            .color(if entry.delta >= 0.0 {
                                                p.ink(TEAL)
                                            } else {
                                                p.ink(theme::ACCENT)
                                            }),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            });
        });
}

type RevisionUsesResult = Result<(Value, Option<WeightDiff>), String>;

#[derive(Default)]
pub(super) struct Panel {
    owner: String,
    query: Option<Query>,
    pending: Option<Receiver<RevisionUsesResult>>,
    report: Option<Result<Value, String>>,
    weight_diff: Option<WeightDiff>,
    selected: usize,
    question: Option<question_history::Return>,
}

enum Action {
    Open(String),
    Question(question_history::Return),
    Atlas { decision: String, owner: String, epoch: u64 },
    Paths {
        query: character_paths::Query,
        accepted: String,
    },
}

impl App {
    pub(super) fn open_generation(&mut self, ctx: &egui::Context, owner: String, change: String, question: Option<question_history::Return>) {
        self.persona = owner.clone();
        self.character_tab = 3;
        self.tool = Some(Tool::Character);
        self.revision_uses.owner = owner;
        self.revision_uses.question = question;
        self.revision_uses.load(ctx, &self.root, Query {
            reference: change, work: None, basis: None, offset: 0, page_size: 12,
        });
    }

    pub(super) fn character_revisions(&mut self, ui: &mut Ui, character: &data::Character) {
        if self.revision_uses.owner != self.persona {
            self.revision_uses = Panel {
                owner: self.persona.clone(),
                ..Default::default()
            };
        }
        if self.revision_uses.query.is_some() {
            match self
                .revision_uses
                .show(ui, &self.root, &self.snapshot.status)
            {
                Some(Action::Open(reference)) => self.open_resource(ui.ctx(), reference),
                Some(Action::Question(origin)) => {
                    self.character_tab = 4;
                    self.question_history.reopen(ui.ctx(), &self.root, origin);
                }
                Some(Action::Atlas { decision, owner, epoch }) => {
                    self.atlas.use_decision(decision, owner, epoch);
                    self.tool = Some(Tool::Atlas);
                }
                Some(Action::Paths { query, accepted }) => self.character_paths.open_query(
                    ui.ctx(),
                    &self.root,
                    &self.persona,
                    &accepted,
                    query,
                ),
                None => {}
            }
            return;
        }
        let mut inspect = None;
        let mut open_ref: Option<String> = None;
        let contract = super::radar::standard_contract();
        let active_epoch = self.selected_person()["epoch"].as_u64().unwrap_or(0);
        egui::ScrollArea::vertical()
            .id_salt(("revision-history", &self.persona))
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 10,
                        top: 0,
                        bottom: 0,
                    })
                    .show(ui, |ui| {
                        let p = theme::palette(ui);
                let active_adoption = character::find_adoption(
                    self.records("adoptions"),
                    &self.persona,
                    active_epoch,
                );
                let active_rollback_restored: Option<u64> = active_adoption
                    .and_then(|a| {
                        let b = character::adoption_body(a);
                        (b["transition"].as_str() == Some("rollback"))
                            .then(|| b["restored_from_epoch"].as_u64().filter(|&ep| ep > 0))
                            .flatten()
                    })
                    .or_else(|| {
                        let active_ev = self.events.iter().rev().find(|e| {
                            e["kind"] == "model_changed"
                                && e["actor"] == self.persona
                                && e["body"]["epoch"].as_u64() == Some(active_epoch)
                                && e["body"]["choice"]["kind"] == "rollback"
                        })?;
                        let target_model = s(&active_ev["body"], "model")
                            .trim()
                            .strip_prefix("object:")
                            .unwrap_or(s(&active_ev["body"], "model").trim());
                        self.events
                            .iter()
                            .filter(|e| e["kind"] == "model_changed" && e["actor"] == self.persona)
                            .filter_map(|e| {
                                let ep = e["body"]["epoch"].as_u64().filter(|&ep| ep > 0 && ep < active_epoch)?;
                                let ev_model = s(&e["body"], "model")
                                    .trim()
                                    .strip_prefix("object:")
                                    .unwrap_or(s(&e["body"], "model").trim());
                                (!target_model.is_empty() && ev_model == target_model).then_some(ep)
                            })
                            .min()
                    });
                let active_is_rollback = active_rollback_restored.is_some()
                    || active_adoption.is_some_and(|a| {
                        character::adoption_body(a)["transition"].as_str() == Some("rollback")
                    });
                let cur_epoch_lbl = if active_epoch > 0 {
                    match active_rollback_restored {
                        Some(anc) => format!("Epoch {active_epoch} (restored E{anc})"),
                        None if active_is_rollback => format!("Epoch {active_epoch} (rollback)"),
                        None => format!("Epoch {active_epoch}"),
                    }
                } else {
                    "Active".to_owned()
                };
                if let Some(prev_model) = &character.previous {
                    let prev_epoch_lbl = if active_epoch > 1 {
                        format!("Epoch {}", active_epoch - 1)
                    } else {
                        "Previous".to_owned()
                    };
                    let diff = compute_weight_diff(
                        prev_model,
                        &character.model,
                        prev_epoch_lbl,
                        cur_epoch_lbl.clone(),
                        contract,
                    );
                    render_weight_diff_card(
                        ui,
                        ("active-vs-prev", &character.numerical, active_epoch),
                        &diff,
                    );
                    ui.add_space(6.0_f32);
                }
                if let Some(e1_model) = &character.epoch1 {
                    let same_as_prev = character
                        .previous
                        .as_ref()
                        .and_then(|m| m.digest().ok())
                        .zip(e1_model.digest().ok())
                        .is_some_and(|(a, b)| a == b);
                    let same_as_cur = character
                        .model
                        .digest()
                        .ok()
                        .zip(e1_model.digest().ok())
                        .is_some_and(|(a, b)| a == b);
                    if active_epoch > 1 && !same_as_prev && !same_as_cur {
                        let diff = compute_weight_diff(
                            e1_model,
                            &character.model,
                            "Epoch 1",
                            cur_epoch_lbl,
                            contract,
                        );
                        render_weight_diff_card(
                            ui,
                            ("active-vs-e1", &character.numerical, active_epoch),
                            &diff,
                        );
                        ui.add_space(6.0_f32);
                    }
                }
                section(ui, "Activation history", "Newest first");
                let events: Vec<_> = self
                    .events
                    .iter()
                    .rev()
                    .filter(|e| e["kind"] == "model_changed" && e["actor"] == self.persona)
                    .collect();
                if events.is_empty() {
                    ui.weak("No recorded activation for this persona.");
                }
                for event in &events {
                    let body = &event["body"];
                    let reference = format!("experience:event-{}@1", event["event"]);
                    let ev_epoch = body["epoch"].as_u64().unwrap_or(0);
                    let adoption = character::find_adoption(
                        self.records("adoptions"),
                        &self.persona,
                        ev_epoch,
                    );
                    let change = if body["choice"]["kind"] == "rollback" {
                        "Rollback"
                    } else if body["epoch"] == 1 {
                        "Initial activation"
                    } else {
                        "Activation"
                    };
                    let is_rollback = change == "Rollback";
                    let wrapper_hash = s(body, "model");
                    let weight_digest = body["numerical"]
                        .as_str()
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .or_else(|| {
                            (wrapper_hash == character.baseline.model
                                && !character.numerical.is_empty())
                            .then_some(character.numerical.as_str())
                        });
                    let restored_from_epoch = if is_rollback {
                        let norm_model = wrapper_hash
                            .trim()
                            .strip_prefix("object:")
                            .unwrap_or(wrapper_hash.trim());
                        adoption
                            .and_then(|a| {
                                character::adoption_body(a)["restored_from_epoch"]
                                    .as_u64()
                                    .filter(|&ep| ep > 0)
                            })
                            .or_else(|| {
                                if norm_model.is_empty() && weight_digest.is_none() {
                                    return None;
                                }
                                events
                                    .iter()
                                    .filter_map(|e| {
                                        let eb = &e["body"];
                                        let ep = eb["epoch"].as_u64().filter(|&ep| ep > 0)?;
                                        if ev_epoch > 0 && ep >= ev_epoch {
                                            return None;
                                        }
                                        let ev_model = s(eb, "model")
                                            .trim()
                                            .strip_prefix("object:")
                                            .unwrap_or(s(eb, "model").trim());
                                        let model_match =
                                            !norm_model.is_empty() && ev_model == norm_model;
                                        let weight_match = weight_digest.is_some_and(|wd| {
                                            eb["numerical"]
                                                .as_str()
                                                .map(str::trim)
                                                .filter(|v| !v.is_empty())
                                                == Some(wd)
                                        });
                                        (model_match || weight_match).then_some(ep)
                                    })
                                    .min()
                            })
                    } else {
                        None
                    };
                    let card_fill = if is_rollback {
                        p.wash(character::ROLLBACK_CORAL_CRIMSON)
                    } else {
                        p.panel
                    };
                    let card_border = if is_rollback {
                        p.border_for(character::ROLLBACK_CORAL_CRIMSON)
                    } else {
                        p.border
                    };
                    let note_col = if is_rollback {
                        p.ink_on(p.muted, card_fill)
                    } else {
                        p.muted
                    };
                    ui.push_id(&reference, |ui| {
                        let ev_frame = card(ui)
                            .fill(card_fill)
                            .stroke(Stroke::new(1.0_f32, card_border))
                            .inner_margin(egui::Margin {
                                left: if is_rollback { 12 } else { 10 },
                                right: 10,
                                top: 6,
                                bottom: 6,
                            })
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 2.5_f32;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 2.0_f32);
                                    theme::badge(
                                        ui,
                                        &format!("Epoch {}", body["epoch"]),
                                        match change {
                                            "Rollback" => character::ROLLBACK_CORAL_CRIMSON,
                                            "Activation" => character::ADOPTION_ANTIQUE_BRASS,
                                            _ => TEAL,
                                        },
                                    );
                                    ui.label(design::semibold(change, 14.0_f32).color(p.text));
                                    if let Some(anc) = restored_from_epoch {
                                        if ev_epoch > 0 {
                                            theme::badge(
                                                ui,
                                                &format!("Restored E{anc} → E{ev_epoch}"),
                                                TEAL,
                                            );
                                        } else {
                                            theme::badge(
                                                ui,
                                                &format!("Restored ancestor E{anc}"),
                                                TEAL,
                                            );
                                        }
                                    }
                                    if let Some(adoption) = adoption {
                                        character::paint_adoption_status_badge(ui, adoption, p);
                                    }
                                    ui.small(time_label(event["created"].as_i64().unwrap_or(0)));
                                });
                                if let Some(reason) = body["choice"]["reason"]
                                    .as_str()
                                    .filter(|r| !r.trim().is_empty())
                                {
                                    document::message_markdown(ui, reason);
                                }
                                ui.add_space(1.0_f32);
                                let (diff_lbl, diff_tone) = match body["numerical_change"].as_bool()
                                {
                                    Some(true) => ("Weights moved", TEAL),
                                    Some(false) => {
                                        ("Metadata rewrap · weights unchanged", p.amber)
                                    }
                                    None => ("Output diff input-dependent", p.muted),
                                };
                                character::paint_identity_triptych(
                                    ui,
                                    wrapper_hash,
                                    weight_digest,
                                    diff_lbl,
                                    diff_tone,
                                    body["prior_numerical"]
                                        .as_str()
                                        .map(|pn| format!("Prior weight digest: {pn}"))
                                        .as_deref(),
                                    p,
                                );
                                if is_rollback {
                                    ui.add_space(1.0_f32);
                                    ui.label(
                                        RichText::new(
                                            "Rollback preserved memories, open commitments, and sleeping stops intact.",
                                        )
                                        .size(10.5_f32)
                                        .color(note_col),
                                    );
                                }
                                if let Some(adoption) = adoption {
                                    character::paint_adoption_details(
                                        ui,
                                        adoption,
                                        p,
                                        &mut open_ref,
                                    );
                                }
                                ui.add_space(1.0_f32);
                                ui.scope(|ui| {
                                    ui.spacing_mut().interact_size.y = 19.0_f32;
                                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.small_button("Inspect later decisions").clicked() {
                                            inspect = Some(reference.clone());
                                        }
                                    });
                                    ui.collapsing(
                                        RichText::new("Change record")
                                            .size(12.0_f32)
                                            .color(note_col),
                                        |ui| {
                                            egui::Frame::new()
                                                .fill(p.field)
                                                .stroke(Stroke::new(1.0_f32, p.border))
                                                .corner_radius(5)
                                                .inner_margin(egui::Margin::symmetric(8, 5))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    super::super::data_view::parameters(ui, body);
                                                });
                                        },
                                    );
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
                                    Stroke::new(
                                        2.5_f32,
                                        p.ink(character::ROLLBACK_CORAL_CRIMSON),
                                    ),
                                );
                            }
                        }
                    });
                    ui.add_space(4.0_f32);
                }
                ui.add_space(10.);
                section(ui, "Authored candidates", "Recorded proposals");
                let candidates: Vec<Value> = self
                    .snapshot
                    .candidates
                    .iter()
                    .filter(|c| c["body"]["owner"] == self.persona)
                    .cloned()
                    .collect();
                if candidates.is_empty() {
                    ui.weak("No candidates have been authored.");
                }
                for candidate in candidates {
                    let b = &candidate["body"];
                    let reference = s(&candidate, "reference");
                    ui.push_id(reference, |ui| {
                        card(ui).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            let active = b["model"] == character.baseline.model;
                            theme::badge(
                                ui,
                                if active {
                                    "Active package"
                                } else {
                                    "Retained candidate"
                                },
                                if active { TEAL } else { PURPLE },
                            );
                            document::message_markdown(ui, s(b, "intent"));
                            ui.add_space(3.0_f32);
                            let (cand_diff_lbl, cand_diff_tone) =
                                match b["numerical_change"].as_bool() {
                                    Some(true) => ("Weights differ from predecessor", TEAL),
                                    Some(false) => ("Same weights as predecessor (rewrap)", p.amber),
                                    None => ("Output diff input-dependent", p.muted),
                                };
                            character::paint_identity_triptych(
                                ui,
                                s(b, "model"),
                                b["numerical"].as_str(),
                                cand_diff_lbl,
                                cand_diff_tone,
                                b["prior_numerical"].as_str().map(|pn| {
                                    format!("Predecessor weight digest: {pn}")
                                }).as_deref(),
                                p,
                            );
                            ui.add_space(3.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                if b["predecessor"].is_string()
                                    && ui.button("Try on recorded inputs").clicked()
                                {
                                    inspect = Some(reference.to_owned());
                                }
                                if ui.small_button("Open candidate record").clicked() {
                                    self.open_resource(ui.ctx(), reference.into());
                                }
                                if let Some(parent) = b["predecessor"].as_str() {
                                    if ui.small_button("Open predecessor").clicked() {
                                        self.open_resource(ui.ctx(), format!("object:{parent}"));
                                    }
                                }
                            });
                        })
                    });
                    ui.add_space(6.);
                }
                ui.add_space(10.);
                section(
                    ui,
                    "Active package",
                    "Wrapper Hash ≠ Weight Digest ≠ Output Diff",
                );
                character::paint_identity_triptych(
                    ui,
                    &character.baseline.model,
                    Some(&character.numerical),
                    "Output diff depends on input",
                    p.muted,
                    Some("Wrapper hash covers metadata, intent, and evidence; weight digest covers canonical sparse (U, c, b, W, V) math only; output diff depends on the supplied situational input."),
                    p,
                );
                ui.add_space(6.0_f32);
                design::code_block(ui, Some("Wrapper hash (package)"), &character.baseline.model, true);
                ui.add_space(6.0_f32);
                design::code_block(ui, Some("Weight digest (canonical U, c, b, W, V)"), &character.numerical, true);
                ui.add_space(6.0_f32);
                if ui.small_button("Inspect model JSON").clicked() {
                    self.open_resource(ui.ctx(), format!("object:{}", character.baseline.model));
                }
                    });
            });
        if let Some(reference) = inspect {
            self.revision_uses.load(
                ui.ctx(),
                &self.root,
                Query {
                    reference,
                    work: None,
                    basis: None,
                    offset: 0,
                    page_size: 12,
                },
            );
        } else if let Some(reference) = open_ref {
            self.open_resource(ui.ctx(), reference);
        }
    }
}

impl Panel {
    fn load(&mut self, ctx: &egui::Context, root: &Path, query: Query) {
        self.query = Some(query.clone());
        self.report = None;
        self.weight_diff = None;
        self.selected = 0;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let (ctx, root, owner) = (ctx.clone(), root.to_owned(), self.owner.clone());
        std::thread::spawn(move || {
            let result = data::open(&root).and_then(|db| {
                let report = inspect(&db, Some(&owner), &query)?;
                let diff = (|| -> Option<WeightDiff> {
                    fn strip_obj(val: &Value) -> Option<&str> {
                        let raw = val.as_str()?.trim();
                        let d = raw.strip_prefix("object:").unwrap_or(raw);
                        (!d.is_empty()).then_some(d)
                    }
                    let after_digest = strip_obj(&report["supplied_package"])?;
                    let before_digest = strip_obj(&report["comparison_package"])?;
                    let before_pkg: ModelPackage =
                        ai_personas::neural::store::object(&db, before_digest).ok()?;
                    let after_pkg: ModelPackage =
                        ai_personas::neural::store::object(&db, after_digest).ok()?;
                    let contract = super::radar::standard_contract();
                    let (before_lbl, after_lbl) = match report["subject"]["kind"].as_str() {
                        Some("candidate") => ("Predecessor", "Candidate"),
                        Some("rollback") => ("Replaced", "Restored"),
                        _ => ("Previous", "Adopted"),
                    };
                    Some(compute_weight_diff(
                        &before_pkg,
                        &after_pkg,
                        before_lbl,
                        after_lbl,
                        contract,
                    ))
                })();
                Ok((report, diff))
            });
            let _ = tx.send(result.map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }

    fn show(&mut self, ui: &mut Ui, root: &Path, status: &Value) -> Option<Action> {
        let mut back = None;
        let all = ui.horizontal_wrapped(|ui| {
            if self.question.is_some() && ui.small_button("← Question history").clicked() {
                back = self.question.take();
            }
            ui.small_button("← All revisions").clicked()
        }).inner;
        if let Some(origin) = back { return Some(Action::Question(origin)); }
        if all {
            self.question = None;
            self.query = None;
            self.report = None;
            self.weight_diff = None;
            self.pending = None;
            return None;
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok((report, diff))) => {
                    self.report = Some(Ok(report));
                    self.weight_diff = diff;
                    self.pending = None;
                }
                Ok(Err(err)) => {
                    self.report = Some(Err(err));
                    self.weight_diff = None;
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.report = Some(Err("The revision reader stopped.".into()));
                    self.weight_diff = None;
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut query = self.query.clone()?;
        let mut refresh = false;
        let mut action = None;
        if let Some(Ok(report)) = &self.report {
            subject_header(ui, report, self.weight_diff.as_ref());
            if let Some(diff) = &self.weight_diff {
                ui.add_space(4.0_f32);
                render_weight_diff_card(ui, ("panel-diff", &query.reference), diff);
            }
        }
        ui.add_space(6.0_f32);
        let old_basis = query.basis;
        let old_work = query.work.clone();
        ui.horizontal_wrapped(|ui| {
            for (basis, label) in [
                (None, "All inputs"),
                (Some(Basis::Baseline), "Baseline"),
                (Some(Basis::Contextual), "Contextual"),
            ] {
                ui.selectable_value(&mut query.basis, basis, label);
            }
            let selected = query
                .work
                .as_deref()
                .map(|id| excerpt(relationships::work_name(status, id), 28))
                .unwrap_or_else(|| "All activities".into());
            egui::ComboBox::from_id_salt("revision-activity")
                .width(160.0_f32)
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut query.work, None, "All activities");
                    for item in status["work"].as_array().into_iter().flatten() {
                        let b = &item["body"];
                        let name = activity_title(b);
                        ui.selectable_value(
                            &mut query.work,
                            Some(s(b, "id").to_owned()),
                            excerpt(name, 52),
                        )
                        .on_hover_text(name);
                    }
                });
            refresh |= ui.small_button("Refresh").clicked();
        });
        if old_basis != query.basis || old_work != query.work {
            query.offset = 0;
            refresh = true;
        }
        ui.separator();
        if !refresh {
            match &self.report {
                None => {
                    design::state_card(
                        ui,
                        design::StateKind::Loading,
                        "Checking recorded decisions",
                        "Evaluating the selected revision against exact recorded inputs…",
                        |_| {},
                    );
                }
                Some(Err(error)) => {
                    if is_pre_4_tray_archive_error(error) {
                        ui.push_id(&query.reference, |ui| {
                            render_pre_4_tray_archive_note(ui, error);
                        });
                    } else {
                        design::state_card(
                            ui,
                            design::StateKind::Error,
                            "Could not inspect revision",
                            error,
                            |_| {},
                        );
                    }
                }
                Some(Ok(report)) => {
                    if let Some(rows) = report["decisions"].as_array() {
                        if !rows.is_empty() && self.selected >= rows.len() {
                            self.selected = 0;
                        }
                        let unavailable = report["unavailable_decisions"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        refresh = page_controls(
                            ui,
                            report,
                            rows.len() + unavailable.len(),
                            &mut query,
                        );
                        if !unavailable.is_empty() {
                            egui::CollapsingHeader::new(format!(
                                "Evidence unavailable for {} on this page",
                                unavailable.len()
                            ))
                            .default_open(rows.is_empty())
                            .show(ui, |ui| {
                                ui.weak("Not counted as a changed or equal result.");
                                for entry in unavailable {
                                    ui.label(s(entry, "decision"));
                                    ui.weak(s(entry, "reason"));
                                }
                            });
                        }
                        let width = ui.available_width();
                        if !rows.is_empty() && width >= 640.0_f32 {
                            ui.add_space(4.0_f32);
                            let list_width = (width * 0.33_f32).clamp(205.0_f32, 320.0_f32);
                            let detail_width = (width - list_width - 14.0_f32).max(260.0_f32);
                            let pane_h = (ui.available_height() - 6.0_f32).max(260.0_f32);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0_f32;
                                ui.allocate_ui_with_layout(
                                    egui::vec2(list_width, pane_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_min_width(list_width);
                                        egui::ScrollArea::vertical()
                                            .id_salt((
                                                "revision-use-list",
                                                &query.reference,
                                                query.offset,
                                            ))
                                            .max_height(pane_h)
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                decision_list(ui, rows, status, &mut self.selected);
                                            });
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(detail_width, pane_h),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_min_width(detail_width);
                                        egui::ScrollArea::vertical()
                                            .id_salt((
                                                "revision-use-detail",
                                                &query.reference,
                                                query.offset,
                                                self.selected,
                                            ))
                                            .max_height(pane_h)
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                if let Some(row) = rows.get(self.selected) {
                                                    decision_card(
                                                        ui,
                                                        report,
                                                        row,
                                                        status,
                                                        &mut action,
                                                    );
                                                }
                                                ui.add_space(6.0_f32);
                                                model_transition_records(
                                                    ui,
                                                    report,
                                                    self.weight_diff.as_ref(),
                                                    &mut action,
                                                );
                                            });
                                    },
                                );
                            });
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt((
                                    "revision-use-report",
                                    &query.reference,
                                    query.offset,
                                ))
                                .show(ui, |ui| {
                                    if !rows.is_empty() {
                                        ui.add_space(4.0_f32);
                                        decision_list(ui, rows, status, &mut self.selected);
                                        ui.add_space(6.0_f32);
                                        if let Some(row) = rows.get(self.selected) {
                                            decision_card(ui, report, row, status, &mut action);
                                        }
                                    }
                                    ui.add_space(6.0_f32);
                                    model_transition_records(
                                        ui,
                                        report,
                                        self.weight_diff.as_ref(),
                                        &mut action,
                                    );
                                });
                        }
                    }
                }
            }
        }
        if refresh {
            self.load(ui.ctx(), root, query);
        }
        action
    }
}

fn model_transition_records(
    ui: &mut Ui,
    report: &Value,
    weight_diff: Option<&WeightDiff>,
    action: &mut Option<Action>,
) {
    ui.collapsing("Model and transition records", |ui| {
        let p = theme::palette(ui);
        let supplied_wrapper = s(report, "supplied_package");
        let weight_digest = weight_diff
            .and_then(|d| d.after_numerical.as_deref())
            .or_else(|| report["numerical_digest"].as_str())
            .or_else(|| report["subject"]["numerical_digest"].as_str())
            .or_else(|| report["subject"]["numerical"].as_str());
        let page = &report["on_page"];
        let out_lbl = if report["comparison_package"].is_string() {
            format!(
                "Out Δ {} changed / {} equal",
                page["different_outputs"], page["equal_outputs"]
            )
        } else {
            "Out Δ single package".to_owned()
        };
        character::paint_identity_triptych(
            ui,
            supplied_wrapper,
            weight_digest,
            &out_lbl,
            if page["different_outputs"].as_u64().unwrap_or(0) > 0 {
                TEAL
            } else {
                p.muted
            },
            weight_diff
                .and_then(|d| d.before_numerical.as_deref())
                .map(|bn| format!("Comparison weight digest: {bn}"))
                .as_deref(),
            p,
        );
        ui.add_space(4.0_f32);
        for (label, reference) in [
            ("Origin", &report["subject"]["reference"]),
            ("Supplied package", &report["supplied_package"]),
            ("Comparison package", &report["comparison_package"]),
            ("Authoring decision", &report["subject"]["proposal_decision"]),
            ("Switch decision", &report["subject"]["decision"]),
        ] {
            open_link(ui, label, reference, action);
        }
    });
}

fn subject_header(ui: &mut Ui, report: &Value, weight_diff: Option<&WeightDiff>) {
    let p = theme::palette(ui);
    let subject = &report["subject"];
    let (label, summary) = match s(subject, "kind") {
        "candidate" => (
            "Candidate on recorded inputs",
            "Compare the candidate with the preceding package that each decision received.",
        ),
        "initial_activation" => (
            "Use after initial activation",
            "These decisions received the first active package.",
        ),
        "rollback" => (
            "Use after rollback",
            "Compare the restored package supplied to each decision with the package it replaced.",
        ),
        _ => (
            "Use after activation",
            "Compare the adopted package supplied to each decision with the package it replaced.",
        ),
    };
    ui.horizontal_wrapped(|ui| {
        ui.heading(label);
        if let Some(epoch) = subject["epoch"].as_u64() {
            theme::badge(ui, &format!("Epoch {epoch}"), TEAL);
        }
        if let Some(status) = subject["adoption_status"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let (status_lbl, status_tone) = character::adoption_status_badge(status, p);
            theme::badge(ui, &status_lbl, status_tone);
        }
    });
    ui.label(summary);
    if weight_diff.is_none() {
        ui.add_space(3.0_f32);
        character::paint_identity_triptych(
            ui,
            s(report, "supplied_package"),
            report["numerical_digest"]
                .as_str()
                .or_else(|| subject["numerical_digest"].as_str())
                .or_else(|| subject["numerical"].as_str()),
            "Output diff per recorded input",
            p.muted,
            None,
            p,
        );
    }
}

fn page_controls(ui: &mut Ui, report: &Value, rows: usize, query: &mut Query) -> bool {
    let total = report["total_decisions"].as_u64().unwrap_or(0) as usize;
    let page = &report["on_page"];
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        if rows == 0 && total == 0 {
            ui.label("No decisions match these filters.");
        } else {
            let range = if rows == 0 {
                format!("0 of {total}")
            } else {
                format!(
                    "Decisions {}–{} of {total}",
                    query.offset + 1,
                    query.offset + rows
                )
            };
            let (prev, next) = design::editorial_pager(
                ui,
                &range,
                query.offset > 0,
                query.offset + rows < total,
            );
            if prev {
                query.offset = query.offset.saturating_sub(query.page_size);
                changed = true;
            }
            if next {
                query.offset += query.page_size;
                changed = true;
            }
        }
        if report["comparison_package"].is_string() && rows > 0 {
            ui.small(format!(
                "{} changed · {} equal on this page",
                page["different_outputs"], page["equal_outputs"]
            ));
        }
    });
    changed
}

fn decision_list(ui: &mut Ui, rows: &[Value], status: &Value, selected: &mut usize) {
    let width = ui.available_width();
    for (i, row) in rows.iter().enumerate() {
        let activity = relationships::work_name(status, s(row, "work"));
        let time = s(row, "accepted_utc")
            .get(11..19)
            .unwrap_or_else(|| s(row, "accepted_utc"));
        let changes = row["changed_outputs"]
            .as_array()
            .map(|v| format!(" · {} changed", v.len()))
            .unwrap_or_default();
        let events = row["decision_events"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let action = if events.iter().any(|e| e["kind"] == "delivery") {
            "Issued delivery"
        } else if events.iter().any(|e| e["kind"] == "reply") {
            "Sent reply"
        } else if events.iter().any(|e| e["kind"] == "message") {
            "Sent message"
        } else {
            events
                .iter()
                .find_map(|e| e["tool"].as_str())
                .unwrap_or_else(|| s(row, "judgment"))
        };
        let label = format!(
            "{}   {}{changes}\n{}",
            time,
            title(s(row, "basis")),
            title(action)
        );
        let button =
            egui::Button::selectable(*selected == i, label).min_size(egui::vec2(width, 36.));
        if ui
            .add(button)
            .on_hover_text(format!("{}\n{activity}", s(row, "accepted_utc")))
            .clicked()
        {
            *selected = i;
        }
    }
}

fn decision_card(
    ui: &mut Ui,
    report: &Value,
    row: &Value,
    status: &Value,
    action: &mut Option<Action>,
) {
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        decision(ui, report, row, status, action);
    });
}
fn open_link(ui: &mut Ui, label: &str, reference: &Value, action: &mut Option<Action>) {
    if let Some(id) = reference.as_str() {
        if ui.small_button(label).on_hover_text(id).clicked() {
            *action = Some(Action::Open(id.into()));
        }
    }
}

fn paths(
    ui: &mut Ui,
    report: &Value,
    row: &Value,
    axis: Option<&str>,
    action: &mut Option<Action>,
) {
    if ui
        .small_button(if axis.is_some() {
            "Weight path"
        } else {
            "Inspect decision paths"
        })
        .clicked()
    {
        *action = Some(Action::Paths {
            query: character_paths::Query {
                decision: s(row, "decision").into(),
                axis: axis.map(str::to_owned),
                hidden_unit: None,
                compare: report["comparison_package"].as_str().map(str::to_owned),
            },
            accepted: s(row, "accepted_utc").into(),
        });
    }
}

fn decision(ui: &mut Ui, report: &Value, row: &Value, status: &Value, action: &mut Option<Action>) {
    let activity = relationships::work_name(status, s(row, "work"));
    ui.horizontal_wrapped(|ui| {
        theme::badge(ui, &title(s(row, "basis")), TEAL);
        ui.label(design::semibold("Selected decision", 14.0_f32).color(theme::palette(ui).text));
        ui.small(s(row, "accepted_utc"));
    });
    ui.label(excerpt(activity, 160)).on_hover_text(activity);
    ui.horizontal_wrapped(|ui| {
        open_link(ui, "Accepted decision", &row["decision"], action);
        for event in row["decision_events"].as_array().into_iter().flatten() {
            let label = match s(event, "kind") {
                "reply" => "Sent reply",
                "message" => "Sent message",
                "delivery" => "Issued delivery",
                _ => continue,
            };
            open_link(ui, label, &event["experience"], action);
        }
        open_link(ui, "Recorded input", &row["input"], action);
        open_link(ui, "Appraisal", &row["evaluation"], action);
        paths(ui, report, row, None, action);
        if let (Some(decision), Some(owner), Some(epoch)) = (row["decision"].as_str(), report["owner"].as_str(), row["epoch"].as_u64()) {
            if ui.small_button("Use situation in Atlas").on_hover_text("Compare every model on the numerical input supplied to this decision").clicked() {
                *action = Some(Action::Atlas { decision: decision.into(), owner: owner.into(), epoch });
            }
        }
    });
    if let Some(changes) = row["changed_outputs"].as_array() {
        ui.add_space(6.);
        if changes.is_empty() {
            if s(row, "basis") == "baseline" {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "All twelve inclination values agree on this all-unknown baseline input (0.00, known=0). Zero baseline diff does not imply identical weights — input-driven U, W, and V changes only activate when situational inputs are known (known=1).",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(theme::palette(ui).ink(theme::palette(ui).amber)),
                    )
                    .wrap(),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "All twelve inclination values agree on this recorded input. Equal outputs on one input do not guarantee identical weights on other situations.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(theme::palette(ui).muted),
                    )
                    .wrap(),
                );
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                let p = theme::palette(ui);
                ui.label(design::semibold("Changed inclinations", 14.0_f32).color(p.text));
                ui.colored_label(p.ink(PURPLE), "● Before");
                ui.colored_label(
                    p.ink(TEAL),
                    if report["subject"]["kind"] == "candidate" {
                        "● Candidate"
                    } else {
                        "● Supplied after"
                    },
                );
            });
            let pal = theme::palette(ui);
            let teal_ink = pal.ink(TEAL);
            let purple_ink = pal.ink(PURPLE);
            for change in changes {
                ui.push_id(s(change, "axis"), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let axis_name = title(s(change, "axis"));
                        ui.allocate_ui_with_layout(
                            egui::vec2(116.0_f32, 20.0_f32),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_width(116.0_f32);
                                ui.set_max_width(116.0_f32);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&axis_name).size(13.0_f32),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&axis_name);
                            },
                        );
                        let (Some(a), Some(b)) = (
                            change["before"].as_f64().filter(|v| v.is_finite()),
                            change["after"].as_f64().filter(|v| v.is_finite()),
                        ) else {
                            ui.weak("Value unavailable");
                            return;
                        };
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(105.0_f32, 18.0_f32), egui::Sense::hover());
                        let y = rect.center().y;
                        let x = |v: f64| {
                            rect.left()
                                + 4.0_f32
                                + ((v.clamp(-1.0_f64, 1.0_f64) as f32 + 1.0_f32) * 0.5_f32)
                                    * (rect.width() - 8.0_f32)
                        };
                        let painter = ui.painter();
                        painter.line_segment(
                            [egui::pos2(x(-1.0), y), egui::pos2(x(1.0), y)],
                            Stroke::new(1.0_f32, pal.border),
                        );
                        painter.line_segment(
                            [egui::pos2(x(0.0), y - 4.0_f32), egui::pos2(x(0.0), y + 4.0_f32)],
                            Stroke::new(1.0_f32, pal.muted),
                        );
                        painter.line_segment(
                            [egui::pos2(x(a), y), egui::pos2(x(b), y)],
                            Stroke::new(2.0_f32, teal_ink),
                        );
                        painter.circle_stroke(
                            egui::pos2(x(a), y),
                            4.0_f32,
                            Stroke::new(1.5_f32, purple_ink),
                        );
                        painter.circle_filled(egui::pos2(x(b), y), 2.6_f32, teal_ink);
                        response.on_hover_text("Inclination scale from −1 through 0 to +1");
                        ui.monospace(format!("{a:+.4} → {b:+.4}"))
                            .on_hover_text(format!(
                                "Before {a:+.16}\nAfter {b:+.16}\nChange {:+.12e}",
                                b - a
                            ));
                        paths(ui, report, row, Some(s(change, "axis")), action);
                    });
                });
            }
        }
    }
    let linked = row["linked_responses"].as_array();
    ui.add_space(7.);
    ui.label(design::semibold("Replies and reviews", 14.0_f32).color(theme::palette(ui).text));
    if linked.is_none_or(|r| r.is_empty()) {
        ui.weak("No directly linked reply or review has been recorded.");
    }
    for response in linked.into_iter().flatten() {
        ui.horizontal_wrapped(|ui| {
            let label = format!(
                "{} · {}",
                title(s(response, "relation")),
                s(response, "author")
            );
            open_link(ui, &label, &response["experience"], action);
            open_link(ui, "In response to", &response["target"], action);
        });
    }
    ui.collapsing("Decision events and provider records", |ui| {
        ui.horizontal_wrapped(|ui| {
            open_link(ui, "Character use", &row["character_use"], action);
            open_link(ui, "Provider receipt", &row["receipt"], action);
            open_link(ui, "Final choice", &row["response"], action);
        });
        for event in row["decision_events"].as_array().into_iter().flatten() {
            let label = event["tool"].as_str().unwrap_or_else(|| s(event, "kind"));
            open_link(ui, &title(label), &event["experience"], action);
        }
    });
}
