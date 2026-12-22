use super::*;
use ai_personas::{
    neural::{controls, membership, store},
    persona_model::{Appraisal, Evaluation, ModelPackage},
};
use std::{
    collections::HashMap,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

mod humans;
mod outside;
mod role_draft;
pub(super) use role_draft::Draft as RoleDraft;
mod terms;

const PERSONA_PROFILE_PREFIX: &str = "persona-profile:";
const OPEN_EDITIONS_SENTINEL: &str = "board-nav:editions";
const OPEN_INBOX_SENTINEL: &str = "board-nav:inbox";

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutcomeEmblem {
    Complete,
    ClaimedWithFollowThrough,
    Blocked,
    AttentionGap,
    Withdrawn,
    Active { ratio: Option<(usize, usize)> },
}

#[derive(Clone, Debug)]
struct LinkedDelivery {
    reference: String,
    title: String,
    scope: String,
    owner: String,
    shared_artifacts: usize,
}

struct PreparedLinkedButton {
    reference: String,
    short_title: String,
    tip: String,
    claimed_complete: bool,
}

struct PreparedOutcome {
    report_index: usize,
    reference: String,
    status: &'static str,
    status_color: Option<Color32>,
    emblem: OutcomeEmblem,
    is_blocked: bool,
    is_partial: bool,
    is_unowned: bool,
    is_withdrawn: bool,
    headline_excerpt: String,
    arc_tip: String,
    owner: String,
    owner_name: String,
    original_author: String,
    original_author_name: String,
    pending_offers: Vec<(String, String)>,
    artifacts_count: usize,
    artifacts_tip: Option<String>,
    dependencies_count: usize,
    dependencies_label: String,
    dependencies_tip: Option<String>,
    remaining_count: usize,
    remaining_tip: Option<String>,
    assumptions_count: usize,
    assumptions_tip: Option<String>,
    linked_buttons: Vec<PreparedLinkedButton>,
    linked_extra_count: usize,
    linked_extra_tip: Option<String>,
    acceptance_proof: Option<String>,
    scope_label: String,
}

struct PreparedDissolution {
    handle: String,
    eyebrow: String,
    heading: String,
    summary: String,
}

struct PreparedDepartureMeta {
    handle: String,
    who: String,
    who_name: String,
    heading: String,
    can_reinvite: bool,
}

struct PreparedOffer {
    from: String,
    from_name: String,
    to: String,
    to_name: String,
    state_label: String,
    scope_changed: bool,
    reference: String,
}

struct PreparedEffect {
    actor: String,
    actor_name: String,
    tool: String,
    state_label: String,
    dispatched: bool,
    record_ref: Option<String>,
    invocation: String,
}

struct PreparedActivityRow {
    who: String,
    who_name: String,
    state_label: String,
    record_ref: Option<String>,
    invocation: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct MemberDisposition {
    pub owns_claimed_complete: usize,
    pub owns_active: usize,
    pub handed_off: bool,
}

#[derive(Clone, Debug)]
pub(super) struct MemberControl {
    pub scope: String,
    pub state: String,
    pub reason: String,
    pub record: Option<String>,
}

impl MemberControl {
    pub(super) fn scope_label(&self) -> &'static str {
        if self.scope == "global" {
            "Global hold"
        } else if self.scope == "admission" {
            "Admission hold"
        } else if self.scope.starts_with("work:") {
            "Activity hold"
        } else if self.scope.starts_with("persona:") {
            "Persona hold"
        } else {
            "Scheduling hold"
        }
    }
}

fn parse_control_hold(ctrl: Value) -> Option<MemberControl> {
    let state = s(&ctrl, "state");
    if state.is_empty() || state == "running" {
        return None;
    }
    Some(MemberControl {
        scope: s(&ctrl, "scope").to_owned(),
        state: state.to_owned(),
        reason: s(&ctrl, "reason").trim().to_owned(),
        record: ctrl["record"].as_str().map(str::to_owned),
    })
}

struct PreparedBoard {
    member_labels: HashMap<String, String>,
    asset_names: HashMap<String, String>,
    member_controls: BTreeMap<String, MemberControl>,
    member_dispositions: HashMap<String, MemberDisposition>,
    cohort_colors: BTreeMap<String, Color32>,
    undisturbed_neighbors: Vec<(String, String)>,
    accepted_personas: usize,
    active_personas: usize,
    paused_personas: usize,
    waiting_personas: usize,
    stopped_personas: usize,
    volunteers_available: usize,
    volunteer_candidates: Vec<(String, String, bool)>,
    ended: bool,
    quiescent_awaiting_review: bool,
    phase_label: String,
    phase_color: Option<Color32>,
    brief_requester: String,
    requester_is_persona: bool,
    requester_display: String,
    outside_open: usize,
    outside_in_progress: usize,
    blocked_count: usize,
    lanes: [Vec<usize>; 3],
    withdrawn: Vec<usize>,
    outcomes: Vec<PreparedOutcome>,
    dissolutions: Vec<PreparedDissolution>,
    departure_meta: Vec<PreparedDepartureMeta>,
    offers: Vec<PreparedOffer>,
    unsettled_effects: Vec<PreparedEffect>,
    unsettled_inference: Vec<PreparedActivityRow>,
    open_jobs: Vec<PreparedActivityRow>,
}

impl PreparedBoard {
    fn person<'a>(&'a self, actor: &'a str) -> &'a str {
        self.member_labels
            .get(actor)
            .map(String::as_str)
            .unwrap_or(actor)
    }

    fn color(&self, actor: &str) -> Color32 {
        cohort_color(&self.cohort_colors, actor)
    }
}

type RefreshPayload = (
    Value,
    PreparedBoard,
    BTreeMap<String, design::PersonaSigilSpec>,
    BTreeMap<String, Vec<LinkedDelivery>>,
    usize,
    usize,
    usize,
);

fn load_persona_sigils(
    db: &rusqlite::Connection,
    work: &str,
    personas: &[store::Record],
) -> BTreeMap<String, design::PersonaSigilSpec> {
    let mut sigils = BTreeMap::new();
    let contract = super::radar::standard_contract();
    let parts = store::list(db, "participation").unwrap_or_default();
    let mut work_parts: HashMap<&str, &store::Record> = HashMap::new();
    for part in &parts {
        if part.body["work"] == work {
            if let Some(pid) = part.body["persona"].as_str().filter(|s| !s.is_empty()) {
                work_parts.entry(pid).or_insert(part);
            }
        }
    }
    for record in personas {
        let Some(id) = record.body["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut spec = design::PersonaSigilSpec::seeded(id);
        spec.epoch = record.body["epoch"].as_u64().unwrap_or(0);
        if let Some(digest) = record.body["model"].as_str() {
            if let Ok(model) = store::object::<ModelPackage>(db, digest) {
                if let Ok(base_eval) = model.evaluate(contract, &Appraisal::default()) {
                    spec.baseline = super::radar::eval_axes(&base_eval);
                    spec.inclinations = spec.baseline;
                }
            }
        }
        if let Some(part) = work_parts.get(id) {
            if let Some(digest) = part.body["last_evaluation"]
                .as_str()
                .and_then(|r| r.strip_prefix("object:"))
            {
                if let Ok(live_eval) = store::object::<Evaluation>(db, digest) {
                    if let Some(axes) = super::radar::eval_axes(&live_eval) {
                        spec.inclinations = Some(axes);
                        let has_features = live_eval
                            .appraisal
                            .features
                            .values()
                            .any(|f| f.value.is_some());
                        spec.contextual = has_features;
                        if has_features {
                            spec.vad = super::radar::eval_vad(&live_eval);
                        }
                    }
                }
            }
        }
        sigils.insert(id.to_owned(), spec);
    }
    sigils
}

fn asset_stem(reference: &str) -> &str {
    reference
        .rsplit_once('@')
        .map_or(reference, |(stem, _)| stem)
}

fn asset_basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

fn resolve_asset_name<'a>(
    asset_names: &'a HashMap<String, String>,
    item: &str,
) -> Option<&'a str> {
    if let Some(name) = asset_names.get(item) {
        return Some(name.as_str());
    }
    let stem = asset_stem(item);
    if let Some(name) = asset_names.get(stem) {
        return Some(name.as_str());
    }
    if let Some(bare) = item.strip_prefix("asset:") {
        if let Some(name) = asset_names.get(bare) {
            return Some(name.as_str());
        }
    }
    if let Some(bare_stem) = stem.strip_prefix("asset:") {
        if let Some(name) = asset_names.get(bare_stem) {
            return Some(name.as_str());
        }
    }
    None
}

fn build_linked_deliveries(
    report: &Value,
    deliveries: &[store::Record],
) -> BTreeMap<String, Vec<LinkedDelivery>> {
    let mut linked = BTreeMap::new();
    if deliveries.is_empty() {
        return linked;
    }
    struct DeliveryIndex<'a> {
        d_ref: String,
        assets: Vec<&'a str>,
        evidence: Vec<&'a str>,
        title: &'a str,
        scope: &'a str,
        owner: &'a str,
    }
    let indexed: Vec<DeliveryIndex<'_>> = deliveries
        .iter()
        .map(|delivery| DeliveryIndex {
            d_ref: delivery.reference.handle(),
            assets: items(&delivery.body, "artifacts")
                .iter()
                .filter_map(Value::as_str)
                .collect(),
            evidence: items(&delivery.body, "evidence")
                .iter()
                .filter_map(Value::as_str)
                .collect(),
            title: s(&delivery.body, "title"),
            scope: s(&delivery.body, "scope"),
            owner: s(&delivery.body, "owner"),
        })
        .collect();
    for outcome in items(report, "outcomes") {
        let o_ref = handle(outcome);
        let o_stem_prefix = format!("{}@", asset_stem(&o_ref));
        let o_body = &outcome["body"];
        let o_assets: BTreeSet<&str> = items(o_body, "artifacts")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let o_stems: BTreeSet<&str> = o_assets.iter().map(|r| asset_stem(r)).collect();
        let o_evidence: BTreeSet<&str> = items(o_body, "evidence")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let mut hits = Vec::new();
        for delivery in &indexed {
            let exact_shared = delivery
                .assets
                .iter()
                .filter(|a| o_assets.contains(*a))
                .count();
            let stem_shared = if exact_shared > 0 || o_stems.is_empty() {
                0
            } else {
                delivery
                    .assets
                    .iter()
                    .filter(|a| o_stems.contains(asset_stem(a)))
                    .count()
            };
            let direct_cite = o_evidence.contains(delivery.d_ref.as_str())
                || delivery
                    .evidence
                    .iter()
                    .any(|ev| *ev == o_ref || ev.starts_with(&o_stem_prefix));
            let shared = if exact_shared > 0 {
                exact_shared
            } else {
                stem_shared
            };
            if shared > 0 || direct_cite {
                hits.push(LinkedDelivery {
                    reference: delivery.d_ref.clone(),
                    title: delivery.title.to_owned(),
                    scope: delivery.scope.to_owned(),
                    owner: delivery.owner.to_owned(),
                    shared_artifacts: shared,
                });
            }
        }
        if !hits.is_empty() {
            hits.sort_by(|a, b| {
                (b.scope == "claimed_complete")
                    .cmp(&(a.scope == "claimed_complete"))
                    .then_with(|| b.shared_artifacts.cmp(&a.shared_artifacts))
                    .then_with(|| b.reference.cmp(&a.reference))
            });
            linked.insert(o_ref, hits);
        }
    }
    linked
}

