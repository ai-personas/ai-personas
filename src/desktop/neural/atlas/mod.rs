//! Character Atlas is a read-only ensemble view. Adopted models and portrait
//! architecture summaries are loaded in one fast desktop SQLite pass and cached
//! by persona identity digests so preset/slider probes evaluate purely in memory.
use super::*;
use crate::desktop::flow::FlowLedger;
use ai_personas::neural::revision_uses::atlas::{self as model, Atlas, Values};
use std::{path::Path, sync::mpsc::TryRecvError};

mod controls;
mod evolution;
mod loader;
mod observatory;
mod portrait;
mod tension_matrix;

use controls::input_label;
use evolution::{collect_evolved, draw_evolution_callout};
use loader::{collect_missing_arch, open_atlas_db, standard_contract, LoadedAtlasModels};
use observatory::{
    paint_auto_probe_badge, paint_constellation_observatory, paint_observatory_identity_chip,
    ConstellationSeries, ConstellationShift,
};
use tension_matrix::{
    paint_bipolar_tension_track, paint_gauge_endpoint, paint_tension_matrix_panel,
    CachedPairMatrix, PairFlowStats, PairTension, TrackBead,
};

#[derive(Clone, PartialEq)]
struct Key {
    root: PathBuf,
    identities: Vec<String>,
    inputs: Values,
    decision: Option<String>,
}

fn identities_match(cached: &[String], people: &[Value]) -> bool {
    cached.len() == people.len()
        && cached
            .iter()
            .zip(people)
            .all(|(id, person)| id.as_str() == s(&person["reference"], "digest"))
}

fn key_matches(
    key: &Key,
    root: &Path,
    people: &[Value],
    inputs: &Values,
    decision: Option<&str>,
) -> bool {
    key.root.as_path() == root
        && key.decision.as_deref() == decision
        && key.inputs == *inputs
        && identities_match(&key.identities, people)
}

struct LoadReply {
    models: Option<LoadedAtlasModels>,
    extra_arch: BTreeMap<String, portrait::ArchSummary>,
    resolved_inputs: Values,
    auto_label: Option<&'static str>,
    result: Result<Atlas, String>,
}

struct SpreadRow<'a> {
    axis_idx: usize,
    id: &'a str,
    meaning: &'a str,
    spread: f64,
    hi_name: &'a str,
    hi_hue: Color32,
    hi_v: f64,
    lo_name: &'a str,
    lo_hue: Color32,
    lo_v: f64,
    has_reversal: bool,
    beads: Vec<TrackBead<'a>>,
}

#[derive(Default)]
pub(super) struct Panel {
    models_root: PathBuf,
    loaded: Option<Key>,
    result: Option<Result<Atlas, String>>,
    report_generation: u64,
    models_cache: Option<LoadedAtlasModels>,
    extra_arch: BTreeMap<String, portrait::ArchSummary>,
    pending: Option<(Key, bool, mpsc::Receiver<LoadReply>)>,
    inputs: Values,
    draft: Values,
    decision: Option<String>,
    editing: bool,
    input_axis: usize,
    focus: usize,
    hidden: BTreeSet<String>,
    people_filter: String,
    // Absence follows the active epoch, including after a live switch.
    epochs: BTreeMap<String, u64>,
    // Once the operator picks a preset, edits inputs, or opens a recorded decision,
    // never override their situation automatically.
    user_selected_situation: bool,
    auto_probed_identities: Option<Vec<String>>,
    auto_preset_label: Option<&'static str>,
    // Optional clickable pair spotlight from the Ensemble Temperament Tension Matrix.
    spotlight_pair: Option<(String, String)>,
    // Transient hover cross-highlight from the Tension Matrix (never locks spotlight).
    hovered_matrix_pair: Option<(String, String)>,
    // Bidirectional hover spotlight from persona identity chips or portrait cards.
    hovered_persona: Option<String>,
    // Memoized pairwise L1 divergence matrix keyed by report generation + visible epochs.
    pair_matrix_cache: Option<CachedPairMatrix>,
    // Cached portrait grid row heights for smooth viewport culling via `ui.is_rect_visible`.
    portrait_row_heights: Vec<f32>,
    portrait_layout_sig: (u32, usize, usize),
}

enum Action {
    Profile(String),
    Generation(String, String),
    Inspect(String),
    Retry,
}

impl App {
    pub(super) fn character_atlas(&mut self, ui: &mut Ui) {
        let people = self.snapshot.status["personas"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let action = egui::ScrollArea::vertical()
            .id_salt("character-atlas")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.atlas
                    .show(ui, &self.root, people, &self.home_index, &self.flow_ledger)
            })
            .inner;
        match action {
            Some(Action::Profile(id)) => self.show_person(&id),
            Some(Action::Generation(owner, change)) => {
                self.open_generation(ui.ctx(), owner, change, None)
            }
            Some(Action::Inspect(reference)) => self.open_resource(ui.ctx(), reference),
            Some(Action::Retry) | None => {}
        }
    }
}

impl Panel {
    pub(super) fn use_decision(&mut self, decision: String, owner: String, epoch: u64) {
        self.hidden.remove(&owner);
        self.epochs.insert(owner, epoch);
        self.decision = Some(decision);
        self.inputs.clear();
        self.draft.clear();
        self.editing = false;
        self.user_selected_situation = true;
        self.auto_preset_label = None;
    }

    fn reset_for_root(&mut self, root: &Path) {
        if self.models_root.as_path() == root {
            return;
        }
        self.models_root = root.to_path_buf();
        self.loaded = None;
        self.result = None;
        self.models_cache = None;
        self.extra_arch.clear();
        self.pending = None;
        self.auto_probed_identities = None;
        self.auto_preset_label = None;
        self.pair_matrix_cache = None;
        self.report_generation = self.report_generation.wrapping_add(1);
    }