fn prepare_board(
    report: &Value,
    linked_deliveries: &BTreeMap<String, Vec<LinkedDelivery>>,
    member_controls: BTreeMap<String, MemberControl>,
    cohort_colors: BTreeMap<String, Color32>,
    undisturbed_neighbors: Vec<(String, String)>,
    all_deliveries_accepted: bool,
    asset_names: HashMap<String, String>,
) -> PreparedBoard {
    let members = items(report, "members");
    let mut member_labels: HashMap<String, String> = HashMap::with_capacity(members.len());
    let mut accepted_personas = 0usize;
    let mut active_personas = 0usize;
    let mut paused_personas = 0usize;
    let mut waiting_personas = 0usize;
    let mut stopped_personas = 0usize;
    let mut accepted_candidates = Vec::new();
    let mut invited_candidates = Vec::new();
    for m in members {
        let Some(actor) = m["actor"].as_str() else {
            continue;
        };
        if !member_labels.contains_key(actor) {
            let label = m["label"].as_str().unwrap_or(actor);
            member_labels.insert(actor.to_owned(), label.to_owned());
        }
        let label = member_labels
            .get(actor)
            .map(String::as_str)
            .unwrap_or(actor);
        match s(m, "state") {
            "accepted" => {
                accepted_personas += 1;
                if matches!(s(&m["continuation"], "kind"), "stop" | "stopped") {
                    stopped_personas += 1;
                } else if member_controls.contains_key(actor) {
                    paused_personas += 1;
                } else if m["pending_resume"].is_object() {
                    waiting_personas += 1;
                } else {
                    match s(&m["continuation"], "kind") {
                        "wait" => waiting_personas += 1,
                        _ => active_personas += 1,
                    }
                }
                accepted_candidates.push((actor.to_owned(), label.to_owned(), false));
            }
            "invited" => {
                invited_candidates.push((actor.to_owned(), label.to_owned(), true));
            }
            _ => {}
        }
    }
    let volunteers_available = accepted_candidates.len() + invited_candidates.len();
    let mut volunteer_candidates = accepted_candidates;
    volunteer_candidates.extend(invited_candidates);

    let lookup_name = |actor: &str| -> String {
        member_labels
            .get(actor)
            .cloned()
            .unwrap_or_else(|| actor.to_owned())
    };

    let ended = report["phase"] == "dissolved";
    let brief_requester = s(report, "brief_requester").to_owned();
    let requester_is_persona = member_labels.contains_key(&brief_requester);
    let requester_display = if requester_is_persona {
        lookup_name(&brief_requester)
    } else {
        brief_requester.clone()
    };

    let mut outside_open = 0usize;
    let mut outside_in_progress = 0usize;
    for st in items(report, "outside_steps") {
        match s(st, "state") {
            "open" => outside_open += 1,
            "in_progress" => outside_in_progress += 1,
            _ => {}
        }
    }

    let raw_offers = items(report, "offers");
    let mut prepared_offers = Vec::with_capacity(raw_offers.len());
    let mut pending_offers_by_outcome: HashMap<&str, Vec<(String, String)>> = HashMap::new();
    let mut handed_off_actors: BTreeSet<String> = BTreeSet::new();
    for offer in raw_offers {
        let from = s(offer, "from");
        let to = s(offer, "to");
        let from_name = lookup_name(from);
        let to_name = lookup_name(to);
        let state = s(offer, "state");
        if state == "accepted" && !from.is_empty() {
            handed_off_actors.insert(from.to_owned());
        }
        if !matches!(state, "accepted" | "declined" | "withdrawn") {
            if let Some(outcome_ref) = offer["outcome"].as_str() {
                pending_offers_by_outcome
                    .entry(outcome_ref)
                    .or_default()
                    .push((to.to_owned(), to_name.clone()));
            }
        }
        prepared_offers.push(PreparedOffer {
            from: from.to_owned(),
            from_name,
            to: to.to_owned(),
            to_name,
            state_label: title(state),
            scope_changed: offer["basis_current"] == false,
            reference: s(offer, "reference").to_owned(),
        });
    }

    let raw_outcomes = items(report, "outcomes");
    let mut lanes: [Vec<usize>; 3] = Default::default();
    let mut withdrawn = Vec::new();
    let mut outcomes = Vec::with_capacity(raw_outcomes.len());
    let mut blocked_count = 0usize;
    let mut member_dispositions: HashMap<String, MemberDisposition> = HashMap::new();

    for (report_index, record) in raw_outcomes.iter().enumerate() {
        let reference = handle(record);
        let body = &record["body"];
        let ownership = &report["ownership"][&reference];
        let own_state = s(ownership, "state");
        let body_state = s(body, "state");
        let is_withdrawn = own_state == "withdrawn" || body_state == "withdrawn";
        if !is_withdrawn && own_state != "claimed_complete" && body_state == "blocked" {
            blocked_count += 1;
        }
        let lane_idx = if is_withdrawn {
            None
        } else {
            Some(match own_state {
                "claimed_complete" => 2,
                "ready_owner" | "waiting_owner" => 1,
                _ => 0,
            })
        };
        let (status, status_color) = if is_withdrawn {
            ("Withdrawn", None)
        } else {
            match own_state {
                "unowned" => ("Unowned", Some(theme::ACCENT)),
                "follow_through_gap" => ("Owner unavailable", Some(theme::ACCENT)),
                "waiting_owner" => ("Waiting", Some(TEAL)),
                "ready_owner" => ("Ready", Some(theme::GREEN)),
                "claimed_complete" => ("Claimed complete", Some(PURPLE)),
                _ => ("Status unavailable", None),
            }
        };
        let linked = linked_deliveries
            .get(&reference)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let artifacts = items(body, "artifacts");
        let dependencies = items(body, "dependencies");
        let remaining = items(body, "remaining");
        let assumptions = items(body, "assumptions");

        let in_complete_lane = own_state == "claimed_complete";
        let claimed_complete = in_complete_lane || body_state == "claimed_complete";
        let is_truly_complete = !is_withdrawn && in_complete_lane && remaining.is_empty();
        let is_claimed_with_open_work =
            !is_withdrawn && claimed_complete && (!in_complete_lane || !remaining.is_empty());
        let is_blocked =
            !is_withdrawn && !is_truly_complete && !is_claimed_with_open_work && body_state == "blocked";
        let is_gap = !is_withdrawn
            && !is_truly_complete
            && !is_claimed_with_open_work
            && matches!(own_state, "unowned" | "follow_through_gap");
        let is_partial =
            !is_withdrawn && !is_truly_complete && !is_claimed_with_open_work && body_state == "partial";
        let is_unowned = !is_withdrawn && own_state == "unowned";
        let emblem = classify_outcome_emblem(
            is_withdrawn,
            is_truly_complete,
            is_claimed_with_open_work,
            is_blocked,
            is_gap,
            artifacts.len() + linked.len(),
            remaining.len(),
        );

        let description = s(body, "description");
        let headline = description
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("");
        let headline_excerpt = headline.split_whitespace().collect::<Vec<_>>().join(" ");

        let arc_tip = if is_withdrawn {
            format!(
                "Withdrawn\n{} · {}",
                counted(artifacts.len() as u64, "artifact", "artifacts"),
                counted(
                    linked.len() as u64,
                    "linked delivery",
                    "linked deliveries",
                ),
            )
        } else if is_claimed_with_open_work {
            format!(
                "Claimed complete · open follow-through\n{} · {} · {}",
                counted(artifacts.len() as u64, "artifact", "artifacts"),
                counted(
                    linked.len() as u64,
                    "linked delivery",
                    "linked deliveries",
                ),
                if remaining.is_empty() {
                    "Follow-through still open".to_owned()
                } else {
                    counted(remaining.len() as u64, "duty left", "duties left")
                },
            )
        } else {
            let ratio_note = match emblem {
                OutcomeEmblem::Active {
                    ratio: Some((done, total)),
                } => format!(" · {done}/{total} items"),
                _ => String::new(),
            };
            format!(
                "{status}{}{ratio_note}\n{} · {} · {} · {}",
                if !body_state.is_empty() {
                    format!(" · {}", title(body_state))
                } else {
                    String::new()
                },
                counted(artifacts.len() as u64, "artifact", "artifacts"),
                counted(
                    linked.len() as u64,
                    "linked delivery",
                    "linked deliveries",
                ),
                counted(dependencies.len() as u64, "dependency", "dependencies"),
                counted(remaining.len() as u64, "duty left", "duties left"),
            )
        };

        let owner = s(body, "owner").to_owned();
        let owner_name = if owner.is_empty() {
            String::new()
        } else {
            lookup_name(&owner)
        };
        let original_author = s(ownership, "original_author").to_owned();
        let original_author_name = if !original_author.is_empty() && original_author != owner {
            lookup_name(&original_author)
        } else {
            String::new()
        };
        if !is_withdrawn {
            if !owner.is_empty() {
                let disp = member_dispositions.entry(owner.clone()).or_default();
                if own_state == "claimed_complete" {
                    disp.owns_claimed_complete += 1;
                } else {
                    disp.owns_active += 1;
                }
            }
            if !original_author.is_empty() && !owner.is_empty() && original_author != owner {
                handed_off_actors.insert(original_author.clone());
            }
        }

        let pending_offers = pending_offers_by_outcome
            .remove(reference.as_str())
            .unwrap_or_default();

        let artifacts_tip = if artifacts.is_empty() {
            None
        } else {
            let tip = artifacts
                .iter()
                .filter_map(Value::as_str)
                .map(|item| match resolve_asset_name(&asset_names, item) {
                    Some(name) => format!("{name} ({item})"),
                    None => item.to_owned(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!tip.is_empty()).then_some(tip)
        };

        let dependencies_label = if dependencies.is_empty() {
            String::new()
        } else if is_blocked {
            counted(dependencies.len() as u64, "blocker", "blockers")
        } else {
            counted(dependencies.len() as u64, "dependency", "dependencies")
        };
        let dependencies_tip = if dependencies.is_empty() {
            None
        } else {
            let tip = dependencies
                .iter()
                .filter_map(Value::as_str)
                .map(|d| format!("• {}", excerpt(d, 100)))
                .collect::<Vec<_>>()
                .join("\n");
            (!tip.is_empty()).then_some(tip)
        };

        let remaining_tip = if remaining.is_empty() || is_withdrawn {
            None
        } else {
            let tip = remaining
                .iter()
                .filter_map(Value::as_str)
                .map(|r| format!("• {}", excerpt(r, 100)))
                .collect::<Vec<_>>()
                .join("\n");
            (!tip.is_empty()).then_some(tip)
        };
        let assumptions_tip = if assumptions.is_empty() {
            None
        } else {
            let tip = assumptions
                .iter()
                .filter_map(Value::as_str)
                .map(|a| format!("• [unverified] {}", excerpt(a, 100)))
                .collect::<Vec<_>>()
                .join("\n");
            (!tip.is_empty()).then_some(tip)
        };

        let linked_buttons = linked
            .iter()
            .take(2)
            .map(|deliv| {
                let short_title = if deliv.title.is_empty() {
                    "Package: Linked delivery".to_owned()
                } else {
                    format!("Package: {}", excerpt(&deliv.title, 34))
                };
                let scope_text = match deliv.scope.as_str() {
                    "claimed_complete" => "Claimed complete",
                    "partial" => "Partial delivery",
                    other if !other.is_empty() => other,
                    _ => "Delivery",
                };
                let d_owner_name = lookup_name(&deliv.owner);
                let tip = format!(
                    "{}\n{} · {} · {}\n{}",
                    deliv.title,
                    scope_text,
                    d_owner_name,
                    counted(
                        deliv.shared_artifacts as u64,
                        "shared artifact",
                        "shared artifacts",
                    ),
                    deliv.reference,
                );
                PreparedLinkedButton {
                    reference: deliv.reference.clone(),
                    short_title,
                    tip,
                    claimed_complete: deliv.scope == "claimed_complete",
                }
            })
            .collect();

        let (linked_extra_count, linked_extra_tip) = if linked.len() > 2 {
            let tip = linked
                .iter()
                .map(|d| format!("• {} ({})", d.title, d.reference))
                .collect::<Vec<_>>()
                .join("\n");
            (linked.len() - 2, Some(tip))
        } else {
            (0, None)
        };

        let acceptance_proof = ownership["accepted_responsibility"]
            .as_str()
            .or_else(|| ownership["accepted_handoff"].as_str())
            .map(str::to_owned);

        let mut scope_parts: Vec<String> = Vec::new();
        match remaining.len() {
            0 => scope_parts.push("Full scope".to_owned()),
            1 => scope_parts.push("Scope · 1 duty left".to_owned()),
            n => scope_parts.push(format!("Scope · {n} duties left")),
        }
        if !assumptions.is_empty() {
            scope_parts.push(format!(
                "{} [unverified]",
                counted(assumptions.len() as u64, "assumption", "assumptions")
            ));
        }
        let scope_label = scope_parts.join(" · ");

        let prepared_idx = outcomes.len();
        outcomes.push(PreparedOutcome {
            report_index,
            reference,
            status,
            status_color,
            emblem,
            is_blocked,
            is_partial,
            is_unowned,
            is_withdrawn,
            headline_excerpt,
            arc_tip,
            owner,
            owner_name,
            original_author,
            original_author_name,
            pending_offers,
            artifacts_count: artifacts.len(),
            artifacts_tip,
            dependencies_count: dependencies.len(),
            dependencies_label,
            dependencies_tip,
            remaining_count: remaining.len(),
            remaining_tip,
            assumptions_count: assumptions.len(),
            assumptions_tip,
            linked_buttons,
            linked_extra_count,
            linked_extra_tip,
            acceptance_proof,
            scope_label,
        });
        if let Some(idx) = lane_idx {
            lanes[idx].push(prepared_idx);
        } else {
            withdrawn.push(prepared_idx);
        }
    }

    for actor in handed_off_actors {
        member_dispositions.entry(actor).or_default().handed_off = true;
    }

    let dissolutions = items(report, "dissolutions")
        .iter()
        .map(|closure| {
            let body = &closure["body"];
            let edition = s(body, "brief").rsplit_once('@').map_or("?", |(_, n)| n);
            PreparedDissolution {
                handle: handle(closure),
                eyebrow: format!("Activity record  /  Closure at brief {edition}"),
                heading: format!("Activity ended by {}", s(body, "operator")),
                summary: format!(
                    "At closure · Unfinished outcomes {} · Effects observed {} · Open jobs {} · Outstanding calls {}",
                    items(body, "unfinished_outcomes").len(),
                    items(body, "effect_observations").len(),
                    items(body, "open_jobs_observed").len(),
                    items(body, "inference_observations").len()
                ),
            }
        })
        .collect();

    let departure_meta = items(report, "departures")
        .iter()
        .map(|departure| {
            let dep_handle = handle(departure);
            let who = s(&departure["body"], "actor");
            let who_name = lookup_name(who);
            let heading = format!("{who_name} left the activity");
            let can_reinvite = !ended
                && members
                    .iter()
                    .any(|m| m["actor"] == who && m["departure"] == dep_handle);
            PreparedDepartureMeta {
                handle: dep_handle,
                who: who.to_owned(),
                who_name,
                heading,
                can_reinvite,
            }
        })
        .collect();

    let unsettled_effects: Vec<PreparedEffect> = items(report, "unsettled_effects")
        .iter()
        .map(|effect| {
            let actor = s(effect, "actor");
            let actor_name = lookup_name(actor);
            let st = s(effect, "state");
            PreparedEffect {
                actor: actor.to_owned(),
                actor_name,
                tool: s(effect, "tool").to_owned(),
                state_label: if st.is_empty() {
                    String::new()
                } else {
                    title(st)
                },
                dispatched: st == "dispatched",
                record_ref: effect["result"]
                    .as_str()
                    .or_else(|| effect["request"].as_str())
                    .or_else(|| effect["reference"].as_str())
                    .map(str::to_owned),
                invocation: s(effect, "invocation").to_owned(),
            }
        })
        .collect();

    let prepare_activity_rows = |field: &str| -> Vec<PreparedActivityRow> {
        items(report, field)
            .iter()
            .map(|row| {
                let who = row["actor"]
                    .as_str()
                    .or_else(|| row["owner"].as_str())
                    .unwrap_or("");
                let who_name = lookup_name(who);
                let st = s(row, "state");
                PreparedActivityRow {
                    who: who.to_owned(),
                    who_name,
                    state_label: if st.is_empty() {
                        String::new()
                    } else {
                        title(st)
                    },
                    record_ref: row["reference"]
                        .as_str()
                        .or_else(|| row["receipt"].as_str())
                        .map(str::to_owned),
                    invocation: s(row, "invocation").to_owned(),
                }
            })
            .collect()
    };
    let unsettled_inference = prepare_activity_rows("unsettled_inference");
    let open_jobs = prepare_activity_rows("open_jobs");

    let is_open = !ended && s(report, "phase") == "open";
    let is_quiescent = is_open
        && active_personas == 0
        && !lanes[2].is_empty()
        && unsettled_effects.is_empty()
        && unsettled_inference.is_empty()
        && open_jobs.is_empty();
    let quiescent_awaiting_review = is_quiescent && !all_deliveries_accepted;
    let (phase_label, phase_color) = if quiescent_awaiting_review {
        ("Quiescent · Awaiting human review".to_owned(), None)
    } else if is_quiescent && all_deliveries_accepted {
        ("Quiescent · Accepted".to_owned(), Some(TEAL))
    } else {
        match s(report, "phase") {
            "dissolved" => ("Activity ended".to_owned(), Some(theme::ACCENT)),
            "open" => ("Open".to_owned(), Some(theme::GREEN)),
            "" => ("Active".to_owned(), Some(TEAL)),
            other => (title(other), None),
        }
    };

    PreparedBoard {
        member_labels,
        asset_names,
        member_controls,
        member_dispositions,
        cohort_colors,
        undisturbed_neighbors,
        accepted_personas,
        active_personas,
        paused_personas,
        waiting_personas,
        stopped_personas,
        volunteers_available,
        volunteer_candidates,
        ended,
        quiescent_awaiting_review,
        phase_label,
        phase_color,
        brief_requester,
        requester_is_persona,
        requester_display,
        outside_open,
        outside_in_progress,
        blocked_count,
        lanes,
        withdrawn,
        outcomes,
        dissolutions,
        departure_meta,
        offers: prepared_offers,
        unsettled_effects,
        unsettled_inference,
        open_jobs,
    }
}

pub(super) fn cohort_color(cohort_colors: &BTreeMap<String, Color32>, actor: &str) -> Color32 {
    cohort_colors
        .get(actor)
        .copied()
        .unwrap_or_else(|| persona_color(actor))
}

pub(super) fn paint_member_sigil(
    ui: &Ui,
    rect: egui::Rect,
    actor: &str,
    label: &str,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
    cohort_colors: &BTreeMap<String, Color32>,
) {
    let hue = cohort_color(cohort_colors, actor);
    if let Some(spec) = sigils.get(actor) {
        design::persona_sigil(ui, rect, label, hue, spec);
    } else {
        let seeded = design::PersonaSigilSpec::seeded(actor);
        design::persona_sigil(ui, rect, label, hue, &seeded);
    }
}

/// Circular brass-bezel Human Operator Crest using `Icon::People`, contrasting
/// unmistakably against the squircle AI Persona Optical Astrolabe crystals.
pub(super) fn paint_human_crest(ui: &Ui, rect: egui::Rect, accent: Color32, active: bool) {
    let size = rect.width().min(rect.height());
    if !(size.is_finite() && size > 1.0_f32) {
        return;
    }
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let ink = p.ink(accent);
    let center = rect.center();
    let r = size * 0.5_f32;
    let painter = ui.painter();
    let fill = widgets::dual_wash(p, dark, accent);
    painter.circle_filled(center, r, fill);
    let ring_alpha = if active { 0.72_f32 } else { 0.44_f32 };
    painter.circle_stroke(
        center,
        (r - 0.5_f32).max(1.0_f32),
        Stroke::new(1.05_f32, ink.gamma_multiply(ring_alpha)),
    );
    if size >= 22.0_f32 {
        painter.circle_stroke(
            center,
            (r - 2.3_f32).max(1.0_f32),
            Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.85_f32)),
        );
    }
    theme::paint_icon(painter, rect.shrink(size * 0.23_f32), Icon::People, ink);
}

pub(super) fn scoped_markdown(ui: &mut Ui, text: &str, body_size: f32) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(body_size));
        ui.style_mut().text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace((body_size - 1.0_f32).max(11.0_f32)),
        );
        document::message_markdown(ui, text);
    });
}

fn classify_outcome_emblem(
    is_withdrawn: bool,
    is_truly_complete: bool,
    is_claimed_with_open_work: bool,
    is_blocked: bool,
    is_gap: bool,
    produced: usize,
    remaining: usize,
) -> OutcomeEmblem {
    if is_withdrawn {
        OutcomeEmblem::Withdrawn
    } else if is_truly_complete {
        OutcomeEmblem::Complete
    } else if is_claimed_with_open_work {
        OutcomeEmblem::ClaimedWithFollowThrough
    } else if is_blocked {
        OutcomeEmblem::Blocked
    } else if is_gap {
        OutcomeEmblem::AttentionGap
    } else {
        // Real duty/deliverable ratio ONLY when concrete sub-items exist (zero fabricated constants).
        let ratio = if produced > 0 && remaining > 0 {
            Some((produced, produced + remaining))
        } else {
            None
        };
        OutcomeEmblem::Active { ratio }
    }
}

fn paint_arc_segment(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    start_angle: f32,
    sweep: f32,
    stroke: Stroke,
) {
    let steps = ((sweep.abs() / std::f32::consts::TAU * 28.0_f32).ceil() as usize).clamp(4, 28);
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let a = start_angle + sweep * (i as f32 / steps as f32);
        pts.push(center + egui::vec2(a.cos() * radius, a.sin() * radius));
    }
    painter.add(egui::Shape::line(pts, stroke));
}

fn paint_outcome_emblem(
    painter: &egui::Painter,
    rect: egui::Rect,
    emblem: OutcomeEmblem,
    accent: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let size = rect.width().min(rect.height());
    if !(size.is_finite() && size > 6.0_f32) {
        return;
    }
    let center = rect.center();
    let radius = size * 0.5_f32;
    let ring_r = (radius - 2.2_f32).max(2.0_f32);
    let track_col = if dark {
        p.border.gamma_multiply(0.85_f32)
    } else {
        p.hairline.lerp_to_gamma(p.border, 0.65_f32)
    };

    match emblem {
        OutcomeEmblem::Complete => {
            // Persona-declared claimed_complete: hollow double ring (NEVER solid verified green ✓;
            // reserve solid green ✓ strictly for human-accepted deliveries).
            let ink = p.ink(accent);
            painter.circle_stroke(center, ring_r, Stroke::new(1.8_f32, ink));
            painter.circle_stroke(
                center,
                (ring_r * 0.48_f32).max(2.0_f32),
                Stroke::new(1.5_f32, ink.gamma_multiply(0.85_f32)),
            );
        }
        OutcomeEmblem::ClaimedWithFollowThrough => {
            // Amber split warning ring + `!` (NEVER a full 360° circle or ✓ checkmark).
            let amber = p.ink(p.amber);
            painter.circle_filled(center, radius, p.wash(p.amber));
            let split_stroke = Stroke::new(2.1_f32, amber);
            // Left and right open arcs split cleanly at top & bottom.
            paint_arc_segment(
                painter,
                center,
                ring_r,
                -std::f32::consts::FRAC_PI_2 + 0.34_f32,
                std::f32::consts::PI - 0.68_f32,
                split_stroke,
            );
            paint_arc_segment(
                painter,
                center,
                ring_r,
                std::f32::consts::FRAC_PI_2 + 0.34_f32,
                std::f32::consts::PI - 0.68_f32,
                split_stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(0.0_f32, -4.1_f32),
                    center + egui::vec2(0.0_f32, 0.8_f32),
                ],
                Stroke::new(1.85_f32, amber),
            );
            painter.circle_filled(center + egui::vec2(0.0_f32, 3.6_f32), 1.15_f32, amber);
        }
        OutcomeEmblem::Blocked => {
            let ink = p.ink(theme::ACCENT);
            painter.circle_filled(center, radius, p.plinth);
            painter.circle_stroke(center, ring_r, Stroke::new(1.9_f32, ink));
            painter.line_segment(
                [
                    center + egui::vec2(-3.6_f32, 0.0_f32),
                    center + egui::vec2(3.6_f32, 0.0_f32),
                ],
                Stroke::new(1.8_f32, ink),
            );
        }
        OutcomeEmblem::AttentionGap => {
            let ink = p.ink(accent);
            painter.circle_filled(center, radius, p.plinth);
            let dashes = 8usize;
            let step = std::f32::consts::TAU / dashes as f32;
            let span = step * 0.55_f32;
            let dash_stroke = Stroke::new(1.8_f32, ink);
            for i in 0..dashes {
                let a0 = -std::f32::consts::FRAC_PI_2 + i as f32 * step;
                paint_arc_segment(painter, center, ring_r, a0, span, dash_stroke);
            }
            painter.circle_stroke(center, 2.5_f32, Stroke::new(1.3_f32, ink));
        }
        OutcomeEmblem::Withdrawn => {
            let muted = p.muted.gamma_multiply(0.75_f32);
            painter.circle_filled(center, radius, p.plinth);
            painter.circle_stroke(center, ring_r, Stroke::new(1.2_f32, track_col));
            painter.line_segment(
                [
                    center + egui::vec2(-3.2_f32, 3.2_f32),
                    center + egui::vec2(3.2_f32, -3.2_f32),
                ],
                Stroke::new(1.3_f32, muted),
            );
        }
        OutcomeEmblem::Active { ratio } => {
            let ink = p.ink(accent);
            painter.circle_filled(center, radius, p.plinth);
            if let Some((done, total)) = ratio {
                let frac = (done as f32 / total.max(1) as f32).clamp(0.05_f32, 0.95_f32);
                painter.circle_stroke(center, ring_r, Stroke::new(1.8_f32, track_col));
                paint_arc_segment(
                    painter,
                    center,
                    ring_r,
                    -std::f32::consts::FRAC_PI_2,
                    std::f32::consts::TAU * frac,
                    Stroke::new(2.0_f32, ink),
                );
                if done < 10 && total < 10 {
                    let ratio_galley = painter.layout_no_wrap(
                        format!("{done}/{total}"),
                        FontId::monospace(7.5_f32),
                        ink,
                    );
                    let rsz = ratio_galley.size();
                    painter.galley(
                        egui::pos2(center.x - rsz.x * 0.5_f32, center.y - rsz.y * 0.5_f32),
                        ratio_galley,
                        ink,
                    );
                } else {
                    painter.circle_filled(center, 2.2_f32, ink);
                }
            } else {
                painter.circle_stroke(
                    center,
                    ring_r,
                    Stroke::new(1.75_f32, ink.gamma_multiply(0.85_f32)),
                );
                painter.circle_filled(center, 2.2_f32, ink);
            }
        }
    }
}