    fn poll_pending(&mut self, ctx: &egui::Context, root: &Path, identities: &[String]) {
        let Some((loading, did_auto_probe, rx)) = &self.pending else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Disconnected) => LoadReply {
                models: None,
                extra_arch: BTreeMap::new(),
                resolved_inputs: loading.inputs.clone(),
                auto_label: None,
                result: Err("The character history reader stopped.".into()),
            },
            Err(TryRecvError::Empty) => return,
        };
        let loading = loading.clone();
        let did_auto_probe = *did_auto_probe;
        self.pending = None;

        if loading.root.as_path() != root {
            return;
        }

        if loading.identities == identities {
            if let Some(mut models) = reply.models {
                models.arch_by_package.extend(reply.extra_arch);
                self.models_cache = Some(models);
                self.extra_arch.clear();
            } else if !reply.extra_arch.is_empty() {
                if let Some(models) = self
                    .models_cache
                    .as_mut()
                    .filter(|m| m.root.as_path() == root && m.identities == identities)
                {
                    models.arch_by_package.extend(reply.extra_arch);
                } else {
                    self.extra_arch = reply.extra_arch;
                }
            }
        }

        let same_request = loading.root.as_path() == root
            && loading.identities == identities
            && loading.decision == self.decision
            && loading.inputs == self.inputs;
        if same_request {
            if did_auto_probe {
                self.auto_probed_identities = Some(loading.identities.clone());
            }
            if reply.auto_label.is_some() && self.user_selected_situation {
                ctx.request_repaint();
                return;
            }
            if let Some(label) = reply.auto_label {
                self.inputs = reply.resolved_inputs.clone();
                self.draft = reply.resolved_inputs.clone();
                self.auto_preset_label = Some(label);
            }
            self.loaded = Some(Key {
                root: loading.root,
                identities: loading.identities,
                inputs: reply.resolved_inputs,
                decision: loading.decision,
            });
            self.result = Some(reply.result);
            self.report_generation = self.report_generation.wrapping_add(1);
        } else if loading.root.as_path() == root
            && loading.identities == identities
            && self.decision.is_none()
        {
            // Re-evaluate immediately in memory if the operator switched presets while
            // the initial single-pass model load was in flight.
            if let Some(models) = self
                .models_cache
                .as_ref()
                .filter(|m| m.root.as_path() == root && m.identities == identities)
            {
                let should_auto_probe = self.inputs.is_empty()
                    && !self.user_selected_situation
                    && self.auto_probed_identities.as_deref() != Some(identities);
                let (resolved_inputs, auto_label, result) =
                    models.evaluate_for_inputs(&self.inputs, should_auto_probe);
                if should_auto_probe {
                    self.auto_probed_identities = Some(identities.to_vec());
                }
                if let Some(label) = auto_label {
                    self.inputs = resolved_inputs.clone();
                    self.draft = resolved_inputs.clone();
                    self.auto_preset_label = Some(label);
                }
                self.loaded = Some(Key {
                    root: root.to_path_buf(),
                    identities: identities.to_vec(),
                    inputs: resolved_inputs,
                    decision: None,
                });
                self.result = Some(result);
                self.report_generation = self.report_generation.wrapping_add(1);
            }
        }
    }

    fn ensure_loaded(&mut self, ctx: &egui::Context, root: &Path, key: Key) {
        self.reset_for_root(root);
        if self.loaded.as_ref() == Some(&key) {
            return;
        }
        if key.decision.is_none() {
            if let Some(models) = self
                .models_cache
                .as_ref()
                .filter(|m| m.root.as_path() == root && m.identities == key.identities)
            {
                self.pending = None;
                let should_auto_probe = key.inputs.is_empty()
                    && !self.user_selected_situation
                    && self.auto_probed_identities.as_ref() != Some(&key.identities);
                let (resolved_inputs, auto_label, result) =
                    models.evaluate_for_inputs(&key.inputs, should_auto_probe);
                if should_auto_probe {
                    self.auto_probed_identities = Some(key.identities.clone());
                }
                if let Some(label) = auto_label {
                    self.inputs = resolved_inputs.clone();
                    self.draft = resolved_inputs.clone();
                    self.auto_preset_label = Some(label);
                    ctx.request_repaint();
                }
                self.loaded = Some(Key {
                    root: key.root,
                    identities: key.identities,
                    inputs: resolved_inputs,
                    decision: None,
                });
                self.result = Some(result);
                self.report_generation = self.report_generation.wrapping_add(1);
                return;
            }
            if self.pending.as_ref().is_some_and(|(k, _, _)| {
                k.root.as_path() == root && k.decision.is_none() && k.identities == key.identities
            }) {
                return;
            }
        }
        if self.pending.as_ref().is_some_and(|(k, _, _)| k == &key) {
            return;
        }
        self.result = None;
        self.report_generation = self.report_generation.wrapping_add(1);
        self.loaded = None;
        let should_auto_probe = key.decision.is_none()
            && key.inputs.is_empty()
            && !self.user_selected_situation
            && self.auto_probed_identities.as_ref() != Some(&key.identities);
        let need_models_cache = self
            .models_cache
            .as_ref()
            .is_none_or(|m| m.root.as_path() != root || m.identities != key.identities);
        let known_arch_packages: BTreeSet<String> = if need_models_cache {
            BTreeSet::new()
        } else {
            self.models_cache
                .as_ref()
                .map(|m| m.arch_by_package.keys().cloned().collect())
                .unwrap_or_default()
        };
        let (tx, rx) = mpsc::channel();
        let (root, ctx, inputs) = (root.to_owned(), ctx.clone(), key.inputs.clone());
        let decision = key.decision.clone();
        let identities = key.identities.clone();
        self.pending = Some((key, should_auto_probe, rx));
        std::thread::spawn(move || {
            let contract = standard_contract();
            let reply = match open_atlas_db(&root) {
                Err(error) => LoadReply {
                    models: None,
                    extra_arch: BTreeMap::new(),
                    resolved_inputs: inputs,
                    auto_label: None,
                    result: Err(error),
                },
                Ok(db) => match decision {
                    Some(reference) => {
                        let cached_models = if need_models_cache {
                            LoadedAtlasModels::load(&db, root.clone(), identities, contract).ok()
                        } else {
                            None
                        };
                        let result = model::from_decision(&db, &[], &reference)
                            .map_err(|e| e.to_string());
                        let extra_arch = match &result {
                            Ok(report) => collect_missing_arch(
                                &db,
                                report,
                                contract,
                                cached_models.as_ref().map(|m| &m.arch_by_package),
                                &known_arch_packages,
                            ),
                            Err(_) => BTreeMap::new(),
                        };
                        LoadReply {
                            models: cached_models,
                            extra_arch,
                            resolved_inputs: inputs,
                            auto_label: None,
                            result,
                        }
                    }
                    None => match LoadedAtlasModels::load(&db, root.clone(), identities, contract) {
                        Err(error) => LoadReply {
                            models: None,
                            extra_arch: BTreeMap::new(),
                            resolved_inputs: inputs,
                            auto_label: None,
                            result: Err(error),
                        },
                        Ok(models) => {
                            let (resolved_inputs, auto_label, result) =
                                models.evaluate_for_inputs(&inputs, should_auto_probe);
                            LoadReply {
                                models: Some(models),
                                extra_arch: BTreeMap::new(),
                                resolved_inputs,
                                auto_label,
                                result,
                            }
                        }
                    },
                },
            };
            let _ = tx.send(reply);
            ctx.request_repaint();
        });
    }

    fn show(
        &mut self,
        ui: &mut Ui,
        root: &Path,
        people: &[Value],
        works: &home_index::Index,
        flow: &FlowLedger,
    ) -> Option<Action> {
        let mut action = None;
        let avail_w = ui.available_width().max(1.0_f32);
        let contract = standard_contract();
        let p = theme::palette(ui);
        self.reset_for_root(root);
        if self.pending.is_some() {
            let identities: Vec<String> = people
                .iter()
                .map(|person| s(&person["reference"], "digest").to_owned())
                .collect();
            self.poll_pending(ui.ctx(), root, &identities);
        }

        let (persona_total, evolved_total) = match self.result.as_ref() {
            Some(Ok(report)) => (
                report.people.len(),
                evolution::count_evolved_people(report),
            ),
            _ => (people.len(), 0),
        };

        let focus = self.focus.min(contract.outputs.len().saturating_sub(1));
        self.focus = focus;
        let hidden_count = people
            .iter()
            .filter(|person| self.hidden.contains(s(&person["body"], "id")))
            .count();
        let picker_label = if hidden_count > 0 {
            format!(
                "People ({}/{})…",
                people.len().saturating_sub(hidden_count),
                people.len()
            )
        } else {
            "Choose people…".to_owned()
        };

        // Unified Situation Synth + Spotlight + Ensemble bar (sheet title lives in stage::tool_sheet).
        self.controls(
            ui,
            avail_w,
            contract,
            people,
            persona_total,
            evolved_total,
            &picker_label,
        );

        // Avoid per-frame Vec<String> + BTreeMap cloning when loaded key already matches!
        if !self
            .loaded
            .as_ref()
            .is_some_and(|k| key_matches(k, root, people, &self.inputs, self.decision.as_deref()))
        {
            let identities: Vec<String> = people
                .iter()
                .map(|person| s(&person["reference"], "digest").to_owned())
                .collect();
            let key = Key {
                root: root.to_path_buf(),
                identities,
                inputs: self.inputs.clone(),
                decision: self.decision.clone(),
            };
            self.ensure_loaded(ui.ctx(), root, key);
        }
        ui.add_space(4.0_f32);
        // Never show the old chart under the label of a new situation.
        if !self
            .loaded
            .as_ref()
            .is_some_and(|k| key_matches(k, root, people, &self.inputs, self.decision.as_deref()))
        {
            design::state_card(
                ui,
                design::StateKind::Loading,
                "Checking adopted models…",
                "Evaluating adopted character models for the active situation.",
                |_| {},
            );
            return action;
        }
        let report = match self.result.as_ref()? {
            Err(error) => {
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Unable to inspect Character Atlas",
                    error,
                    |ui| {
                        if ui
                            .button("Retry")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.loaded = None;
                            self.models_cache = None;
                            self.extra_arch.clear();
                        }
                    },
                );
                return action;
            }
            Ok(data) => data,
        };
        if let Some(source) = &report.source {
            let owner_label = people
                .iter()
                .find(|p| s(&p["body"], "id") == source.owner.as_str())
                .map(|p| s(&p["body"], "label").trim())
                .filter(|label| !label.is_empty())
                .unwrap_or(source.owner.as_str());
            ui.horizontal_wrapped(|ui| {
                eyebrow(ui, "Received input");
                ui.label(
                    design::semibold(
                        format!(
                            "{owner_label} · epoch {} · {}",
                            source.epoch,
                            title(&source.basis)
                        ),
                        14.0_f32,
                    )
                    .color(theme::palette(ui).text),
                );
                if ui
                    .link("Recorded choice")
                    .on_hover_text(&source.decision)
                    .clicked()
                {
                    action = Some(Action::Inspect(source.decision.clone()));
                }
                if ui
                    .link("Provider receipt")
                    .on_hover_text(&source.provider_receipt)
                    .clicked()
                {
                    action = Some(Action::Inspect(source.provider_receipt.clone()));
                }
            });
            if let Some(work) = works.activity(&source.work) {
                ui.small(excerpt(&work.title, 120))
                    .on_hover_text(&work.title);
            }
            let inputs = if report.inputs.is_empty() {
                "All inputs unknown".into()
            } else {
                report
                    .inputs
                    .iter()
                    .map(|(id, v)| format!("{} {v:+.2}", title(id)))
                    .collect::<Vec<_>>()
                    .join("  ·  ")
            };
            ui.label(inputs);
            ui.small("Only the source persona at the named epoch received this input in that decision. Other portraits are local comparisons.");
            ui.add_space(6.0_f32);
        }
        let visible: Vec<_> = report
            .people
            .iter()
            .filter(|e| !self.hidden.contains(&e.owner))
            .collect();
        if visible.is_empty() {
            let (empty_title, empty_detail) = if report.people.is_empty() {
                (
                    "No personas yet",
                    "Open the command palette (⌘K → New persona…) to add a starting profile.",
                )
            } else {
                (
                    "No portraits selected",
                    "Every adopted persona is currently hidden from this Atlas view.",
                )
            };
            design::state_card(ui, design::StateKind::Empty, empty_title, empty_detail, |ui| {
                if !report.people.is_empty()
                    && ui
                        .button("Show everyone")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    self.hidden.clear();
                }
            });
            return action;
        }
        // Compute cohort-stable jewel colors across ALL report.people so filtering never shifts hues.
        let cohort_colors =
            theme::cohort_persona_colors(report.people.iter().map(|e| e.owner.as_str()));
        let color_for = |owner: &str| -> Color32 {
            cohort_colors
                .get(owner.trim())
                .copied()
                .unwrap_or_else(|| persona_color(owner))
        };

        // Ensemble Constellation Observatory + Bipolar Divergence Tension Gauges
        let constellation: Vec<ConstellationSeries<'_>> = visible
            .iter()
            .filter_map(|entry| {
                let model::Reading::Available { profile, epochs } = &entry.reading else {
                    return None;
                };
                let first = epochs.first()?;
                let chosen = self
                    .epochs
                    .get(&entry.owner)
                    .copied()
                    .and_then(|n| epochs.iter().find(|e| e.epoch == n))
                    .or_else(|| epochs.last())?;
                let evolved = epochs.len() > 1 && chosen.epoch > first.epoch;
                let has_e1_ghost = evolved
                    && first.numerical != chosen.numerical
                    && !first.inclinations.is_empty();
                let e1_ghost = has_e1_ghost.then_some(&first.inclinations);
                let mut shifts: Vec<ConstellationShift> = if has_e1_ghost {
                    contract
                        .outputs
                        .iter()
                        .enumerate()
                        .filter_map(|(axis_idx, axis)| {
                            let v1 = first.inclinations.get(&axis.id).copied()?;
                            let vn = chosen.inclinations.get(&axis.id).copied()?;
                            let delta = vn - v1;
                            (v1.is_finite()
                                && vn.is_finite()
                                && delta.is_finite()
                                && delta.abs() >= 1e-4_f64)
                                .then_some(ConstellationShift {
                                    axis_idx,
                                    v1,
                                    vn,
                                    reversed: v1 * vn < 0.0_f64,
                                })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                shifts.sort_by(|a, b| {
                    b.reversed
                        .cmp(&a.reversed)
                        .then_with(|| (b.vn - b.v1).abs().total_cmp(&(a.vn - a.v1).abs()))
                });
                Some(ConstellationSeries {
                    owner: entry.owner.as_str(),
                    name: profile.label.as_str(),
                    hue: color_for(&entry.owner),
                    epoch: chosen.epoch,
                    first_epoch: first.epoch,
                    evolved,
                    values: &chosen.inclinations,
                    e1_ghost,
                    shifts,
                })
            })
            .collect();
        let pair_valid = self.spotlight_pair.as_ref().is_none_or(|(a, b)| {
            a != b
                && constellation.iter().any(|s| s.owner == a.as_str())
                && constellation.iter().any(|s| s.owner == b.as_str())
        });
        if !pair_valid {
            self.spotlight_pair = None;
        }
        let hover_pair_valid = self.hovered_matrix_pair.as_ref().is_none_or(|(a, b)| {
            a != b
                && constellation.iter().any(|s| s.owner == a.as_str())
                && constellation.iter().any(|s| s.owner == b.as_str())
        });
        if !hover_pair_valid {
            self.hovered_matrix_pair = None;
        }
        if self
            .hovered_persona
            .as_ref()
            .is_some_and(|id| !constellation.iter().any(|s| s.owner == id.as_str()))
        {
            self.hovered_persona = None;
        }
        let mut next_hovered_persona: Option<String> = None;
        let hovered_persona_idx = self
            .hovered_persona
            .as_deref()
            .and_then(|owner| constellation.iter().position(|s| s.owner == owner));
        if constellation.len() >= 2 && !contract.outputs.is_empty() {
            let p = theme::palette(ui);
            let dark = ui.visuals().dark_mode;
            let mut focus = self
                .focus
                .min(contract.outputs.len().saturating_sub(1));
            let evolved = collect_evolved(&visible, &self.epochs, &cohort_colors, contract);
            let baseline_probe = report.inputs.is_empty() && report.source.is_none();

            // Memoized pairwise L1 divergence + FlowLedger stats keyed by report generation,
            // flow ledger generation, and visible member epochs.
            let total_axes = contract.outputs.len();
            let flow_gen = flow.generation;
            let matrix_hit = self.pair_matrix_cache.as_ref().is_some_and(|c| {
                c.report_generation == self.report_generation
                    && c.member_sig.len() == constellation.len()
                    && c.member_sig
                        .iter()
                        .zip(constellation.iter())
                        .all(|((owner, ep), s)| owner.as_str() == s.owner && *ep == s.epoch)
            });
            if !matrix_hit {
                let member_sig: Vec<(String, u64)> = constellation
                    .iter()
                    .map(|s| (s.owner.to_owned(), s.epoch))
                    .collect();
                let mut computed: Vec<PairTension> = Vec::with_capacity(
                    (constellation.len() * constellation.len().saturating_sub(1)) / 2,
                );
                for i in 0..constellation.len() {
                    for j in (i + 1)..constellation.len() {
                        let mut l1_sum = 0.0_f64;
                        let mut common_axes = 0usize;
                        let mut opposing_count = 0usize;
                        let mut axis_deltas: Vec<(usize, String, f64, f64, f64)> =
                            Vec::with_capacity(total_axes);
                        for (ax_idx, ax) in contract.outputs.iter().enumerate() {
                            let (Some(&vi), Some(&vj)) = (
                                constellation[i].values.get(&ax.id),
                                constellation[j].values.get(&ax.id),
                            ) else {
                                continue;
                            };
                            if !vi.is_finite() || !vj.is_finite() {
                                continue;
                            }
                            let diff = (vi - vj).abs();
                            l1_sum += diff;
                            common_axes += 1;
                            if vi * vj < 0.0_f64 && diff >= 0.25_f64 {
                                opposing_count += 1;
                            }
                            axis_deltas.push((ax_idx, ax.id.clone(), vi, vj, diff));
                        }
                        let mean_l1 = (common_axes > 0).then(|| l1_sum / common_axes as f64);
                        axis_deltas.sort_by(|a, b| b.4.total_cmp(&a.4));
                        axis_deltas.truncate(3);
                        let (ab, ba) =
                            flow.pair_summary(constellation[i].owner, constellation[j].owner);
                        computed.push(PairTension {
                            a: i,
                            b: j,
                            mean_l1,
                            common_axes,
                            total_axes,
                            opposing_count,
                            top_axes: axis_deltas,
                            flow: PairFlowStats::from_edges(ab, ba),
                        });
                    }
                }
                self.pair_matrix_cache = Some(CachedPairMatrix {
                    report_generation: self.report_generation,
                    flow_generation: flow_gen,
                    member_sig,
                    pairs: computed,
                });
            } else if let Some(cached) = self
                .pair_matrix_cache
                .as_mut()
                .filter(|c| c.flow_generation != flow_gen)
            {
                for pt in &mut cached.pairs {
                    if let (Some(sa), Some(sb)) =
                        (constellation.get(pt.a), constellation.get(pt.b))
                    {
                        let (ab, ba) = flow.pair_summary(sa.owner, sb.owner);
                        pt.flow = PairFlowStats::from_edges(ab, ba);
                    }
                }
                cached.flow_generation = flow_gen;
            }
            let pairs: &[PairTension] = self
                .pair_matrix_cache
                .as_ref()
                .map(|c| c.pairs.as_slice())
                .unwrap_or(&[]);

            let (l1_total, valid_pairs) = pairs.iter().fold((0.0_f64, 0usize), |(s, c), pt| {
                if let Some(v) = pt.mean_l1 {
                    (s + v, c + 1)
                } else {
                    (s, c)
                }
            });
            let ensemble_mean_l1 = (valid_pairs > 0).then(|| l1_total / valid_pairs as f64);
            // Cohort Diversity audit metrics (purely arithmetic over real finite outputs)
            let opposing_axes_count = contract
                .outputs
                .iter()
                .filter(|ax| {
                    let mut min_v = f64::INFINITY;
                    let mut max_v = f64::NEG_INFINITY;
                    for s in &constellation {
                        if let Some(&v) = s.values.get(&ax.id).filter(|v| v.is_finite()) {
                            min_v = min_v.min(v);
                            max_v = max_v.max(v);
                        }
                    }
                    min_v < 0.0_f64 && max_v > 0.0_f64 && (max_v - min_v) >= 0.25_f64
                })
                .count();
            let restraint_peers = constellation
                .iter()
                .filter(|s| {
                    s.values
                        .values()
                        .any(|&v| v.is_finite() && v < 0.0_f64)
                })
                .count();
            let peak_pair_idx = pairs
                .iter()
                .enumerate()
                .filter_map(|(idx, pt)| pt.mean_l1.map(|v| (idx, v)))
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(idx, _)| idx);
            let resolve_pair = |pair: Option<&(String, String)>| -> Option<(usize, usize)> {
                let (a_id, b_id) = pair?;
                let ia = constellation.iter().position(|s| s.owner == a_id.as_str())?;
                let ib = constellation.iter().position(|s| s.owner == b_id.as_str())?;
                Some(if ia < ib { (ia, ib) } else { (ib, ia) })
            };
            let locked_pair_indices = resolve_pair(self.spotlight_pair.as_ref());
            let hovered_pair_indices = resolve_pair(self.hovered_matrix_pair.as_ref());
            let active_pair_indices = hovered_pair_indices.or(locked_pair_indices);
            let is_transient_hover_spotlight =
                hovered_pair_indices.is_some() && hovered_pair_indices != locked_pair_indices;
            // Always honor locked or hovered pair spotlights, including 2-persona ensembles,
            // so locking a pair keeps its opposition chord & pair separation header intact.
            let radar_pair = active_pair_indices;
            let opposition_axis_idx: Option<usize> = radar_pair.and_then(|(ia, ib)| {
                pairs
                    .binary_search_by_key(&(ia, ib), |pt| (pt.a, pt.b))
                    .ok()
                    .and_then(|idx| pairs[idx].top_axes.first().map(|t| t.0))
            });
            let spread_member_indices: Vec<usize> = match active_pair_indices {
                Some((ia, ib)) => vec![ia, ib],
                None => (0..constellation.len()).collect(),
            };

            let mut reversed_axes = vec![false; contract.outputs.len()];
            for &si in &spread_member_indices {
                for sh in &constellation[si].shifts {
                    if sh.reversed && sh.axis_idx < reversed_axes.len() {
                        reversed_axes[sh.axis_idx] = true;
                    }
                }
            }
            let mut spreads: Vec<SpreadRow<'_>> = contract
                .outputs
                .iter()
                .enumerate()
                .filter_map(|(idx, axis)| {
                    let mut hi = ("", p.muted, f64::NEG_INFINITY, usize::MAX);
                    let mut lo = ("", p.muted, f64::INFINITY, usize::MAX);
                    let mut finite_count = 0usize;
                    for &si in &spread_member_indices {
                        let s = &constellation[si];
                        let Some(&v) = s.values.get(&axis.id) else {
                            continue;
                        };
                        if !v.is_finite() {
                            continue;
                        }
                        finite_count += 1;
                        if v > hi.2 {
                            hi = (s.name, s.hue, v, si);
                        }
                        if v < lo.2 {
                            lo = (s.name, s.hue, v, si);
                        }
                    }
                    if finite_count < 2 || !hi.2.is_finite() || !lo.2.is_finite() {
                        return None;
                    }
                    let spread = hi.2 - lo.2;
                    if !spread.is_finite() {
                        return None;
                    }
                    let mut beads: Vec<TrackBead<'_>> =
                        Vec::with_capacity(spread_member_indices.len());
                    for &si in &spread_member_indices {
                        let s = &constellation[si];
                        if si != lo.3 && si != hi.3 {
                            if let Some(&v) = s.values.get(&axis.id).filter(|v| v.is_finite()) {
                                beads.push(TrackBead {
                                    name: s.name,
                                    hue: s.hue,
                                    value: v,
                                });
                            }
                        }
                    }
                    if lo.3 < constellation.len() {
                        beads.push(TrackBead {
                            name: lo.0,
                            hue: lo.1,
                            value: lo.2,
                        });
                    }
                    if hi.3 < constellation.len() && hi.3 != lo.3 {
                        beads.push(TrackBead {
                            name: hi.0,
                            hue: hi.1,
                            value: hi.2,
                        });
                    }
                    Some(SpreadRow {
                        axis_idx: idx,
                        id: axis.id.as_str(),
                        meaning: axis.meaning.as_str(),
                        spread,
                        hi_name: hi.0,
                        hi_hue: hi.1,
                        hi_v: hi.2,
                        lo_name: lo.0,
                        lo_hue: lo.1,
                        lo_v: lo.2,
                        has_reversal: reversed_axes.get(idx).copied().unwrap_or(false),
                        beads,
                    })
                })
                .collect();
            spreads.sort_by(|a, b| b.spread.total_cmp(&a.spread));
            let mut next_pair_action: Option<Option<(String, String)>> = None;
            let mut matrix_hovered_owners: Option<(String, String)> = None;

            ui.allocate_ui_with_layout(
                egui::vec2(avail_w, 0.0_f32),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(avail_w);
                    card(ui)
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            let obs_avail = ui
                                .available_width()
                                .min((avail_w - 20.0_f32).max(0.0_f32));
                            ui.set_width(obs_avail);
                            ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        eyebrow(ui, "Ensemble constellation observatory");
                        for (si, s) in constellation.iter().enumerate() {
                            let member_state = if let Some(hi) = hovered_persona_idx {
                                Some(si == hi)
                            } else {
                                radar_pair.map(|(a, b)| si == a || si == b)
                            };
                            if paint_observatory_identity_chip(ui, s, member_state) {
                                next_hovered_persona = Some(s.owner.to_owned());
                            }
                        }
                        if !report.inputs.is_empty() {
                            if let Some(auto_label) =
                                self.auto_preset_label.filter(|_| report.source.is_none())
                            {
                                paint_auto_probe_badge(ui, auto_label);
                            } else {
                                theme::badge(ui, "Contextual probe", TEAL);
                            }
                            let active_inputs = input_label(&report.inputs).replace("  ·  ", " · ");
                            ui.add(
                                egui::Label::new(
                                    RichText::new(excerpt(&active_inputs, 96))
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.muted),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(false),
                            )
                            .on_hover_text(&active_inputs);
                        } else if report.source.is_none() {
                            design::pill_tag(ui, "Baseline · all unknown", p.accent, false, true)
                                .on_hover_text(
                                    "All situational inputs are unknown; every portrait reflects its baseline model.",
                                );
                        }
                        // Compact Cohort Diversity strip (Mean L1 · Opposing axes · Restraint (<0))
                        if let Some(mean_l1) = ensemble_mean_l1 {
                            let div_text = format!(
                                "Mean L1 {mean_l1:.2} · Opposing {opposing_axes_count}/{total_axes} · Restraint (<0) {restraint_peers}/{}",
                                constellation.len()
                            );
                            design::pill_tag(ui, &div_text, p.muted, true, false).on_hover_text(
                                "Cohort diversity audit across visible models:\n• Mean L1: mean pairwise axis divergence\n• Opposing: axes where peers lean in opposite signs (Δ ≥ 0.25)\n• Restraint (<0): peers expressing at least one negative inclination",
                            );
                            if constellation.len() >= 3 && mean_l1 < 0.18_f64 && !baseline_probe {
                                design::pill_tag(
                                    ui,
                                    "Low spread · check homogeneity",
                                    p.amber,
                                    false,
                                    true,
                                )
                                .on_hover_text(
                                    "Visible models show narrow L1 spread (< 0.18) on this contextual probe — inspect whether distinct temperaments are converging.",
                                );
                            }
                        }
                    });
                    ui.add_space(3.0_f32);

                    let draw_radar = |ui: &mut Ui, focus: &mut usize| {
                        let canvas_w = ui.available_width().min(420.0_f32);
                        let has_e1_ghost = constellation.iter().any(|s| s.e1_ghost.is_some());
                        // Header sub-row keeps −1 · 0 · +1 and E1 legends completely clear of the 6 o'clock spoke label.
                        ui.scope(|ui| {
                            ui.set_max_width(canvas_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.label(
                                    RichText::new("Scale −1 · 0 · +1")
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                );
                                if has_e1_ghost {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new("┄ E1 baseline · ↷ E1→Now")
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(p.muted),
                                            );
                                        },
                                    );
                                }
                            });
                        });
                        ui.add_space(2.0_f32);
                        let canvas_h = 208.0_f32;
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(canvas_w, canvas_h),
                            egui::Sense::click(),
                        );
                        let painter = ui.painter_at(rect);
                        let center = rect.center();
                        let horiz_max = (canvas_w * 0.5_f32) - 56.0_f32;
                        let radius = ((canvas_w.min(canvas_h) * 0.5_f32) - 34.0_f32)
                            .min(horiz_max)
                            .clamp(44.0_f32, 66.0_f32);
                        let n = contract.outputs.len().max(1);
                        let axis_at = |pos: egui::Pos2| -> Option<usize> {
                            let delta = pos - center;
                            if delta.length() < 12.0_f32 {
                                return None;
                            }
                            let raw = delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2;
                            let norm = raw.rem_euclid(std::f32::consts::TAU);
                            Some(
                                ((norm / std::f32::consts::TAU) * n as f32).round() as usize % n,
                            )
                        };
                        let hover_axis = resp.hover_pos().and_then(axis_at);
                        if let Some(pos) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
                            if let Some(idx) = axis_at(pos) {
                                *focus = idx;
                            }
                        }
                        paint_constellation_observatory(
                            &painter,
                            rect,
                            center,
                            radius,
                            contract,
                            &constellation,
                            &reversed_axes,
                            radar_pair,
                            hovered_persona_idx,
                            opposition_axis_idx,
                            *focus,
                            hover_axis,
                            p,
                            dark,
                        );
                        let accent_ink = p.ink(theme::ACCENT);
                        let gold_ink = p.ink(p.amber);
                        let teal_ink = p.ink(TEAL);
                        if let Some(idx) = hover_axis {
                            type RankedConstellationRow<'a> =
                                (&'a str, Color32, u64, u64, Option<f64>, Option<f64>);
                            let ax = &contract.outputs[idx];
                            let mut ranked: Vec<RankedConstellationRow<'_>> =
                                constellation
                                    .iter()
                                    .map(|s| {
                                        let v = s
                                            .values
                                            .get(&ax.id)
                                            .copied()
                                            .filter(|v| v.is_finite());
                                        let e1_val = s.e1_ghost.and_then(|m| {
                                            m.get(&ax.id).copied().filter(|v| v.is_finite())
                                        });
                                        (s.name, s.hue, s.epoch, s.first_epoch, v, e1_val)
                                    })
                                    .collect();
                            ranked.sort_by(|a, b| match (a.4, b.4) {
                                (Some(va), Some(vb)) => vb.total_cmp(&va),
                                (Some(_), None) => std::cmp::Ordering::Less,
                                (None, Some(_)) => std::cmp::Ordering::Greater,
                                (None, None) => std::cmp::Ordering::Equal,
                            });
                            let finite_vals: Vec<f64> =
                                ranked.iter().filter_map(|r| r.4).collect();
                            let axis_spread = if finite_vals.len() >= 2 {
                                Some(finite_vals[0] - finite_vals[finite_vals.len() - 1])
                            } else {
                                None
                            };
                            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_ui(|ui| {
                                    ui.label(design::semibold(title(&ax.id), 14.0_f32).color(p.text));
                                    ui.small(&ax.meaning);
                                    ui.add_space(4.0_f32);
                                    for &(name, hue, ep, first_ep, v_opt, e1_val) in &ranked {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            ui.label(
                                                design::semibold(
                                                    format!("{name} (E{ep})"),
                                                    theme::SMALL_TEXT,
                                                )
                                                .color(p.ink(hue)),
                                            );
                                            match v_opt {
                                                Some(v) => {
                                                    if let Some(v1) = e1_val
                                                        .filter(|&v1| (v - v1).abs() >= 1e-4_f64)
                                                    {
                                                        let delta = v - v1;
                                                        if v1 * v < 0.0_f64 {
                                                            ui.label(
                                                                design::mono_bold(
                                                                    format!(
                                                                        "E{first_ep} {v1:+.2} → {v:+.2} ↔"
                                                                    ),
                                                                    11.0_f32,
                                                                )
                                                                .color(gold_ink),
                                                            );
                                                        } else {
                                                            let shift_ink = if delta >= 0.0_f64 {
                                                                teal_ink
                                                            } else {
                                                                accent_ink
                                                            };
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "E{first_ep} {v1:+.2} → {v:+.2}"
                                                                ))
                                                                .monospace()
                                                                .size(11.0_f32)
                                                                .color(p.text),
                                                            );
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "({delta:+.2})"
                                                                ))
                                                                .monospace()
                                                                .size(10.5_f32)
                                                                .color(shift_ink),
                                                            );
                                                        }
                                                    } else {
                                                        ui.monospace(format!("{v:+.2}"));
                                                    }
                                                }
                                                None => {
                                                    ui.label(
                                                        RichText::new("—")
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(p.muted),
                                                    );
                                                }
                                            }
                                        });
                                    }
                                    ui.add_space(3.0_f32);
                                    let spread_str = axis_spread
                                        .map(|d| format!("Spread Δ {d:.2}"))
                                        .unwrap_or_else(|| "Spread —".to_owned());
                                    ui.small(format!(
                                        "{spread_str} · Click to spotlight across portraits"
                                    ));
                                });
                        }
                        ui.add_space(3.0_f32);
                        let focus_axis = &contract.outputs[*focus];
                        let focus_spread = {
                            let mut lo = f64::INFINITY;
                            let mut hi = f64::NEG_INFINITY;
                            let mut cnt = 0usize;
                            for s in &constellation {
                                if let Some(v) = s
                                    .values
                                    .get(&focus_axis.id)
                                    .copied()
                                    .filter(|v| v.is_finite())
                                {
                                    lo = lo.min(v);
                                    hi = hi.max(v);
                                    cnt += 1;
                                }
                            }
                            (cnt >= 2).then_some(hi - lo)
                        };
                        ui.scope(|ui| {
                            ui.set_max_width(canvas_w);
                            ui.spacing_mut().item_spacing.y = 3.0_f32;
                            ui.spacing_mut().interact_size.y = 16.0_f32;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(
                                            format!(
                                                "Spotlight · {}",
                                                title(&focus_axis.id)
                                            ),
                                            theme::SMALL_TEXT,
                                        )
                                        .color(accent_ink),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_text(&focus_axis.meaning);
                                if let Some(sp) = focus_spread {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!("Δ {sp:.2}"))
                                                    .monospace()
                                                    .size(10.5_f32)
                                                    .color(p.muted),
                                            )
                                            .on_hover_text(
                                                "Max − Min spread across visible personas on the spotlighted axis",
                                            );
                                        },
                                    );
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);
                                for s in &constellation {
                                    let val_opt = s
                                        .values
                                        .get(&focus_axis.id)
                                        .copied()
                                        .filter(|v| v.is_finite());
                                    let val_txt = match val_opt {
                                        Some(v) => format!("{v:+.2}"),
                                        None => "—".to_owned(),
                                    };
                                    let chip_fill = p.panel.lerp_to_gamma(
                                        p.ink(s.hue),
                                        if dark { 0.12_f32 } else { 0.065_f32 },
                                    );
                                    let chip_ink = p.ink_on(s.hue, chip_fill);
                                    egui::Frame::new()
                                        .fill(chip_fill)
                                        .stroke(Stroke::new(
                                            0.75_f32,
                                            p.ink(s.hue).gamma_multiply(0.32_f32),
                                        ))
                                        .corner_radius(5)
                                        .inner_margin(egui::Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 3.5_f32;
                                                ui.add(
                                                    egui::Label::new(
                                                        design::semibold(s.name, 10.5_f32)
                                                            .color(chip_ink),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(val_txt)
                                                            .monospace()
                                                            .size(10.5_f32)
                                                            .color(chip_ink),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false),
                                                );
                                            });
                                        });
                                }
                            });
                        });
                        ui.add_space(4.0_f32);
                        let mut legend_axis_click: Option<String> = None;
                        ui.scope(|ui| {
                            ui.set_max_width(canvas_w);
                            legend_axis_click = super::radar::paint_axis_code_legend(
                                ui,
                                "atlas-radar-axis-legend",
                                contract,
                                Some(focus_axis.id.as_str()),
                                true,
                                p,
                            );
                        });
                        if let Some(axis_id) = legend_axis_click {
                            if let Some(idx) =
                                contract.outputs.iter().position(|a| a.id == axis_id)
                            {
                                *focus = idx;
                            }
                        }
                        if !evolved.is_empty() {
                            ui.add_space(2.0_f32);
                            draw_evolution_callout(ui, canvas_w, &evolved, baseline_probe, focus);
                        }
                    };
                    let draw_spread = |ui: &mut Ui,
                                       focus: &mut usize,
                                       next_pair: &mut Option<Option<(String, String)>>| {
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0_f32;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 2.0_f32);
                                if let Some((ia, ib)) = radar_pair {
                                    let tag = if is_transient_hover_spotlight {
                                        "Preview"
                                    } else {
                                        "Pair separation"
                                    };
                                    ui.label(
                                        design::semibold(
                                            format!(
                                                "{tag} · {} ↔ {}",
                                                constellation[ia].name, constellation[ib].name
                                            ),
                                            15.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    if locked_pair_indices.is_some()
                                        && ui
                                            .small_button("Show all")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(
                                                "Clear pair spotlight and show full ensemble",
                                            )
                                            .clicked()
                                    {
                                        *next_pair = Some(None);
                                    }
                                } else {
                                    ui.label(
                                        design::semibold(
                                            "Widest trait separation on this situation",
                                            15.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new("Max − Min · click to spotlight")
                                            .size(11.5_f32)
                                            .color(p.muted),
                                    );
                                }
                            });
                            let teal_ink = p.ink(TEAL);
                            let accent_ink = p.ink(theme::ACCENT);
                            for spread_row in spreads.iter().take(4) {
                                let axis_idx = spread_row.axis_idx;
                                let ax = spread_row.id;
                                let meaning = spread_row.meaning;
                                let spread = spread_row.spread;
                                ui.push_id(axis_idx, |ui| {
                                    let selected = *focus == axis_idx;
                                    let row_fill = if selected {
                                        p.panel.lerp_to_gamma(
                                            teal_ink,
                                            if dark { 0.13_f32 } else { 0.07_f32 },
                                        )
                                    } else {
                                        p.field
                                    };
                                    let row_edge = if selected {
                                        teal_ink.gamma_multiply(0.65_f32)
                                    } else {
                                        p.hairline
                                    };
                                    let surface = row_fill;
                                    let row_title_col = if selected {
                                        p.ink_on(TEAL, surface)
                                    } else {
                                        p.ink_on(p.text, surface)
                                    };
                                    let row_gold_ink = p.ink_on(p.amber, surface);
                                    let row = egui::Frame::new()
                                        .fill(row_fill)
                                        .stroke(Stroke::new(
                                            if selected { 1.0_f32 } else { 0.75_f32 },
                                            row_edge,
                                        ))
                                        .corner_radius(6)
                                        .inner_margin(egui::Margin {
                                            left: 10,
                                            right: 8,
                                            top: 3,
                                            bottom: 3,
                                        })
                                        .show(ui, |ui| {
                                            let row_w =
                                                (ui.available_width() - 2.0_f32).max(0.0_f32);
                                            ui.set_min_width(row_w);
                                            ui.spacing_mut().item_spacing.y = 2.0_f32;
                                            ui.spacing_mut().interact_size.y = 15.0_f32;
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                ui.add(
                                                    egui::Label::new(
                                                        design::semibold(title(ax), 12.5_f32)
                                                            .color(row_title_col),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false),
                                                );
                                                if spread_row.has_reversal {
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::mono_bold("↔", 11.0_f32)
                                                                .color(row_gold_ink),
                                                        )
                                                        .wrap_mode(egui::TextWrapMode::Extend)
                                                        .selectable(false),
                                                    );
                                                }
                                                if selected {
                                                    let spot_fill =
                                                        accent_ink.gamma_multiply(0.12_f32);
                                                    let spot_ink = p.ink_on(
                                                        theme::ACCENT,
                                                        surface.blend(spot_fill),
                                                    );
                                                    egui::Frame::new()
                                                        .fill(spot_fill)
                                                        .stroke(Stroke::new(
                                                            0.75_f32,
                                                            accent_ink.gamma_multiply(0.35_f32),
                                                        ))
                                                        .corner_radius(4)
                                                        .inner_margin(egui::Margin::symmetric(5, 0))
                                                        .show(ui, |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    design::mono_bold(
                                                                        "SPOTLIGHT",
                                                                        9.5_f32,
                                                                    )
                                                                    .color(spot_ink),
                                                                )
                                                                .wrap_mode(
                                                                    egui::TextWrapMode::Extend,
                                                                )
                                                                .selectable(false),
                                                            );
                                                        });
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let delta_fill =
                                                            teal_ink.gamma_multiply(0.11_f32);
                                                        let delta_ink = p.ink_on(
                                                            TEAL,
                                                            surface.blend(delta_fill),
                                                        );
                                                        egui::Frame::new()
                                                            .fill(delta_fill)
                                                            .stroke(Stroke::new(
                                                                0.75_f32,
                                                                teal_ink.gamma_multiply(0.30_f32),
                                                            ))
                                                            .corner_radius(5)
                                                            .inner_margin(egui::Margin::symmetric(
                                                                6, 1,
                                                            ))
                                                            .show(ui, |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        design::mono_bold(
                                                                            format!(
                                                                                "Δ {spread:.2}"
                                                                            ),
                                                                            11.0_f32,
                                                                        )
                                                                        .color(delta_ink),
                                                                    )
                                                                    .wrap_mode(
                                                                        egui::TextWrapMode::Extend,
                                                                    )
                                                                    .selectable(false),
                                                                );
                                                            });
                                                    },
                                                );
                                            });

                                            let lo_ink = p.ink_on(spread_row.lo_hue, surface);
                                            let hi_ink = p.ink_on(spread_row.hi_hue, surface);
                                            let ptr_hover_pos =
                                                ui.input(|i| i.pointer.hover_pos());
                                            let mut hovered_bead: Option<usize> = None;
                                            if row_w >= 296.0_f32 {
                                                let side_w = (row_w * 0.25_f32)
                                                    .clamp(74.0_f32, 148.0_f32);
                                                let gap_x = 6.0_f32;
                                                let track_w = (row_w
                                                    - side_w * 2.0_f32
                                                    - gap_x * 2.0_f32)
                                                    .max(72.0_f32);
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap_x;
                                                    ui.spacing_mut().interact_size.y = 14.0_f32;
                                                    let (left_rect, _) = ui.allocate_exact_size(
                                                        egui::vec2(side_w, 14.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    paint_gauge_endpoint(
                                                        ui,
                                                        left_rect,
                                                        spread_row.lo_name,
                                                        spread_row.lo_v,
                                                        lo_ink,
                                                        true,
                                                    );
                                                    let (track_rect, _) = ui.allocate_exact_size(
                                                        egui::vec2(track_w, 14.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    hovered_bead = paint_bipolar_tension_track(
                                                        ui.painter(),
                                                        track_rect,
                                                        surface,
                                                        spread_row.lo_v,
                                                        lo_ink,
                                                        spread_row.hi_v,
                                                        hi_ink,
                                                        &spread_row.beads,
                                                        ptr_hover_pos,
                                                        p,
                                                        dark,
                                                    );
                                                    let (right_rect, _) = ui.allocate_exact_size(
                                                        egui::vec2(side_w, 14.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    paint_gauge_endpoint(
                                                        ui,
                                                        right_rect,
                                                        spread_row.hi_name,
                                                        spread_row.hi_v,
                                                        hi_ink,
                                                        false,
                                                    );
                                                });
                                            } else {
                                                let (track_rect, _) = ui.allocate_exact_size(
                                                    egui::vec2(row_w.max(40.0_f32), 15.0_f32),
                                                    egui::Sense::hover(),
                                                );
                                                hovered_bead = paint_bipolar_tension_track(
                                                    ui.painter(),
                                                    track_rect,
                                                    surface,
                                                    spread_row.lo_v,
                                                    lo_ink,
                                                    spread_row.hi_v,
                                                    hi_ink,
                                                    &spread_row.beads,
                                                    ptr_hover_pos,
                                                    p,
                                                    dark,
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().interact_size.y = 15.0_f32;
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "{} {:+.2}",
                                                                excerpt(spread_row.lo_name, 10),
                                                                spread_row.lo_v
                                                            ))
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(lo_ink),
                                                        )
                                                        .wrap_mode(egui::TextWrapMode::Extend)
                                                        .selectable(false),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(format!(
                                                                        "{} {:+.2}",
                                                                        excerpt(
                                                                            spread_row.hi_name,
                                                                            10
                                                                        ),
                                                                        spread_row.hi_v
                                                                    ))
                                                                    .monospace()
                                                                    .size(11.0_f32)
                                                                    .color(hi_ink),
                                                                )
                                                                .wrap_mode(
                                                                    egui::TextWrapMode::Extend,
                                                                )
                                                                .selectable(false),
                                                            );
                                                        },
                                                    );
                                                });
                                            }
                                            hovered_bead
                                        });
                                    let hovered_bead = row.inner;
                                    let row = row.response;
                                    let mut hover_lines = Vec::new();
                                    if let Some(bi) = hovered_bead {
                                        if let Some(bead) = spread_row.beads.get(bi) {
                                            let mut cluster: Vec<&TrackBead<'_>> = spread_row
                                                .beads
                                                .iter()
                                                .filter(|b| (b.value - bead.value).abs() <= 0.035_f64)
                                                .collect();
                                            cluster.sort_by(|a, b| b.value.total_cmp(&a.value));
                                            if cluster.len() == 1 {
                                                hover_lines.push(format!(
                                                    "● {} {:+.3}  ({})",
                                                    bead.name,
                                                    bead.value,
                                                    title(ax)
                                                ));
                                            } else {
                                                let joined = cluster
                                                    .iter()
                                                    .map(|b| format!("{} {:+.3}", b.name, b.value))
                                                    .collect::<Vec<_>>()
                                                    .join(" · ");
                                                hover_lines.push(format!("● {joined}"));
                                            }
                                            if spread_row.beads.len() > 2 {
                                                let mut sorted_beads = spread_row.beads.clone();
                                                sorted_beads
                                                    .sort_by(|a, b| b.value.total_cmp(&a.value));
                                                let summary = sorted_beads
                                                    .iter()
                                                    .map(|b| format!("{} {:+.2}", b.name, b.value))
                                                    .collect::<Vec<_>>()
                                                    .join(" · ");
                                                hover_lines.push(format!("All: {summary}"));
                                            }
                                        }
                                    }
                                    hover_lines.push(meaning.to_owned());
                                    hover_lines.push(format!(
                                        "{}: {:+.3}  ·  {}: {:+.3}  (Δ {:.3})",
                                        spread_row.lo_name,
                                        spread_row.lo_v,
                                        spread_row.hi_name,
                                        spread_row.hi_v,
                                        spread
                                    ));
                                    if spread_row.has_reversal {
                                        for s in &constellation {
                                            if let Some(sh) = s
                                                .shifts
                                                .iter()
                                                .find(|sh| sh.axis_idx == axis_idx && sh.reversed)
                                            {
                                                hover_lines.push(format!(
                                                    "Polarity reversal · {}: E{} {:+.2} → E{} {:+.2} ↔",
                                                    s.name,
                                                    s.first_epoch,
                                                    sh.v1,
                                                    s.epoch,
                                                    sh.vn
                                                ));
                                            }
                                        }
                                    }
                                    hover_lines.push(format!(
                                        "Click to spotlight {} across every portrait below",
                                        title(ax)
                                    ));
                                    let button = ui
                                        .interact(
                                            row.rect,
                                            ui.id().with("spread-axis"),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(hover_lines.join("\n"));
                                    button.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::WidgetType::SelectableLabel,
                                            true,
                                            selected,
                                            title(ax),
                                        )
                                    });
                                    if selected || button.hovered() || button.has_focus() {
                                        let r = row.rect;
                                        let rail_col = if selected {
                                            teal_ink
                                        } else {
                                            accent_ink.gamma_multiply(0.75_f32)
                                        };
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_max(
                                                egui::pos2(r.left() + 1.0_f32, r.top() + 3.0_f32),
                                                egui::pos2(
                                                    r.left() + 3.5_f32,
                                                    r.bottom() - 3.0_f32,
                                                ),
                                            ),
                                            1.5_f32,
                                            rail_col,
                                        );
                                    }
                                    if button.clicked() {
                                        *focus = axis_idx;
                                    }
                                });
                            }
                        });
                    };
                    let matrix_caption = if let Some((ia, ib)) = active_pair_indices {
                        let pair_opt = pairs.iter().find(|pt| pt.a == ia && pt.b == ib);
                        let l1_note = match pair_opt.and_then(|pt| pt.mean_l1) {
                            Some(l1) => {
                                let cov = pair_opt
                                    .filter(|pt| pt.common_axes < pt.total_axes)
                                    .map(|pt| {
                                        format!(
                                            " across {}/{} axes",
                                            pt.common_axes, pt.total_axes
                                        )
                                    })
                                    .unwrap_or_default();
                                format!("mean L1 {l1:.2}/axis{cov}")
                            }
                            None => "no common finite axes".to_owned(),
                        };
                        if is_transient_hover_spotlight {
                            format!(
                                "Previewing {} ↔ {} ({l1_note}) · click cell to lock",
                                constellation[ia].name, constellation[ib].name
                            )
                        } else {
                            format!(
                                "Spotlighting {} ↔ {} ({l1_note}) · click cell or Clear",
                                constellation[ia].name, constellation[ib].name
                            )
                        }
                    } else if let Some(mean) = ensemble_mean_l1 {
                        format!(
                            "Mean L1 {mean:.2}/axis · {} · click a cell to spotlight",
                            counted(valid_pairs as u64, "pair", "pairs")
                        )
                    } else {
                        "No common finite output axes available to compare pairs yet."
                            .to_owned()
                    };
                    let avail = obs_avail;
                    if avail >= 1080.0_f32 {
                        let gap = 10.0_f32;
                        let usable = avail - gap * 2.0_f32;
                        let radar_w = (usable * 0.33_f32).clamp(310.0_f32, 410.0_f32);
                        let matrix_w = (usable * 0.30_f32).clamp(276.0_f32, 366.0_f32);
                        let spread_w = (usable - radar_w - matrix_w).max(280.0_f32);
                        let prev_x = ui.spacing().item_spacing.x;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(radar_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_radar(ui, &mut focus);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(spread_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_spread(ui, &mut focus, &mut next_pair_action);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(matrix_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                matrix_hovered_owners = paint_tension_matrix_panel(
                                    ui,
                                    &constellation,
                                    pairs,
                                    peak_pair_idx,
                                    locked_pair_indices,
                                    &matrix_caption,
                                    &mut focus,
                                    &mut next_pair_action,
                                    p,
                                    dark,
                                );
                            });
                        });
                    } else if avail >= 720.0_f32 {
                        let gap = 12.0_f32;
                        let radar_w = (avail * 0.42_f32).clamp(300.0_f32, 410.0_f32);
                        let right_w = (avail - radar_w - gap).max(200.0_f32);
                        let prev_x = ui.spacing().item_spacing.x;
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(radar_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_radar(ui, &mut focus);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(right_w);
                                ui.spacing_mut().item_spacing.x = prev_x;
                                draw_spread(ui, &mut focus, &mut next_pair_action);
                            });
                        });
                        ui.add_space(6.0_f32);
                        matrix_hovered_owners = paint_tension_matrix_panel(
                            ui,
                            &constellation,
                            pairs,
                            peak_pair_idx,
                            locked_pair_indices,
                            &matrix_caption,
                            &mut focus,
                            &mut next_pair_action,
                            p,
                            dark,
                        );
                    } else {
                        draw_radar(ui, &mut focus);
                        ui.add_space(8.0_f32);
                        draw_spread(ui, &mut focus, &mut next_pair_action);
                        ui.add_space(6.0_f32);
                        matrix_hovered_owners = paint_tension_matrix_panel(
                            ui,
                            &constellation,
                            pairs,
                            peak_pair_idx,
                            locked_pair_indices,
                            &matrix_caption,
                            &mut focus,
                            &mut next_pair_action,
                            p,
                            dark,
                        );
                    }
                        });
                },
            );
            if focus != self.focus {
                self.focus = focus;
                ui.ctx().request_repaint();
            }
            if let Some(pair_update) = next_pair_action {
                if self.spotlight_pair != pair_update {
                    self.spotlight_pair = pair_update;
                    ui.ctx().request_repaint();
                }
            }
            if matrix_hovered_owners != self.hovered_matrix_pair {
                self.hovered_matrix_pair = matrix_hovered_owners;
                ui.ctx().request_repaint();
            }
            ui.add_space(3.0_f32);
        }
        let any_available = !constellation.is_empty();
        let any_evolved = constellation.iter().any(|s| s.e1_ghost.is_some());
        let mut trigger_retry = false;
        if !any_available {
            ui.horizontal_wrapped(|ui| {
                eyebrow(ui, &format!("Personas · 0/{} readable", visible.len()));
                if ui
                    .small_button("Retry Atlas")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    trigger_retry = true;
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                eyebrow(ui, "Model signatures");
                ui.small(if any_evolved {
                    "Dashed contour: E1 baseline   ·   Solid polygon: chosen epoch   ·   Scale: −1 to +1"
                } else {
                    "Solid polygon: active epoch   ·   Scale: −1 to +1"
                });
                let codes_fill = p.wash(p.muted);
                let codes_ink = p.ink_on(p.muted, codes_fill);
                let codes_btn = ui
                    .add(
                        egui::Button::new(
                            RichText::new("Axis codes · V/A/D ?")
                                .monospace()
                                .size(11.0_f32)
                                .color(codes_ink),
                        )
                        .fill(codes_fill)
                        .stroke(Stroke::new(0.85_f32, p.border_for(p.muted)))
                        .corner_radius(5)
                        .small(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to inspect radar & ribbon axis codes and V/A/D definitions");
                egui::Popup::from_toggle_button_response(&codes_btn)
                    .id(egui::Id::new("atlas-axis-codes-popup"))
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.label(design::semibold("Radar & ribbon axis codes · V/A/D", 12.5_f32));
                        ui.add_space(4.0_f32);
                        let half = contract.outputs.len().div_ceil(2);
                        egui::Grid::new("atlas-axis-code-legend")
                            .spacing([14.0_f32, 2.0_f32])
                            .show(ui, |ui| {
                                for row in 0..half {
                                    if let Some(a) = contract.outputs.get(row) {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            ui.label(design::mono_bold(
                                                format!(
                                                    "{} / {}",
                                                    super::radar::radar_axis_code(&a.id),
                                                    portrait::ribbon_axis_abbr(&a.id)
                                                ),
                                                11.0_f32,
                                            ));
                                            ui.small(title(&a.id));
                                        });
                                    }
                                    if let Some(b) = contract.outputs.get(row + half) {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            ui.label(design::mono_bold(
                                                format!(
                                                    "{} / {}",
                                                    super::radar::radar_axis_code(&b.id),
                                                    portrait::ribbon_axis_abbr(&b.id)
                                                ),
                                                11.0_f32,
                                            ));
                                            ui.small(title(&b.id));
                                        });
                                    }
                                    ui.end_row();
                                }
                            });
                        ui.add_space(5.0_f32);
                        ui.separator();
                        ui.add_space(3.0_f32);
                        ui.small(
                            "V = Valence (pleasantness) · A = Arousal (activation) · D = Dominance (control)\n● VAD — Affective inputs have nonzero outgoing weights affecting inclination outputs.",
                        );
                    });
                if constellation.len() < 2 && !report.inputs.is_empty() {
                    if let Some(auto_label) =
                        self.auto_preset_label.filter(|_| report.source.is_none())
                    {
                        paint_auto_probe_badge(ui, auto_label);
                    }
                }
                if let Some((ref a, ref b)) = self.spotlight_pair {
                    let name_a = visible
                        .iter()
                        .find(|e| e.owner == *a)
                        .and_then(|e| match &e.reading {
                            model::Reading::Available { profile, .. }
                            | model::Reading::Pending { profile } => Some(profile.label.as_str()),
                            model::Reading::Unavailable { .. } => None,
                        })
                        .unwrap_or(a.as_str());
                    let name_b = visible
                        .iter()
                        .find(|e| e.owner == *b)
                        .and_then(|e| match &e.reading {
                            model::Reading::Available { profile, .. }
                            | model::Reading::Pending { profile } => Some(profile.label.as_str()),
                            model::Reading::Unavailable { .. } => None,
                        })
                        .unwrap_or(b.as_str());
                    theme::badge(
                        ui,
                        &format!("Pair spotlight · {name_a} ↔ {name_b}"),
                        p.amber,
                    );
                }
            });
        }
        ui.add_space(2.0_f32);
        let arch_by_package = self
            .models_cache
            .as_ref()
            .filter(|m| identities_match(&m.identities, people))
            .map(|m| &m.arch_by_package)
            .unwrap_or(&self.extra_arch);
        let cols = ((avail_w / 410.0_f32).floor() as usize)
            .clamp(1, 3)
            .min(visible.len().max(1));
        let layout_sig = (avail_w.round() as u32, cols, visible.len());
        if self.portrait_layout_sig != layout_sig {
            self.portrait_row_heights.clear();
            self.portrait_layout_sig = layout_sig;
        }
        let row_count = visible.len().div_ceil(cols);
        if self.portrait_row_heights.len() < row_count {
            self.portrait_row_heights.resize(row_count, 0.0_f32);
        }
        for (row_idx, group) in visible.chunks(cols).enumerate() {
            let cached_h = self.portrait_row_heights[row_idx];
            if cached_h > 1.0_f32 {
                let est_rect =
                    egui::Rect::from_min_size(ui.cursor().min, egui::vec2(avail_w, cached_h));
                if !ui.is_rect_visible(est_rect.expand(48.0_f32)) {
                    ui.allocate_exact_size(egui::vec2(avail_w, cached_h), egui::Sense::hover());
                    ui.add_space(8.0_f32);
                    continue;
                }
            }
            let row_resp = ui.allocate_ui_with_layout(
                egui::vec2(avail_w, 0.0_f32),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(avail_w);
                    ui.columns(cols, |columns| {
                        for (entry, column) in group.iter().zip(columns) {
                            column.push_id(&entry.owner, |ui| {
                                let selected = self.epochs.get(&entry.owner).copied();
                                let pair_spotlight = self.spotlight_pair.as_ref().map(|(a, b)| {
                                    if visible.len() > 2 {
                                        entry.owner == *a || entry.owner == *b
                                    } else {
                                        true
                                    }
                                });
                                let hover_highlight = self
                                    .hovered_persona
                                    .as_deref()
                                    .is_some_and(|h| h == entry.owner);
                                let prev_focus = self.focus;
                                let persona_origin = self
                                    .models_cache
                                    .as_ref()
                                    .filter(|m| identities_match(&m.identities, people))
                                    .and_then(|m| m.persona_origin(&entry.owner).cloned())
                                    .or_else(|| {
                                        people
                                            .iter()
                                            .find(|pr| s(&pr["body"], "id") == entry.owner)
                                            .map(|pr| character::parse_persona_origin(&pr["body"]))
                                    });
                                let fallback_label = people
                                    .iter()
                                    .find(|pr| s(&pr["body"], "id") == entry.owner)
                                    .map(|pr| s(&pr["body"], "label").trim())
                                    .filter(|lbl| !lbl.is_empty());
                                let (choice, result, card_hovered) = portrait::show(
                                    ui,
                                    entry,
                                    fallback_label,
                                    color_for(&entry.owner),
                                    contract,
                                    arch_by_package,
                                    &report.inputs,
                                    &mut self.focus,
                                    selected,
                                    report.source.as_ref(),
                                    persona_origin.as_ref(),
                                    pair_spotlight,
                                    hover_highlight,
                                );
                                if self.focus != prev_focus {
                                    ui.ctx().request_repaint();
                                }
                                if card_hovered {
                                    next_hovered_persona = Some(entry.owner.clone());
                                }
                                if choice != selected {
                                    if let Some(epoch) = choice {
                                        self.epochs.insert(entry.owner.clone(), epoch);
                                    } else {
                                        self.epochs.remove(&entry.owner);
                                    }
                                    ui.ctx().request_repaint();
                                }
                                match result {
                                    Some(Action::Retry) => trigger_retry = true,
                                    Some(other) => action = Some(other),
                                    None => {}
                                }
                            });
                        }
                    });
                },
            );
            self.portrait_row_heights[row_idx] = row_resp.response.rect.height();
            ui.add_space(8.0_f32);
        }
        if next_hovered_persona != self.hovered_persona {
            self.hovered_persona = next_hovered_persona;
            ui.ctx().request_repaint();
        }
        if trigger_retry {
            self.loaded = None;
            self.models_cache = None;
            self.extra_arch.clear();
            ui.ctx().request_repaint();
        }
        if any_available {
            ui.small("These are inclinations, not measures of skill or improvement. To compare a situation someone actually encountered, choose Inspect decisions → Use situation in Atlas.");
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_key_rejects_different_workspace_roots_with_matching_identities() {
        let key = Key {
            root: PathBuf::from("/workspace-a"),
            identities: vec!["dig-1".to_owned()],
            inputs: Values::new(),
            decision: None,
        };
        let people = vec![serde_json::json!({"reference": {"digest": "dig-1"}})];
        assert!(key_matches(
            &key,
            Path::new("/workspace-a"),
            &people,
            &Values::new(),
            None
        ));
        assert!(!key_matches(
            &key,
            Path::new("/workspace-b"),
            &people,
            &Values::new(),
            None
        ));
    }
}