pub(super) enum Action {
    SetRole(RoleDraft),
    BriefSource(brief_terms::Link),
    Inspect(String),
    OpenRequest(String),
    SaveOutside { reference: String, source: String, title: String },
    RoleReceipts(String),
    Message { person: String, text: String },
    Invite(String),
    ChangeActivity { reopen: bool, brief: String },
}

enum ReturnFrom {
    Edition(String),
    Record(String),
    Request(String),
    Person(String),
}

#[derive(Default)]
pub(super) struct Board {
    work: String,
    cursor: i64,
    role_drafts: BTreeMap<String, RoleDraft>,
    saving_role: Option<(String, RoleDraft)>,
    terms: Option<terms::Panel>,
    return_from: Option<ReturnFrom>,
    pending: Option<Receiver<Result<RefreshPayload, String>>>,
    report: Option<Value>,
    prepared: Option<PreparedBoard>,
    sigils: BTreeMap<String, design::PersonaSigilSpec>,
    linked_deliveries: BTreeMap<String, Vec<LinkedDelivery>>,
    work_deliveries: usize,
    paused_holds: usize,
    unreviewed_deliveries: usize,
    error: Option<String>,
}

impl App {
    pub(super) fn save_role_draft(&mut self, ctx: &egui::Context, draft: RoleDraft) {
        if self.busy
            || self.responsibilities.saving_role.is_some()
            || draft.operator != self.operator.trim()
            || draft.work != self.work
        {
            return;
        }
        match ai_personas::neural::id("human-role") {
            Ok(request) => {
                let command = draft.command();
                self.responsibilities.saving_role = Some((request.clone(), draft));
                self.notice.clear();
                self.command_with_request(ctx, command, Some(request));
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }
    pub(super) fn open_board_brief_source(&mut self, ctx: &egui::Context, link: brief_terms::Link) {
        let from = match &link {
            brief_terms::Link::Edition(r) => ReturnFrom::Edition(r.clone()),
            brief_terms::Link::File { reference, .. } => ReturnFrom::Record(reference.clone()),
        };
        link.open(self, ctx);
        self.responsibilities.return_from = Some(from);
    }
    pub(super) fn open_board_source(&mut self, ctx: &egui::Context, reference: String) {
        if reference == OPEN_EDITIONS_SENTINEL {
            self.artifact_mode = ArtifactView::Editions;
            self.tool = Some(Tool::Artifacts);
            self.stage.artifacts_sidebar_open = true;
            self.stage.artifacts_sidebar_init = true;
            return;
        }
        if reference == OPEN_INBOX_SENTINEL {
            self.inbox.list();
            self.tool = Some(Tool::Inbox);
            return;
        }
        if let Some(person) = reference.strip_prefix(PERSONA_PROFILE_PREFIX) {
            let person = person.to_owned();
            self.show_person(&person);
            self.responsibilities.return_from = Some(ReturnFrom::Person(person));
            return;
        }
        if reference.starts_with("delivery:") {
            self.open_resource(ctx, reference.clone());
            self.responsibilities.return_from = Some(ReturnFrom::Edition(reference));
            return;
        }
        self.open_resource(ctx, reference.clone());
        self.responsibilities.return_from = Some(ReturnFrom::Record(reference));
    }
    pub(super) fn open_board_request(&mut self, id: String) {
        self.show_human_request(&id);
        self.responsibilities.return_from = Some(ReturnFrom::Request(id));
    }
    pub(super) fn board_return(&mut self, ui: &mut Ui) {
        let board = &mut self.responsibilities;
        let same_page = match &board.return_from {
            Some(ReturnFrom::Edition(r)) => {
                self.tool == Some(Tool::Delivery) && self.layout.delivery == *r
            }
            Some(ReturnFrom::Record(r)) => {
                self.work == board.work
                    && self.tool == Some(Tool::Artifacts)
                    && self.selected_reference == *r
            }
            Some(ReturnFrom::Request(id)) => {
                self.work == board.work
                    && self.tool == Some(Tool::Inbox)
                    && self.inbox.showing(id)
            }
            Some(ReturnFrom::Person(id)) => {
                self.tool == Some(Tool::Profile) && self.persona == *id
            }
            None => return,
        };
        if !same_page {
            board.clear_return();
        } else if ui.link("← Responsibilities").clicked() {
            board.clear_return();
            let work = board.work.clone();
            self.open_task_board(&work);
        }
    }

    pub(super) fn role_returned(&mut self, request: &str, result: Result<Value, String>) {
        let board = &mut self.responsibilities;
        let Some((_, sent)) = board.saving_role.take_if(|(key, _)| key == request) else {
            return;
        };
        let task = if self.work == sent.work {
            String::new()
        } else {
            let title = self
                .home_index
                .activity(&sent.work)
                .map_or(sent.work.as_str(), |a| a.title.as_str());
            format!(" · {}", widgets::short_text(title, 72))
        };
        match result {
            Ok(receipt) => {
                let mut message = if receipt["state"] == "left" {
                    "You left your task role"
                } else {
                    "Your part in the task was saved"
                }
                .to_owned();
                if board.role_drafts.get(&sent.work) == Some(&sent) {
                    board.role_drafts.remove(&sent.work);
                } else if board.role_drafts.contains_key(&sent.work) {
                    message.push_str(". Later edits are still a draft");
                }
                self.notice = format!("{message}{task}");
            }
            Err(e) => self.error = Some(format!("{e}{task} · Draft kept")),
        }
        if board.work == sent.work {
            board.report = None;
            board.prepared = None;
            board.pending = None;
            board.cursor = -1;
        }
        self.busy = false;
        self.last_poll = Instant::now() - Duration::from_secs(3);
    }
}

impl Board {
    pub(super) fn clear_return(&mut self) {
        self.return_from = None;
    }
    fn refresh(&mut self, ctx: &egui::Context, root: &Path, work: &str, cursor: i64) {
        if self.work != work {
            self.terms = None;
            self.report = None;
            self.prepared = None;
            self.sigils.clear();
            self.linked_deliveries.clear();
            self.work_deliveries = 0;
            self.paused_holds = 0;
            self.unreviewed_deliveries = 0;
        }
        self.work = work.to_owned();
        self.cursor = cursor;
        self.error = None;
        let work = work.to_owned();
        let root = root.to_owned();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let result = data::open(&root)
                .and_then(|db| {
                    let mut report = membership::responsibilities(&db, &work)?;
                    // Read the terms, linked deliveries, scoped holds and reviews in one board snapshot.
                    report["brief_terms"] =
                        ai_personas::neural::store::required(&db, "work", &work)?.body;
                    let personas = store::list(&db, "persona").unwrap_or_default();
                    let cohort_colors = crate::desktop::theme::cohort_persona_colors(
                        personas
                            .iter()
                            .filter_map(|rec| rec.body["id"].as_str().filter(|s| !s.is_empty())),
                    );
                    let sigils = load_persona_sigils(&db, &work, &personas);
                    let deliveries = store::in_work(&db, "delivery", &work).unwrap_or_default();
                    let linked = build_linked_deliveries(&report, &deliveries);
                    let mut asset_names: HashMap<String, String> = HashMap::new();
                    for rec in store::in_work(&db, "asset", &work).unwrap_or_default() {
                        let Some(path) = rec.body["path"].as_str().filter(|p| !p.is_empty()) else {
                            continue;
                        };
                        let name = asset_basename(path).to_owned();
                        let full = rec.reference.handle();
                        let prefixed_stem = format!("asset:{}", rec.reference.id);
                        asset_names.insert(full, name.clone());
                        asset_names.entry(prefixed_stem).or_insert_with(|| name.clone());
                        asset_names.entry(rec.reference.id).or_insert(name);
                    }
                    for outcome in items(&report, "outcomes") {
                        for item in items(&outcome["body"], "artifacts")
                            .iter()
                            .chain(items(&outcome["body"], "evidence").iter())
                            .filter_map(Value::as_str)
                        {
                            if !item.starts_with("asset:")
                                || resolve_asset_name(&asset_names, item).is_some()
                            {
                                continue;
                            }
                            let stem = asset_stem(item);
                            let bare_stem = stem.strip_prefix("asset:").unwrap_or(stem);
                            if bare_stem.is_empty() {
                                continue;
                            }
                            if let Ok(path) = db.query_row(
                                "SELECT path FROM asset_index WHERE id=?1",
                                [bare_stem],
                                |r| r.get::<_, String>(0),
                            ) {
                                if !path.is_empty() {
                                    let name = asset_basename(&path).to_owned();
                                    asset_names.insert(item.to_owned(), name.clone());
                                    asset_names
                                        .entry(format!("asset:{bare_stem}"))
                                        .or_insert_with(|| name.clone());
                                    asset_names.entry(bare_stem.to_owned()).or_insert(name);
                                }
                            }
                        }
                    }
                    let global_hold = controls::current(&db, "global")
                        .ok()
                        .flatten()
                        .and_then(parse_control_hold);
                    let admission_hold = controls::current(&db, "admission")
                        .ok()
                        .flatten()
                        .and_then(parse_control_hold);
                    let work_hold = controls::current(&db, &format!("work:{work}"))
                        .ok()
                        .flatten()
                        .and_then(parse_control_hold);
                    let mut paused = usize::from(global_hold.is_some())
                        + usize::from(admission_hold.is_some())
                        + usize::from(work_hold.is_some());
                    let mut seen_actors = BTreeSet::new();
                    let mut member_controls = BTreeMap::new();
                    for m in items(&report, "members") {
                        let actor = s(m, "actor");
                        if actor.is_empty() || !seen_actors.insert(actor.to_owned()) {
                            continue;
                        }
                        let persona_hold = controls::current(&db, &format!("persona:{actor}"))
                            .ok()
                            .flatten()
                            .and_then(parse_control_hold);
                        if persona_hold.is_some() {
                            paused += 1;
                        }
                        if let Some(effective) = persona_hold
                            .or_else(|| work_hold.clone())
                            .or_else(|| admission_hold.clone())
                            .or_else(|| global_hold.clone())
                        {
                            member_controls.insert(actor.to_owned(), effective);
                        }
                    }
                    let mut undisturbed_neighbors: Vec<(String, String)> = personas
                        .iter()
                        .filter_map(|rec| {
                            if rec.body["lifecycle"].as_str() == Some("retired") {
                                return None;
                            }
                            let id = rec.body["id"].as_str().filter(|s| !s.is_empty())?;
                            if seen_actors.contains(id) {
                                return None;
                            }
                            let label = rec.body["label"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or(id);
                            Some((id.to_owned(), label.to_owned()))
                        })
                        .collect();
                    undisturbed_neighbors.sort_by(|a, b| {
                        a.1.to_ascii_lowercase()
                            .cmp(&b.1.to_ascii_lowercase())
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    let reviews = store::delivery_reviews(&db).unwrap_or_default();
                    let unreviewed = deliveries
                        .iter()
                        .filter(|d| {
                            let href = d.reference.handle();
                            reviews.get(&href).is_none_or(|rev| {
                                rev["decision_count"].as_u64().unwrap_or(0) == 0
                                    && rev["accepted"].as_bool().is_none()
                            })
                        })
                        .count();
                    let all_deliveries_accepted = !deliveries.is_empty()
                        && deliveries.iter().all(|d| {
                            let href = d.reference.handle();
                            reviews
                                .get(&href)
                                .is_some_and(|rev| rev["accepted"].as_bool() == Some(true))
                        });
                    let prepared = prepare_board(
                        &report,
                        &linked,
                        member_controls,
                        cohort_colors,
                        undisturbed_neighbors,
                        all_deliveries_accepted,
                        asset_names,
                    );
                    Ok((
                        report,
                        prepared,
                        sigils,
                        linked,
                        deliveries.len(),
                        paused,
                        unreviewed,
                    ))
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
    fn receive(&mut self) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Responsibility board worker closed".into()),
        };
        self.pending = None;
        match result {
            Ok((
                report,
                prepared,
                sigils,
                linked,
                total_deliveries,
                paused_holds,
                unreviewed_deliveries,
            )) => {
                self.error = None;
                self.report = Some(report);
                self.prepared = Some(prepared);
                self.sigils = sigils;
                self.linked_deliveries = linked;
                self.work_deliveries = total_deliveries;
                self.paused_holds = paused_holds;
                self.unreviewed_deliveries = unreviewed_deliveries;
            }
            Err(error) => {
                // Keep any previously loaded board for the same work so the
                // inline "refresh failed" banner renders above stale-but-usable
                // data instead of wiping the screen (work switches already clear
                // `report`/`prepared` in `refresh()`).
                self.error = Some(error);
            }
        }
    }
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        root: &Path,
        work: &str,
        cursor: i64,
        operator: &str,
        busy: bool,
    ) -> Option<Action> {
        if work.is_empty() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No activity focused",
                "Focus a work on the Stage to view responsibilities.",
                |_| {},
            );
            return None;
        }
        self.receive();
        if self.work != work || (self.cursor != cursor && self.pending.is_none()) {
            self.refresh(ui.ctx(), root, work, cursor);
        }
        let loading = self.pending.is_some();
        let (Some(report), Some(prepared)) = (self.report.as_ref(), self.prepared.as_ref()) else {
            let mut do_refresh = false;
            if let Some(error) = &self.error {
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Could not load responsibility board",
                    error.as_str(),
                    |ui| {
                        if !loading && theme::tinted_btn(ui, "Retry", theme::ACCENT).clicked() {
                            do_refresh = true;
                        }
                    },
                );
            } else {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Loading responsibility board…",
                    "Reading outcomes, persona participation, human roles, and linked deliveries.",
                    |ui| {
                        if !loading && theme::ghost_btn(ui, "Refresh").clicked() {
                            do_refresh = true;
                        }
                    },
                );
            }
            if do_refresh {
                self.refresh(ui.ctx(), root, work, cursor);
            }
            return None;
        };
        let mut action = None;
        let mut refresh = false;
        if let Some(error) = &self.error {
            design::state_card(
                ui,
                design::StateKind::Error,
                "Responsibility board refresh failed",
                error.as_str(),
                |ui| {
                    if !loading && theme::tinted_btn(ui, "Retry", theme::ACCENT).clicked() {
                        refresh = true;
                    }
                },
            );
            ui.add_space(8.0_f32);
        }
        let scroll_out = egui::ScrollArea::vertical()
            .id_salt(("responsibility-board", work))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 0,
                        top: 0,
                        bottom: 12,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                let members = items(report, "members");
                let raw_outcomes = items(report, "outcomes");
                let ended = prepared.ended;
                let headers = [
                    ("Needs follow-through", theme::ACCENT),
                    ("Active with participant", TEAL),
                    ("Claimed complete", PURPLE),
                ];
                let lanes = &prepared.lanes;
                let withdrawn = &prepared.withdrawn;
                let blocked_count = prepared.blocked_count;
                let active_outcomes = lanes[0].len() + lanes[1].len() + lanes[2].len();
                let outside_open = prepared.outside_open;
                let outside_in_progress = prepared.outside_in_progress;
                let accepted_personas = prepared.accepted_personas;
                let p = theme::palette(ui);
                let dark = ui.visuals().dark_mode;
                let phase_label = prepared.phase_label.as_str();
                let phase_color = if prepared.quiescent_awaiting_review {
                    p.amber.lerp_to_gamma(p.muted, 0.20_f32)
                } else {
                    prepared.phase_color.unwrap_or(p.muted)
                };
                let brief_requester = prepared.brief_requester.as_str();
                let requester_is_persona = prepared.requester_is_persona;
                let urgent_human = outside_open + outside_in_progress + self.paused_holds;

                // Compact top summary strip right under the tool_sheet family tabs
                let paint_summary_left = |ui: &mut Ui| {
                    let phase_resp = design::pill_tag(ui, phase_label, phase_color, false, true);
                    if prepared.quiescent_awaiting_review {
                        phase_resp.on_hover_text(
                            "No personas are actively running; claimed-complete outcomes are waiting for human inspection or closure",
                        );
                    }
                    if active_outcomes == 0 {
                        ui.label(design::semibold("0 outcomes", 12.5_f32).color(p.muted));
                    } else {
                        ui.label(
                            design::semibold(
                                counted(active_outcomes as u64, "outcome", "outcomes"),
                                12.5_f32,
                            )
                            .color(p.text),
                        );
                        for (count, label, col) in [
                            (lanes[0].len(), "follow-through", p.ink(theme::ACCENT)),
                            (lanes[1].len(), "active", p.ink(TEAL)),
                            (lanes[2].len(), "claimed complete", p.ink(PURPLE)),
                        ] {
                            if count == 0 {
                                continue;
                            }
                            ui.label(RichText::new("·").size(12.0_f32).color(p.muted));
                            ui.label(
                                RichText::new(format!("{count} {label}"))
                                    .size(12.0_f32)
                                    .color(col),
                            );
                        }
                    }
                    if loading {
                        design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                    }
                };
                let activity_btn_label = if ended {
                    "Reopen activity…"
                } else {
                    "End activity…"
                };
                let activity_btn_tone = if ended { theme::GREEN } else { theme::ACCENT };
                let mut trigger_activity = false;
                let sides_min_w = if prepared.quiescent_awaiting_review {
                    660.0_f32
                } else {
                    580.0_f32
                };
                if ui.available_width() >= sides_min_w {
                    egui::Sides::new()
                        .shrink_left()
                        .height(26.0_f32)
                        .spacing(8.0_f32)
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                paint_summary_left(ui);
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if theme::tinted_btn(ui, activity_btn_label, activity_btn_tone)
                                    .clicked()
                                {
                                    trigger_activity = true;
                                }
                                if theme::ghost_btn(ui, "Refresh").clicked() {
                                    refresh = true;
                                }
                            },
                        );
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        paint_summary_left(ui);
                    });
                    ui.add_space(4.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        if theme::ghost_btn(ui, "Refresh").clicked() {
                            refresh = true;
                        }
                        if theme::tinted_btn(ui, activity_btn_label, activity_btn_tone).clicked() {
                            trigger_activity = true;
                        }
                    });
                }
                if trigger_activity {
                    action = Some(Action::ChangeActivity {
                        reopen: ended,
                        brief: s(report, "brief").into(),
                    });
                }

                let has_secondary_meta = !brief_requester.is_empty()
                    || !withdrawn.is_empty()
                    || blocked_count > 0
                    || self.work_deliveries > 0
                    || urgent_human > 0
                    || self.unreviewed_deliveries > 0
                    || !members.is_empty()
                    || !prepared.undisturbed_neighbors.is_empty();
                if has_secondary_meta {
                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                        let mut needs_sep = false;
                        if !brief_requester.is_empty() {
                            let (req_rect, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(16.0_f32),
                                egui::Sense::hover(),
                            );
                            if requester_is_persona {
                                paint_member_sigil(
                                    ui,
                                    req_rect,
                                    brief_requester,
                                    prepared.requester_display.as_str(),
                                    &self.sigils,
                                    &prepared.cohort_colors,
                                );
                            } else {
                                paint_human_crest(ui, req_rect, p.muted, false);
                            }
                            ui.label(
                                RichText::new(format!("Brief from {}", prepared.requester_display))
                                    .size(12.0_f32)
                                    .color(p.muted),
                            );
                            needs_sep = true;
                        }
                        if !members.is_empty() {
                            if needs_sep {
                                ui.label(RichText::new("·").size(12.0_f32).color(p.muted));
                            }
                            let joined_part = if accepted_personas == members.len() {
                                format!("{accepted_personas} joined")
                            } else {
                                format!("{accepted_personas}/{} joined", members.len())
                            };
                            let mut lead_parts = vec![
                                joined_part,
                                format!("{} active", prepared.active_personas),
                            ];
                            if prepared.paused_personas == 0 {
                                if prepared.waiting_personas > 0 {
                                    lead_parts
                                        .push(format!("{} waiting", prepared.waiting_personas));
                                }
                                if prepared.stopped_personas > 0 {
                                    lead_parts
                                        .push(format!("{} stopped", prepared.stopped_personas));
                                }
                                if !prepared.undisturbed_neighbors.is_empty() {
                                    lead_parts.push(format!(
                                        "{} undisturbed",
                                        prepared.undisturbed_neighbors.len()
                                    ));
                                }
                                ui.label(
                                    RichText::new(lead_parts.join(" · "))
                                        .size(12.0_f32)
                                        .color(p.muted),
                                );
                            } else {
                                ui.label(
                                    RichText::new(lead_parts.join(" · "))
                                        .size(12.0_f32)
                                        .color(p.muted),
                                );
                                ui.label(RichText::new("·").size(12.0_f32).color(p.muted));
                                ui.label(
                                    design::semibold(
                                        format!("{} paused", prepared.paused_personas),
                                        12.0_f32,
                                    )
                                    .color(p.ink(p.amber)),
                                );
                                let mut tail_parts = Vec::new();
                                if prepared.waiting_personas > 0 {
                                    tail_parts
                                        .push(format!("{} waiting", prepared.waiting_personas));
                                }
                                if prepared.stopped_personas > 0 {
                                    tail_parts
                                        .push(format!("{} stopped", prepared.stopped_personas));
                                }
                                if !prepared.undisturbed_neighbors.is_empty() {
                                    tail_parts.push(format!(
                                        "{} undisturbed",
                                        prepared.undisturbed_neighbors.len()
                                    ));
                                }
                                if !tail_parts.is_empty() {
                                    ui.label(RichText::new("·").size(12.0_f32).color(p.muted));
                                    ui.label(
                                        RichText::new(tail_parts.join(" · "))
                                            .size(12.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            }
                        } else if !prepared.undisturbed_neighbors.is_empty() {
                            if needs_sep {
                                ui.label(RichText::new("·").size(12.0_f32).color(p.muted));
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{} undisturbed",
                                    prepared.undisturbed_neighbors.len()
                                ))
                                .size(12.0_f32)
                                .color(p.muted),
                            );
                        }
                        if !withdrawn.is_empty() {
                            design::pill_tag(
                                ui,
                                &format!("{} withdrawn", withdrawn.len()),
                                p.muted,
                                false,
                                false,
                            );
                        }
                        if blocked_count > 0 {
                            design::pill_tag(
                                ui,
                                &format!("{blocked_count} blocked"),
                                theme::ACCENT,
                                false,
                                true,
                            );
                        }
                        if self.work_deliveries > 0 {
                            let resp = clickable_pill_tag(
                                ui,
                                &counted(self.work_deliveries as u64, "delivery", "deliveries"),
                                theme::GREEN,
                                true,
                                false,
                            )
                            .on_hover_text("Open Editions for this activity");
                            if resp.clicked() {
                                action = Some(Action::Inspect(OPEN_EDITIONS_SENTINEL.to_owned()));
                            }
                        }
                        if urgent_human > 0 {
                            let paused_holds = self.paused_holds;
                            let resp = clickable_pill_tag(
                                ui,
                                &format!("{urgent_human} needs human"),
                                theme::ACCENT,
                                false,
                                true,
                            )
                            .on_hover_ui(|ui| {
                                let mut detail_parts = Vec::new();
                                if outside_open > 0 {
                                    detail_parts.push(counted(
                                        outside_open as u64,
                                        "open request",
                                        "open requests",
                                    ));
                                }
                                if outside_in_progress > 0 {
                                    detail_parts.push(format!("{outside_in_progress} in progress"));
                                }
                                if paused_holds > 0 {
                                    detail_parts.push(counted(
                                        paused_holds as u64,
                                        "paused hold",
                                        "paused holds",
                                    ));
                                }
                                if !detail_parts.is_empty() {
                                    ui.label(detail_parts.join(" · "));
                                }
                                ui.weak("Click to open Inbox");
                            });
                            if resp.clicked() {
                                action = Some(Action::Inspect(OPEN_INBOX_SENTINEL.to_owned()));
                            }
                        }
                        if self.unreviewed_deliveries > 0 {
                            let resp = clickable_pill_tag(
                                ui,
                                &counted(
                                    self.unreviewed_deliveries as u64,
                                    "delivery to review",
                                    "deliveries to review",
                                ),
                                theme::BLUE,
                                false,
                                false,
                            )
                            .on_hover_text("Open Editions to review deliveries");
                            if resp.clicked() {
                                action = Some(Action::Inspect(OPEN_EDITIONS_SENTINEL.to_owned()));
                            }
                        }
                    });
                }
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(3.0_f32);

                if let Some(a) = terms::show(
                    ui,
                    root,
                    work,
                    cursor,
                    members,
                    &prepared.member_controls,
                    &prepared.member_dispositions,
                    &prepared.undisturbed_neighbors,
                    ended,
                    &self.sigils,
                    &prepared.cohort_colors,
                    &mut self.terms,
                ) {
                    action = Some(a);
                }
                ui.add_space(3.0_f32);
                if report["kind"] != "social" {
                    let saving = self
                        .saving_role
                        .as_ref()
                        .is_some_and(|(_, d)| d.work == work && d.operator == operator);
                    if let Some(chosen) = humans::show(
                        ui,
                        report,
                        operator,
                        busy || self.saving_role.is_some(),
                        saving,
                        &mut self.role_drafts,
                    ) {
                        action = Some(chosen);
                    }
                }
                let sigils = &self.sigils;
                let linked_deliveries = &self.linked_deliveries;
                let mut lane = |ui: &mut Ui, n: usize| {
                    let (label, color) = headers[n];
                    let p = theme::palette(ui);
                    let dark = ui.visuals().dark_mode;
                    let ink = p.ink(color);
                    let frame = egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(
                            1.0_f32,
                            p.border.lerp_to_gamma(ink, 0.24_f32),
                        ))
                        .corner_radius(9)
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: 8,
                            bottom: 8,
                        })
                        .show(ui, |ui| {
                            let inner_w = ui.available_width().max(1.0_f32);
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.add(
                                    egui::Label::new(design::semibold(label, 15.0_f32).color(ink))
                                        .wrap(),
                                );
                                design::pill_tag(
                                    ui,
                                    &lanes[n].len().to_string(),
                                    color,
                                    true,
                                    false,
                                );
                            });
                            ui.add_space(4.0_f32);
                            for &outcome_idx in &lanes[n] {
                                let prep = &prepared.outcomes[outcome_idx];
                                let outcome = &raw_outcomes[prep.report_index];
                                let linked = linked_deliveries
                                    .get(&prep.reference)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                if let Some(a) = outcome_card(
                                    ui,
                                    outcome,
                                    prep,
                                    prepared,
                                    linked,
                                    sigils,
                                ) {
                                    action = Some(a);
                                }
                                ui.add_space(4.0_f32);
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        frame.response.rect,
                        9.0_f32,
                        Some(color),
                        p,
                        dark,
                    );
                };
                let non_empty: Vec<usize> = (0..3).filter(|&i| !lanes[i].is_empty()).collect();
                let avail_w = ui.available_width();
                if non_empty.is_empty() && withdrawn.is_empty() {
                    design::state_card(
                        ui,
                        design::StateKind::Empty,
                        "No outcomes recorded yet",
                        "Outcomes claimed by participating personas will appear here across follow-through, active, and complete lanes.",
                        |_| {},
                    );
                } else if !non_empty.is_empty() {
                    match non_empty.as_slice() {
                        [only] => {
                            lane(ui, *only);
                        }
                        [first, second] => {
                            if avail_w >= 640.0_f32 {
                                ui.columns(2, |cols| {
                                    lane(&mut cols[0], *first);
                                    lane(&mut cols[1], *second);
                                });
                            } else {
                                lane(ui, *first);
                                ui.add_space(8.0_f32);
                                lane(ui, *second);
                            }
                        }
                        [first, second, third] => {
                            if avail_w >= 960.0_f32 {
                                ui.columns(3, |cols| {
                                    lane(&mut cols[0], *first);
                                    lane(&mut cols[1], *second);
                                    lane(&mut cols[2], *third);
                                });
                            } else if avail_w >= 640.0_f32 {
                                ui.columns(2, |cols| {
                                    lane(&mut cols[0], *first);
                                    lane(&mut cols[1], *second);
                                });
                                ui.add_space(8.0_f32);
                                lane(ui, *third);
                            } else {
                                lane(ui, *first);
                                ui.add_space(8.0_f32);
                                lane(ui, *second);
                                ui.add_space(8.0_f32);
                                lane(ui, *third);
                            }
                        }
                        _ => {}
                    }
                }
                if !withdrawn.is_empty() {
                    ui.add_space(8.0_f32);
                    let withdrawn_frame = egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(9)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            let inner_w = ui.available_width().max(1.0_f32);
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            egui::CollapsingHeader::new(
                                design::semibold(
                                    format!("Withdrawn outcomes · {}", withdrawn.len()),
                                    14.5_f32,
                                )
                                .color(p.muted),
                            )
                            .id_salt(("responsibility-withdrawn", work))
                            .default_open(non_empty.is_empty())
                            .show(ui, |ui| {
                                ui.add_space(6.0_f32);
                                for &outcome_idx in withdrawn {
                                    let prep = &prepared.outcomes[outcome_idx];
                                    let outcome = &raw_outcomes[prep.report_index];
                                    let linked = linked_deliveries
                                        .get(&prep.reference)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]);
                                    if let Some(a) = outcome_card(
                                        ui,
                                        outcome,
                                        prep,
                                        prepared,
                                        linked,
                                        sigils,
                                    ) {
                                        action = Some(a);
                                    }
                                    ui.add_space(6.0_f32);
                                }
                            });
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        withdrawn_frame.response.rect,
                        9.0_f32,
                        None,
                        p,
                        dark,
                    );
                }
                if let Some(open) = outside::current(
                    ui,
                    members,
                    sigils,
                    &prepared.cohort_colors,
                    items(report, "outside_steps"),
                ) {
                    action = Some(open);
                }
                ui.add_space(10.0_f32);
                for (closure_idx, closure) in
                    items(report, "dissolutions").iter().enumerate().rev()
                {
                    let body = &closure["body"];
                    let closure_prep = &prepared.dissolutions[closure_idx];
                    let closure_handle = closure_prep.handle.as_str();
                    let closure_card = card(ui)
                        .shadow(widgets::folio_shadow(dark))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            eyebrow(ui, closure_prep.eyebrow.as_str());
                            ui.horizontal_wrapped(|ui| {
                                let (crest_r, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(20.0_f32),
                                    egui::Sense::hover(),
                                );
                                paint_human_crest(ui, crest_r, theme::ACCENT, true);
                                ui.label(
                                    design::semibold(closure_prep.heading.as_str(), 15.0_f32)
                                        .color(p.text),
                                );
                                if ui.small_button("Closure record ↗").clicked() {
                                    action = Some(Action::Inspect(closure_prep.handle.clone()));
                                }
                            });
                            let reason = s(body, "reason");
                            if !reason.trim().is_empty() {
                                scoped_markdown(ui, reason, 13.5_f32);
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(closure_prep.summary.as_str())
                                        .small()
                                        .color(p.muted),
                                )
                                .wrap(),
                            );
                            ui.push_id(closure_handle, |ui| {
                                if let Some(a) = outside::at_end(
                                    ui,
                                    members,
                                    sigils,
                                    &prepared.cohort_colors,
                                    body,
                                    items(report, "outside_steps"),
                                ) {
                                    action = Some(a);
                                }
                                ui.collapsing("Participation at closure", |ui| {
                                    for member in items(body, "members") {
                                        let actor = s(member, "actor");
                                        let name = prepared.person(actor);
                                        ui.horizontal_top(|ui| {
                                            let (sig_r, _) = ui.allocate_exact_size(
                                                egui::Vec2::splat(16.0_f32),
                                                egui::Sense::hover(),
                                            );
                                            paint_member_sigil(
                                                ui,
                                                sig_r,
                                                actor,
                                                name,
                                                sigils,
                                                &prepared.cohort_colors,
                                            );
                                            ui.vertical(|ui| {
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                if let Some(commitment) =
                                                    member["commitment"]["record"]["commitment"]
                                                        .as_str()
                                                        .filter(|t| !t.trim().is_empty())
                                                {
                                                    ui.label(
                                                        design::semibold(name, 14.0_f32)
                                                            .color(p.text),
                                                    );
                                                    scoped_markdown(ui, commitment, 13.5_f32);
                                                } else {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "{name} · No current commitment"
                                                            ))
                                                            .small()
                                                            .color(p.muted),
                                                        )
                                                        .wrap(),
                                                    );
                                                }
                                            });
                                        });
                                    }
                                });
                            });
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        closure_card.response.rect,
                        6.0_f32,
                        Some(theme::ACCENT),
                        p,
                        dark,
                    );
                }
                for (dep_idx, departure) in items(report, "departures").iter().enumerate().rev() {
                    let body = &departure["body"];
                    let dep_meta = &prepared.departure_meta[dep_idx];
                    let who = dep_meta.who.as_str();
                    let who_name = dep_meta.who_name.as_str();
                    let dep_card = card(ui)
                        .shadow(widgets::folio_shadow(dark))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                let (sig_rect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(20.0_f32),
                                    egui::Sense::hover(),
                                );
                                paint_member_sigil(
                                    ui,
                                    sig_rect,
                                    who,
                                    who_name,
                                    sigils,
                                    &prepared.cohort_colors,
                                );
                                ui.label(
                                    design::semibold(dep_meta.heading.as_str(), 15.0_f32)
                                        .color(p.text),
                                );
                                if ui.small_button("Departure ↗").clicked() {
                                    action = Some(Action::Inspect(dep_meta.handle.clone()));
                                }
                                if dep_meta.can_reinvite
                                    && ui.small_button("Invite again…").clicked()
                                {
                                    action = Some(Action::Invite(dep_meta.who.clone()));
                                }
                            });
                            let reason = s(body, "reason");
                            if !reason.trim().is_empty() {
                                scoped_markdown(ui, reason, 13.5_f32);
                            }
                            if let Some(prior) =
                                body["commitment_at_departure"]["record"]["commitment"]
                                    .as_str()
                                    .filter(|t| !t.trim().is_empty())
                            {
                                ui.add_space(3.0_f32);
                                ui.label(design::caption("Prior commitment", p.muted));
                                scoped_markdown(ui, prior, 13.5_f32);
                            }
                            for row in items(body, "released_outcomes") {
                                let reference = s(row, "outcome");
                                if ui
                                    .small_button("Released version ↗")
                                    .on_hover_text(reference)
                                    .clicked()
                                {
                                    action = Some(Action::Inspect(reference.into()));
                                }
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        dep_card.response.rect,
                        6.0_f32,
                        Some(prepared.color(who)),
                        p,
                        dark,
                    );
                }
                if !prepared.offers.is_empty() {
                    ui.add_space(8.0_f32);
                    let count_str = prepared.offers.len().to_string();
                    let card_resp = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .shadow(p.shadow())
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            design::section_header(ui, "Handoff offers", Some(&count_str));
                            for (idx, offer) in prepared.offers.iter().enumerate() {
                                if idx > 0 {
                                    ui.add_space(4.0_f32);
                                    design::divider_h(ui);
                                    ui.add_space(4.0_f32);
                                }
                                let from = offer.from.as_str();
                                let to = offer.to.as_str();
                                let from_name = offer.from_name.as_str();
                                let to_name = offer.to_name.as_str();
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                                    if !from.is_empty() {
                                        let (sig_r, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        paint_member_sigil(
                                            ui,
                                            sig_r,
                                            from,
                                            from_name,
                                            sigils,
                                            &prepared.cohort_colors,
                                        );
                                    }
                                    ui.label(
                                        design::semibold(from_name, 14.0_f32)
                                            .color(p.ink_on(prepared.color(from), p.panel)),
                                    );
                                    ui.label(RichText::new("→").color(p.muted));
                                    if !to.is_empty() {
                                        let (sig_r, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        paint_member_sigil(
                                            ui,
                                            sig_r,
                                            to,
                                            to_name,
                                            sigils,
                                            &prepared.cohort_colors,
                                        );
                                    }
                                    ui.label(
                                        design::semibold(to_name, 14.0_f32)
                                            .color(p.ink_on(prepared.color(to), p.panel)),
                                    );
                                    design::pill_tag(
                                        ui,
                                        offer.state_label.as_str(),
                                        PURPLE,
                                        false,
                                        true,
                                    );
                                    if offer.scope_changed {
                                        design::pill_tag(
                                            ui,
                                            "Scope changed",
                                            theme::ACCENT,
                                            false,
                                            true,
                                        );
                                    }
                                    if ui
                                        .small_button("Offer ↗")
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        action = Some(Action::Inspect(offer.reference.clone()));
                                    }
                                });
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        card_resp.response.rect,
                        8.0_f32,
                        Some(PURPLE),
                        p,
                        dark,
                    );
                }
                if !prepared.unsettled_effects.is_empty() {
                    ui.add_space(8.0_f32);
                    let count_str = prepared.unsettled_effects.len().to_string();
                    let card_resp = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .shadow(p.shadow())
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            design::section_header(
                                ui,
                                "Effects awaiting resolution",
                                Some(&count_str),
                            );
                            for (idx, effect) in prepared.unsettled_effects.iter().enumerate() {
                                if idx > 0 {
                                    ui.add_space(4.0_f32);
                                    design::divider_h(ui);
                                    ui.add_space(4.0_f32);
                                }
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                                    let actor = effect.actor.as_str();
                                    let actor_name = effect.actor_name.as_str();
                                    let (sig_rect, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(18.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    paint_member_sigil(
                                        ui,
                                        sig_rect,
                                        actor,
                                        actor_name,
                                        sigils,
                                        &prepared.cohort_colors,
                                    );
                                    ui.label(
                                        design::semibold(actor_name, 14.0_f32)
                                            .color(p.ink_on(prepared.color(actor), p.panel)),
                                    )
                                    .on_hover_text(actor);
                                    if !effect.tool.is_empty() {
                                        design::pill_tag(
                                            ui,
                                            effect.tool.as_str(),
                                            theme::BLUE,
                                            true,
                                            false,
                                        );
                                    }
                                    if !effect.state_label.is_empty() {
                                        let st_tone = if effect.dispatched {
                                            TEAL
                                        } else {
                                            theme::ACCENT
                                        };
                                        design::pill_tag(
                                            ui,
                                            effect.state_label.as_str(),
                                            st_tone,
                                            false,
                                            true,
                                        );
                                    }
                                    if let Some(reference) = effect.record_ref.as_deref() {
                                        if ui
                                            .small_button("Record ↗")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(reference)
                                            .clicked()
                                        {
                                            action = Some(Action::Inspect(reference.into()));
                                        }
                                    } else if !effect.invocation.is_empty() {
                                        ui.label(
                                            RichText::new(effect.invocation.as_str())
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        );
                                    }
                                });
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        card_resp.response.rect,
                        8.0_f32,
                        Some(theme::ACCENT),
                        p,
                        dark,
                    );
                }
                for (rows, heading, tone) in [
                    (
                        &prepared.unsettled_inference,
                        "Outstanding provider calls",
                        TEAL,
                    ),
                    (&prepared.open_jobs, "Open jobs", theme::BLUE),
                ] {
                    if rows.is_empty() {
                        continue;
                    }
                    ui.add_space(8.0_f32);
                    let count_str = rows.len().to_string();
                    let card_resp = egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .shadow(p.shadow())
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            design::section_header(ui, heading, Some(&count_str));
                            for (idx, row) in rows.iter().enumerate() {
                                if idx > 0 {
                                    ui.add_space(4.0_f32);
                                    design::divider_h(ui);
                                    ui.add_space(4.0_f32);
                                }
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                                    let who = row.who.as_str();
                                    let who_name = row.who_name.as_str();
                                    if !who.is_empty() {
                                        let (sig_r, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        paint_member_sigil(
                                            ui,
                                            sig_r,
                                            who,
                                            who_name,
                                            sigils,
                                            &prepared.cohort_colors,
                                        );
                                    }
                                    ui.label(
                                        design::semibold(who_name, 14.0_f32)
                                            .color(p.ink_on(prepared.color(who), p.panel)),
                                    );
                                    if !row.state_label.is_empty() {
                                        design::pill_tag(
                                            ui,
                                            row.state_label.as_str(),
                                            tone,
                                            false,
                                            true,
                                        );
                                    }
                                    if let Some(reference) = row.record_ref.as_deref() {
                                        if ui
                                            .small_button("Record ↗")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            action = Some(Action::Inspect(reference.into()));
                                        }
                                    } else if !row.invocation.is_empty() {
                                        ui.label(
                                            RichText::new(row.invocation.as_str())
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        );
                                    }
                                });
                            }
                        });
                    design::specimen_card_chrome(
                        ui.painter(),
                        card_resp.response.rect,
                        8.0_f32,
                        Some(tone),
                        p,
                        dark,
                    );
                }
                ui.add_space(10.0_f32);
                    });
            });
        let max_offset =
            (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
        if max_offset > 4.0_f32 && scroll_out.state.offset.y < max_offset - 4.0_f32 {
            let vp = scroll_out.inner_rect;
            let p = theme::palette(ui);
            let fade_h = 16.0_f32.min(vp.height() * 0.25_f32);
            let fade_rect = egui::Rect::from_min_max(
                egui::pos2(vp.left(), vp.bottom() - fade_h),
                vp.max,
            );
            let mut mesh = egui::Mesh::default();
            mesh.colored_vertex(fade_rect.left_top(), Color32::TRANSPARENT);
            mesh.colored_vertex(fade_rect.right_top(), Color32::TRANSPARENT);
            mesh.colored_vertex(fade_rect.right_bottom(), p.canvas);
            mesh.colored_vertex(fade_rect.left_bottom(), p.canvas);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            ui.painter().with_clip_rect(vp).add(mesh);
        }
        if refresh {
            self.refresh(ui.ctx(), root, work, cursor);
        }
        action
    }
}

fn items<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map(Vec::as_slice).unwrap_or_default()
}
fn handle(record: &Value) -> String {
    let r = &record["reference"];
    format!("{}:{}@{}", s(r, "kind"), s(r, "id"), r["revision"])
}
fn person<'a>(members: &'a [Value], actor: &'a str) -> &'a str {
    members
        .iter()
        .find(|m| m["actor"] == actor)
        .and_then(|m| m["label"].as_str())
        .unwrap_or(actor)
}
fn clickable_pill_tag(
    ui: &mut Ui,
    text: &str,
    tone: Color32,
    mono: bool,
    dot: bool,
) -> egui::Response {
    let p = theme::palette(ui);
    let fill_rest = p.wash(tone);
    let ink = p.ink_on(tone, fill_rest);
    let rich = if mono {
        RichText::new(format!("{text} ↗"))
            .monospace()
            .size(11.0_f32)
            .color(ink)
    } else {
        design::medium(format!("{text} ↗"), 12.0_f32).color(ink)
    };
    let pad_l = if dot { 15.0_f32 } else { 7.0_f32 };
    let pad_r = 7.0_f32;
    let pad_y = 2.5_f32;
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let sz = galley.size();
    let desired = egui::vec2((sz.x + pad_l + pad_r).ceil(), (sz.y + pad_y * 2.0_f32).ceil());
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let fill = if hovered {
        fill_rest.lerp_to_gamma(p.hover, 0.45_f32)
    } else {
        fill_rest
    };
    let border = if hovered {
        Stroke::new(1.0_f32, ink.gamma_multiply(0.8_f32))
    } else {
        Stroke::new(0.85_f32, p.border_for(tone))
    };
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(rect, 5.0_f32, fill, border, egui::StrokeKind::Inside);
        if dot {
            let dot_c = egui::pos2(rect.left() + 7.5_f32, rect.center().y);
            painter.circle_filled(dot_c, 3.5_f32, ink.gamma_multiply(0.22_f32));
            painter.circle_filled(dot_c, 2.1_f32, ink);
        }
        painter.galley(
            egui::pos2(rect.left() + pad_l, rect.center().y - sz.y * 0.5_f32),
            galley,
            ink,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn meta_chip(ui: &mut Ui, text: &str, color: Color32, tooltip: Option<&str>) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let galley = egui::WidgetText::from(RichText::new(text).size(11.5_f32).color(ink)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let sz = galley.size();
    let desired = egui::vec2((sz.x + 12.0_f32).ceil(), (sz.y + 4.0_f32).ceil());
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            5.0_f32,
            fill,
            Stroke::new(0.75_f32, p.border_for(color)),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(rect.left() + 6.0_f32, rect.center().y - sz.y * 0.5_f32),
            galley,
            ink,
        );
    }
    if let Some(tip) = tooltip {
        resp.on_hover_text(tip);
    }
}

fn outcome_card(
    ui: &mut Ui,
    record: &Value,
    prep: &PreparedOutcome,
    board: &PreparedBoard,
    linked_deliveries: &[LinkedDelivery],
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
) -> Option<Action> {
    let palette = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let status_color = prep.status_color.unwrap_or(palette.muted);
    let arc_color = if prep.emblem == OutcomeEmblem::ClaimedWithFollowThrough {
        palette.amber
    } else if prep.is_blocked {
        theme::ACCENT
    } else {
        status_color
    };
    let status_ink = palette.ink(arc_color);

    let mut action = None;
    let rendered = egui::Frame::new()
        .fill(palette.panel)
        .stroke(Stroke::new(
            1.0_f32,
            palette.border.lerp_to_gamma(status_ink, 0.30_f32),
        ))
        .corner_radius(8)
        .inner_margin(egui::Margin {
            left: 14,
            right: 11,
            top: 8,
            bottom: 8,
        })
        .shadow(widgets::folio_shadow(dark))
        .show(ui, |ui| {
            let card_width = ui.available_width().max(1.0_f32);
            ui.set_width(card_width);
            ui.set_max_width(card_width);
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 3.5_f32;

                // Top row: painted 26px Semantic Status Emblem + wrapped headline
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    let (arc_rect, arc_resp) = ui.allocate_exact_size(
                        egui::Vec2::splat(26.0_f32),
                        egui::Sense::hover(),
                    );
                    paint_outcome_emblem(
                        ui.painter(),
                        arc_rect,
                        prep.emblem,
                        arc_color,
                        palette,
                        dark,
                    );
                    arc_resp.on_hover_text(prep.arc_tip.as_str());
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width().max(1.0_f32));
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        ui.add(
                            egui::Label::new(
                                design::semibold(prep.headline_excerpt.as_str(), 14.0_f32).color(
                                    if prep.is_withdrawn {
                                        palette.muted
                                    } else {
                                        palette.text
                                    },
                                ),
                            )
                            .wrap(),
                        );
                    });
                });

                // Active Owner / Volunteer / Handoff status row
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                    theme::badge(ui, prep.status, status_color);
                    if prep.is_blocked {
                        meta_chip(
                            ui,
                            "Blocked",
                            theme::ACCENT,
                            Some("Outcome author marked this outcome blocked"),
                        );
                    } else if prep.is_partial {
                        meta_chip(
                            ui,
                            "Partial",
                            TEAL,
                            Some("Partial outputs recorded; follow-through continues"),
                        );
                    }
                    if !prep.owner.is_empty() {
                        let owner = prep.owner.as_str();
                        let name = prep.owner_name.as_str();
                        let hue = board.color(owner);
                        let (sig_rect, mark_resp) = ui.allocate_exact_size(
                            egui::Vec2::splat(22.0_f32),
                            egui::Sense::click(),
                        );
                        paint_member_sigil(
                            ui,
                            sig_rect,
                            owner,
                            name,
                            sigils,
                            &board.cohort_colors,
                        );
                        let mark_resp = mark_resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Open persona profile");
                        let name_resp = ui
                            .link(
                                design::semibold(name, theme::SMALL_TEXT).color(palette.ink(hue)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Open persona profile");
                        if mark_resp.clicked() || name_resp.clicked() {
                            action = Some(Action::Inspect(format!(
                                "{PERSONA_PROFILE_PREFIX}{owner}"
                            )));
                        }
                        if !prep.original_author.is_empty() && prep.original_author != prep.owner {
                            meta_chip(
                                ui,
                                &format!("from {}", prep.original_author_name),
                                palette.muted,
                                Some("Originally authored before responsibility handoff"),
                            );
                        }
                    } else if !prep.is_withdrawn && board.volunteers_available > 0 && !board.ended {
                        meta_chip(
                            ui,
                            &counted(
                                board.volunteers_available as u64,
                                "volunteer available",
                                "volunteers available",
                            ),
                            TEAL,
                            Some("Participating personas who can be asked to take ownership"),
                        );
                    }
                });

                // Pending handoff offers targeting this outcome
                for (to, to_name) in &prep.pending_offers {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        meta_chip(
                            ui,
                            &format!("Handoff → {to_name}"),
                            PURPLE,
                            Some("Open handoff offer on this outcome"),
                        );
                        if !to.is_empty() {
                            let (sig_r, _) = ui.allocate_exact_size(
                                egui::Vec2::splat(16.0_f32),
                                egui::Sense::hover(),
                            );
                            paint_member_sigil(
                                ui,
                                sig_r,
                                to,
                                to_name,
                                sigils,
                                &board.cohort_colors,
                            );
                        }
                    });
                }

                // Telemetry chips (artifacts, blockers/deps, remaining, unverified assumptions, linked deliveries)
                if prep.artifacts_count > 0
                    || prep.dependencies_count > 0
                    || prep.remaining_count > 0
                    || prep.assumptions_count > 0
                    || !linked_deliveries.is_empty()
                {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                        if prep.artifacts_count > 0 {
                            meta_chip(
                                ui,
                                &counted(prep.artifacts_count as u64, "artifact", "artifacts"),
                                theme::BLUE,
                                prep.artifacts_tip.as_deref(),
                            );
                        }
                        if prep.dependencies_count > 0 {
                            meta_chip(
                                ui,
                                prep.dependencies_label.as_str(),
                                if prep.is_blocked {
                                    theme::ACCENT
                                } else {
                                    palette.amber
                                },
                                prep.dependencies_tip.as_deref(),
                            );
                        }
                        if prep.remaining_count > 0 && !prep.is_withdrawn {
                            let duty_label =
                                counted(prep.remaining_count as u64, "duty left", "duties left");
                            let duty_col =
                                if prep.emblem == OutcomeEmblem::ClaimedWithFollowThrough {
                                    palette.amber
                                } else {
                                    palette.muted
                                };
                            meta_chip(
                                ui,
                                &duty_label,
                                duty_col,
                                prep.remaining_tip.as_deref(),
                            );
                        }
                        if prep.assumptions_count > 0 && !prep.is_withdrawn {
                            let assumption_label = format!(
                                "{} [unverified]",
                                counted(prep.assumptions_count as u64, "assumption", "assumptions")
                            );
                            meta_chip(
                                ui,
                                &assumption_label,
                                palette.amber,
                                prep.assumptions_tip.as_deref(),
                            );
                        }
                        for deliv in &prep.linked_buttons {
                            let deliv_col = if deliv.claimed_complete {
                                PURPLE
                            } else {
                                TEAL
                            };
                            let btn_fill = palette.wash(deliv_col);
                            let ink = palette.ink_on(deliv_col, btn_fill);
                            let btn = egui::Button::new(
                                RichText::new(format!("{} ↗", deliv.short_title))
                                    .size(11.5_f32)
                                    .color(ink),
                            )
                            .small()
                            .fill(btn_fill)
                            .stroke(Stroke::new(0.75_f32, palette.border_for(deliv_col)))
                            .corner_radius(5);
                            if ui
                                .add(btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(deliv.tip.as_str())
                                .clicked()
                            {
                                action = Some(Action::Inspect(deliv.reference.clone()));
                            }
                        }
                        if prep.linked_extra_count > 0 {
                            meta_chip(
                                ui,
                                &format!("+{} deliveries", prep.linked_extra_count),
                                TEAL,
                                prep.linked_extra_tip.as_deref(),
                            );
                        }
                    });
                }

                // Actions bar
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .small_button("Outcome ↗")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(prep.reference.as_str())
                        .clicked()
                    {
                        action = Some(Action::Inspect(prep.reference.clone()));
                    }
                    if let Some(proof) = prep.acceptance_proof.as_deref() {
                        if ui
                            .small_button("Commitment receipt ↗")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Recorded responsibility or handoff commitment receipt (not human acceptance)\n{proof}"
                            ))
                            .clicked()
                        {
                            action = Some(Action::Inspect(proof.into()));
                        }
                    }
                    if prep.is_unowned && !board.ended {
                        if !board.volunteer_candidates.is_empty() {
                            ui.menu_button("Ask a volunteer…", |ui| {
                                ui.set_min_width(210.0_f32);
                                let p = theme::palette(ui);
                                ui.label(design::caption("Choose a participant", p.muted));
                                ui.add_space(3.0_f32);
                                design::divider_h(ui);
                                ui.add_space(3.0_f32);
                                for (actor, name, invited) in &board.volunteer_candidates {
                                    let actor = actor.as_str();
                                    let name = name.as_str();
                                    let clicked = ui
                                        .push_id(("volunteer-row", actor), |ui| {
                                            let bg_slot = ui.painter().add(egui::Shape::Noop);
                                            let row = egui::Frame::new()
                                                .fill(Color32::TRANSPARENT)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(5)
                                                .inner_margin(egui::Margin::symmetric(7, 5))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                                        let (mark, _) = ui.allocate_exact_size(
                                                            egui::vec2(20.0_f32, 20.0_f32),
                                                            egui::Sense::hover(),
                                                        );
                                                        paint_member_sigil(
                                                            ui,
                                                            mark,
                                                            actor,
                                                            name,
                                                            sigils,
                                                            &board.cohort_colors,
                                                        );
                                                        ui.add(
                                                            egui::Label::new(
                                                                design::semibold(name, 13.0_f32)
                                                                    .color(p.ink_on(
                                                                        board.color(actor),
                                                                        p.panel,
                                                                    )),
                                                            )
                                                            .selectable(false),
                                                        );
                                                        if *invited {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new("invited")
                                                                        .size(11.0_f32)
                                                                        .color(p.muted),
                                                                )
                                                                .selectable(false),
                                                            );
                                                        }
                                                    });
                                                });
                                            let rect = row.response.rect;
                                            let id =
                                                ui.make_persistent_id(("volunteer-hit", actor));
                                            let resp = ui
                                                .interact(rect, id, egui::Sense::click())
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(actor);
                                            if resp.hovered() || resp.has_focus() {
                                                let corner = egui::CornerRadius::same(5);
                                                let stroke = if resp.has_focus() {
                                                    Stroke::new(1.0_f32, p.accent)
                                                } else {
                                                    Stroke::NONE
                                                };
                                                ui.painter().set(
                                                    bg_slot,
                                                    egui::Shape::Vec(vec![
                                                        egui::epaint::RectShape::filled(
                                                            rect, corner, p.hover,
                                                        )
                                                        .into(),
                                                        egui::epaint::RectShape::stroke(
                                                            rect,
                                                            corner,
                                                            stroke,
                                                            egui::StrokeKind::Inside,
                                                        )
                                                        .into(),
                                                    ]),
                                                );
                                            }
                                            resp.clicked()
                                        })
                                        .inner;
                                    if clicked {
                                        action = Some(Action::Message {
                                            person: actor.into(),
                                            text: format!(
                                                "Would you like to take responsibility for the remaining work in {}?",
                                                prep.reference
                                            ),
                                        });
                                        ui.close();
                                    }
                                }
                                ui.add_space(3.0_f32);
                                design::divider_h(ui);
                                ui.add_space(3.0_f32);
                                let invite_clicked = {
                                    let bg_slot = ui.painter().add(egui::Shape::Noop);
                                    let row = egui::Frame::new()
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(5)
                                        .inner_margin(egui::Margin::symmetric(7, 5))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 7.0_f32;
                                                theme::glyph(ui, Icon::Plus, p.muted);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new("Invite someone else…")
                                                            .size(13.0_f32)
                                                            .color(p.text),
                                                    )
                                                    .selectable(false),
                                                );
                                            });
                                        });
                                    let rect = row.response.rect;
                                    let id = ui.make_persistent_id("volunteer-invite-other");
                                    let resp = ui
                                        .interact(rect, id, egui::Sense::click())
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    if resp.hovered() || resp.has_focus() {
                                        ui.painter().set(
                                            bg_slot,
                                            egui::Shape::Rect(egui::epaint::RectShape::filled(
                                                rect,
                                                egui::CornerRadius::same(5),
                                                p.hover,
                                            )),
                                        );
                                    }
                                    resp.clicked()
                                };
                                if invite_clicked {
                                    action = Some(Action::Invite(String::new()));
                                    ui.close();
                                }
                            });
                        } else if ui.small_button("Invite a volunteer…").clicked() {
                            action = Some(Action::Invite(String::new()));
                        }
                    }
                });

                // Scope & details drawer
                let outcome_id = prep
                    .reference
                    .rsplit_once('@')
                    .map_or(prep.reference.as_str(), |(base, _)| base);
                let default_open = !prep.is_withdrawn
                    && prep.assumptions_count > 0
                    && board.outcomes.len() <= 3;
                ui.push_id(outcome_id, |ui| {
                    egui::CollapsingHeader::new(prep.scope_label.as_str())
                        .id_salt("outcome-scope-details")
                        .default_open(default_open)
                        .show(ui, |ui| {
                        let body = &record["body"];
                        let description = s(body, "description");
                        let remaining = items(body, "remaining");
                        let artifacts = items(body, "artifacts");
                        let dependencies = items(body, "dependencies");
                        let assumptions = items(body, "assumptions");
                        let evidence = items(body, "evidence");
                        if !description.is_empty()
                            && description.trim() != prep.headline_excerpt.as_str()
                        {
                            scoped_markdown(ui, description, 13.5_f32);
                        }
                        if !remaining.is_empty() {
                            ui.add_space(2.5_f32);
                            eyebrow(ui, "Remaining duties");
                            for duty in remaining.iter().filter_map(Value::as_str) {
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.label(RichText::new("•").color(palette.muted));
                                    ui.vertical(|ui| {
                                        ui.set_width(ui.available_width().max(1.0_f32));
                                        scoped_markdown(ui, duty, 13.5_f32);
                                    });
                                });
                            }
                        }
                        if !artifacts.is_empty() {
                            ui.add_space(2.5_f32);
                            eyebrow(ui, "Artifacts");
                            ui.horizontal_wrapped(|ui| {
                                for item in artifacts.iter().filter_map(Value::as_str) {
                                    let display = resolve_asset_name(&board.asset_names, item)
                                        .unwrap_or_else(|| {
                                            item.strip_prefix("asset:").unwrap_or(item)
                                        });
                                    if ui
                                        .small_button(format!("{} ↗", excerpt(display, 34)))
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(item)
                                        .clicked()
                                    {
                                        action = Some(Action::Inspect(item.into()));
                                    }
                                }
                            });
                        }
                        if !linked_deliveries.is_empty() {
                            ui.add_space(2.5_f32);
                            eyebrow(ui, "Linked deliveries");
                            ui.horizontal_wrapped(|ui| {
                                for deliv in linked_deliveries {
                                    let label = if deliv.title.is_empty() {
                                        deliv.reference.as_str()
                                    } else {
                                        deliv.title.as_str()
                                    };
                                    if ui
                                        .small_button(format!("Package: {} ↗", excerpt(label, 34)))
                                        .on_hover_text(&deliv.reference)
                                        .clicked()
                                    {
                                        action = Some(Action::Inspect(deliv.reference.clone()));
                                    }
                                }
                            });
                        }
                        if !dependencies.is_empty() {
                            ui.add_space(2.5_f32);
                            eyebrow(ui, "Dependencies");
                            for dep in dependencies.iter().filter_map(Value::as_str) {
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.label(RichText::new("•").color(palette.muted));
                                    ui.vertical(|ui| {
                                        ui.set_width(ui.available_width().max(1.0_f32));
                                        scoped_markdown(ui, dep, 13.5_f32);
                                    });
                                });
                            }
                        }
                        if !assumptions.is_empty() {
                            ui.add_space(2.5_f32);
                            let amb_fill = palette.wash(palette.amber);
                            let amb_ink = palette.ink_on(palette.amber, amb_fill);
                            egui::Frame::new()
                                .fill(amb_fill)
                                .stroke(Stroke::new(0.85_f32, palette.border_for(palette.amber)))
                                .corner_radius(6)
                                .inner_margin(egui::Margin::symmetric(9, 5))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        design::semibold(
                                            "WORKING ASSUMPTIONS [UNVERIFIED]",
                                            10.5_f32,
                                        )
                                        .color(amb_ink),
                                    );
                                    ui.add_space(2.0_f32);
                                    for item in assumptions.iter().filter_map(Value::as_str) {
                                        ui.horizontal_top(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            ui.label(RichText::new("•").color(amb_ink));
                                            ui.vertical(|ui| {
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                scoped_markdown(ui, item, 13.0_f32);
                                            });
                                        });
                                    }
                                });
                        }
                        if !evidence.is_empty() {
                            ui.add_space(2.5_f32);
                            eyebrow(ui, "Evidence");
                            ui.horizontal_wrapped(|ui| {
                                for ev in evidence.iter().filter_map(Value::as_str).take(6) {
                                    let display =
                                        resolve_asset_name(&board.asset_names, ev).unwrap_or(ev);
                                    if ui
                                        .small_button(format!("{} ↗", excerpt(display, 34)))
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(ev)
                                        .clicked()
                                    {
                                        action = Some(Action::Inspect(ev.into()));
                                    }
                                }
                            });
                        }
                    });
                });
            });
        });
    design::specimen_card_chrome(
        ui.painter(),
        rendered.response.rect,
        8.0_f32,
        None,
        palette,
        dark,
    );
    let r = rendered.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(r.left() + 1.0_f32, r.top() + 5.0_f32),
            egui::pos2(r.left() + 4.0_f32, r.bottom() - 5.0_f32),
        ),
        1.5_f32,
        status_ink,
    );
    action
}
