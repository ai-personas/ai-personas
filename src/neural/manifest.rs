//! Canonical Ten Studio Box Labels deployment manifest (`studio-box-labels-v1`).
//!
//! Declares openly what this runtime guarantees, how it is wired, and—when a
//! live read-only SQLite connection is supplied—its current non-secret
//! operational state. Raw credentials, tokens, API keys, cookies, key-file
//! contents, and private seed prose are strictly excluded.

use super::{
    context, failure, is_sha256_hex,
    protocol::{Persona, PersonaOrigin},
    runner::Config,
    store, tools, Result,
};
use crate::{
    colab_cli, local_llm,
    persona_model::{FeatureContract, ModelPackage},
    provider::AccessMode,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Canonical manifest schema identifier.
pub const SCHEMA: &str = "studio-box-labels-v1";

/// Canonical SQLite workspace storage format identifier.
pub const STORE_FORMAT: &str = "neural-runtime-v3";

/// Build the canonical Ten Studio Box Labels manifest.
///
/// - When `db` is `Some`, inspects the SQLite workspace read-only to include
///   live configured routes, models, efforts, SHA-256 account digests (never
///   raw secrets), PRAGMA durability state, active control counts, and record
///   summaries.
/// - When `db` is `None`, emits the full static deployment declaration with
///   live inspection fields marked `null` / `workspace_inspected: false`.
pub fn build(db: Option<&Connection>, root: Option<&Path>) -> Result<Value> {
    let contract = FeatureContract::standard();
    let contract_digest = contract.digest().map_err(failure)?;
    let vault_enabled = super::vault::default_vault_dir().is_some();
    let vault_summaries = super::vault::list_summaries();

    let live = db
        .map(|conn| collect_live_state(conn, &contract, vault_enabled, &vault_summaries))
        .transpose()?;

    let inputs: Vec<Value> = contract
        .inputs
        .iter()
        .map(|axis| json!({"id": axis.id, "meaning": axis.meaning}))
        .collect();
    let outputs: Vec<Value> = contract
        .outputs
        .iter()
        .map(|axis| json!({"id": axis.id, "meaning": axis.meaning}))
        .collect();

    let supported_access_modes: Vec<Value> = AccessMode::ALL
        .into_iter()
        .map(|mode| {
            json!({
                "mode": mode,
                "destination": mode.destination(),
                "transport_profile": mode.profile(),
                "default_endpoint": mode.endpoint(),
            })
        })
        .collect();

    let recovery_contract_sha256 = crate::store::sha256_bytes(context::RECOVERY_CONTRACT.as_bytes());

    let label_1_character_compass = json!({
        "label_number": 1,
        "title": "Character compass interface",
        "feature_contract_version": contract.version,
        "feature_contract_digest": contract_digest,
        "input_count": contract.inputs.len(),
        "input_encoding": "(value, known) pairs; omitted or null inputs encode as (0.0, 0.0)",
        "inputs": inputs,
        "output_count": contract.outputs.len(),
        "output_range": [-1.0, 1.0],
        "outputs": outputs,
        "forward_equations": {
            "hidden": "h = ReLU(Uv + c)",
            "output": "y = tanh(b + Wv + Vh)",
        },
        "topology": "sparse 18x2 -> hidden_units (ReLU) + direct -> 12 (tanh)",
        "upstream_inclination_projection": true,
        "separate_wrapper_and_numerical_digests": true,
        "wrapper_digest_scope": "canonical ModelPackage JSON (owner, contract, predecessor, hidden_units, parameters, intent, evidence)",
        "numerical_digest_scope": "persona-numerics-v1: (contract, hidden_units, sorted nonzero parameter coordinates and IEEE-754 f64 bit patterns)",
        "private_single_owner_weights": true,
        "automatic_background_weight_mutation": false,
        "gradient_optimizer_or_decay_timers": false,
        "live_personas": live.as_ref().map(|s| &s.compass_summary),
    });

    let label_2_direct_provider = json!({
        "label_number": 2,
        "title": "Direct reasoning provider",
        "codex_cli_orchestrator_in_reasoning_path": false,
        "auth_helper_outside_generation": true,
        "inclinations_supplied_upstream_before_reasoning": true,
        "supported_access_modes": supported_access_modes,
        "secret_redaction_policy": "account_sha256_only_never_raw_secrets_or_tokens",
        "provider_identity_limits": "Model IDs, reasoning efforts, and account SHA-256 digests bind to recorded provider receipts; digests identify historical evidence without guaranteeing immutable remote provider weights or future availability.",
        "live_configuration": live.as_ref().map(|s| &s.provider_summary),
    });

    let label_3_persistence = json!({
        "label_number": 3,
        "title": "Persistence & atomic recovery",
        "storage_engine": "sqlite",
        "store_format": STORE_FORMAT,
        "journal_mode_required": "WAL",
        "synchronous_contract": "FULL",
        "single_decision_authority_index": "one_decision_authority ON invocations(actor) WHERE state IN ('prepared','dispatched','responded')",
        "byte_exact_version_binding": true,
        "atomic_five_plus_one_gate": true,
        "partial_or_malformed_response_adopted": false,
        "synthetic_no_change_on_failure": false,
        "durable_outbox_table": "outbox",
        "outbox_committed_before_dispatch": true,
        "external_effects_chained_same_turn": false,
        "recovery_lanes": {
            "lane_a": {
                "name": "confirmed_reality",
                "policy": "Observed stdout, stderr, exit status, or explicit error is recorded verbatim onto the next workbench."
            },
            "lane_b": {
                "name": "pre_dispatch_failure",
                "policy": "Timeout, capacity refusal, or cut stream before dispatch commits zero state or outbox mutations and zero synthetic no-change records."
            },
            "lane_c": {
                "name": "uncertain_outside_effect",
                "policy": "Post-dispatch crash preserves promises and sleeping stops, records uncertain state distinct from prepared/unattempted/failed/completed, and checks the destination and retained receipts before any retry."
            }
        },
        "destination_check_before_lane_c_retry": true,
        "blind_replay_after_crash": false,
        "host_persona_vault": {
            "storage_scope": "host_global_per_user",
            "schema": super::vault::VAULT_ENTRY_SCHEMA,
            "enabled": vault_enabled,
            "outside_workspace_sqlite": true,
            "erased_by_workspace_erasure": false,
            "persisted_fields": [
                "persona_id",
                "label",
                "seed",
                "seed_author",
                "seed_sha256",
                "epoch",
                "workspace_epoch",
                "wrapper_digest",
                "numerical_digest",
                "ancestor_numerical_digests",
                "package",
                "updated_unix",
                "source_workspace",
                "last_transition",
                "last_reason"
            ],
            "disable_env_var": "AI_PERSONAS_VAULT_DIR=off",
            "vault_entries_total": vault_summaries.len(),
        },
        "live_persistence": live.as_ref().map(|s| &s.persistence_summary),
    });

    let label_4_execution = json!({
        "label_number": 4,
        "title": "Execution & live controls",
        "working_directory_provenance_recorded": true,
        "stale_os_pids_trusted_post_reboot": false,
        "background_job_tracking": "Retained job records verify process identity rather than trusting stale OS PIDs across reboots.",
        "live_control_states": ["running", "paused", "canceled"],
        "live_control_scopes": ["global", "admission", "work:<id>", "persona:<id>"],
        "instant_pause_cancel_stop": true,
        "control_changes_wake_sleeping_stops": false,
        "host_tool_catalog_count": tools::NAMES.len(),
        "workspace_optimistic_concurrency": "expected_sha256 verified on workspace.write and workspace.edit",
        "live_execution": live.as_ref().map(|s| &s.execution_summary),
    });

    let label_5_workbench = json!({
        "label_number": 5,
        "title": "Clear-workbench assembly",
        "recessed_trays": [
            "tray_1_compass",
            "tray_2_commission",
            "tray_3_chosen_pages",
            "tray_4_receipt"
        ],
        "epoch_static_prefix_separated": true,
        "search_mechanisms": ["lexical", "regex"],
        "hidden_vector_db": false,
        "hidden_semantic_picker": false,
        "bulk_tool_warehouse_dumped_into_prompt": false,
        "core_discovery_tools": context::CORE_DISCOVERY_TOOLS,
        "byte_exact_slices": true,
        "disk_freshness_checked_on_open_files": true,
        "inline_pegboard_warnings_on_asset_reads": true,
        "zero_scissors_capacity_recovery": true,
        "recovery_contract": {
            "name": "RECOVERY_CONTRACT",
            "present": !context::RECOVERY_CONTRACT.is_empty(),
            "bytes": context::RECOVERY_CONTRACT.len(),
            "sha256": recovery_contract_sha256,
            "silent_truncation": false,
            "image_downsampling": false,
            "stub_counts_as_read": false,
        },
    });

    let label_6_experience = json!({
        "label_number": 6,
        "title": "Lifetime experience continuity",
        "single_event_deduplication": true,
        "epistemic_source_types": [
            "observed_outcomes",
            "attributed_claims",
            "persona_interpretations",
            "off_stage_comparisons",
            "imported_records"
        ],
        "development_items_scope": "identity_level_task_surviving",
        "development_revisit_triggers": [
            "at_unix",
            "on_events",
            "concrete_condition",
            "searchable_via_development_search"
        ],
        "late_reviews_non_revisionist": true,
        "late_review_policy": "Late user reviews, asset feedback, and post-issue delivery postcards append as dated attributed events linked to exact prior revisions without rewriting historical snapshots or verdicts.",
        "host_authored_morals_in_diary": false,
        "edit_counts_equated_with_maturation": false,
        "live_experience": live.as_ref().map(|s| &s.experience_summary),
    });

    let label_7_assessment = json!({
        "label_number": 7,
        "title": "Off-stage comparison setup",
        "assessment_tool": "persona.assess",
        "matched_blind_twin_evaluation": true,
        "live_tool_or_ledger_authority": false,
        "blind_twin_version_labels_hidden": true,
        "counterexample_and_probe_capture": true,
        "explicit_scope_limits_recorded": true,
        "single_maturity_score": false,
        "supported_scientific_verdicts": [
            "supported_benefit",
            "no_effect",
            "regression",
            "insufficient_opportunity",
            "missing_evidence",
            "unrun"
        ],
        "adoption_requires_observed_full_evidence": true,
        "adoption_runs_operation_free_with_atomic_cache_flush": true,
        "live_assessment": live.as_ref().map(|s| &s.assessment_summary),
    });

    let label_8_observability = json!({
        "label_number": 8,
        "title": "Observability & full cost meter",
        "live_weight_inspection": true,
        "literal_coordinate_diff_inspection": true,
        "tamper_evident_character_use_receipts": true,
        "provider_input_and_output_receipts": true,
        "handoff_and_review_gap_inspection": true,
        "separate_cost_ledgers": ["bytes", "tokens", "wall_clock_ms", "billed_usd"],
        "unmeasured_metric_sentinel": "unknown",
        "unmeasured_reported_as_zero": false,
        "meters_failed_calls_retries_and_assessments": true,
        "artificial_turn_quotas": false,
        "mandatory_edit_schedules": false,
        "live_observability": live.as_ref().map(|s| &s.observability_summary),
    });

    let label_9_migration = json!({
        "label_number": 9,
        "title": "Truthful migration policy",
        "supported_persona_origins": ["fresh_seed", "imported_prose", "imported_compass"],
        "imported_prose_policy": {
            "origin_variant": "ImportedProse",
            "initial_compass": "explicit_persona_authored_E1",
            "bio_retired_to_origin_archive": true,
            "ghost_second_system_prompt": false,
        },
        "imported_compass_policy": {
            "origin_variant": "ImportedCompass",
            "preserves_exact_weights": true,
            "preserves_separate_wrapper_and_numerical_digests": true,
            "retains_attribution_and_source": true,
        },
        "host_persona_vault_policy": {
            "enabled": vault_enabled,
            "schema": super::vault::VAULT_ENTRY_SCHEMA,
            "cross_workspace_reuse_flag": "--reuse-vault",
            "seed_sha256_checked_on_reuse": true,
            "retains_attribution_and_vault_epoch": true,
            "workspace_local_epoch_starts_at_1": true,
            "fresh_live_proof_required": true,
        },
        "missing_historical_metrics_representation": "unknown",
        "synthetic_backfilled_comparisons_blocked": true,
        "preserves_open_promises_and_commitments": true,
        "preserves_unresolved_lane_c_checks": true,
        "preserves_sleeping_stops": true,
        "upgrade_wakes_stopped_participations": false,
        "fresh_live_proof_required_after_import_or_swap": true,
        "live_migration": live.as_ref().map(|s| &s.migration_summary),
    });

    let label_10_governance = json!({
        "label_number": 10,
        "title": "Governance, sharing & privacy",
        "community_pegboard": {
            "private_weights_shared_on_pegboard": false,
            "lineage_tracked_via_adapted_from_and_revisions": true,
            "enduring_warnings_attached_inline_until_resolved": true,
            "warning_kinds": ["warning", "note", "resolved"],
            "aborted_turn_strips_active_warning": false,
        },
        "export_borders": {
            "portable_delivery_export_manifest": "manifest.json",
            "quality_verified_by_export": false,
            "secret_scanning_at_export_border": true,
            "credential_redaction_in_receipts_and_logs": true,
            "noclobber_atomic_directory_publish": true,
        },
        "erasure_honesty": {
            "local_only_erasure_reported_honestly": true,
            "remote_copy_clawback": false,
            "host_global_persona_vault_erased_by_workspace_erasure": false,
            "host_global_persona_vault_disclosed_on_erasure": true,
        },
        "host_persona_vault_privacy": {
            "enabled": vault_enabled,
            "persists_outside_workspace_state_root": true,
            "stores_seed_prose_and_weights_on_host": true,
            "suppressed_when_confidential_workspace": true,
            "disable_env_var": "AI_PERSONAS_VAULT_DIR=off",
        },
        "live_governance": live.as_ref().map(|s| &s.governance_summary),
    });

    Ok(json!({
        "schema": SCHEMA,
        "runtime_version": env!("CARGO_PKG_VERSION"),
        "store_format": STORE_FORMAT,
        "workspace_inspected": db.is_some(),
        "workspace_root": root.map(|p| p.display().to_string()),
        "box_labels": {
            "character_compass_interface": label_1_character_compass,
            "direct_reasoning_provider": label_2_direct_provider,
            "persistence_and_atomic_recovery": label_3_persistence,
            "execution_and_live_controls": label_4_execution,
            "clear_workbench_assembly": label_5_workbench,
            "lifetime_experience_continuity": label_6_experience,
            "off_stage_comparison_setup": label_7_assessment,
            "observability_and_full_cost_meter": label_8_observability,
            "truthful_migration_policy": label_9_migration,
            "governance_sharing_and_privacy": label_10_governance,
        }
    }))
}

struct LiveState {
    compass_summary: Value,
    provider_summary: Value,
    persistence_summary: Value,
    execution_summary: Value,
    experience_summary: Value,
    assessment_summary: Value,
    observability_summary: Value,
    migration_summary: Value,
    governance_summary: Value,
}

fn collect_live_state(
    db: &Connection,
    contract: &FeatureContract,
    vault_enabled: bool,
    vault_summaries: &BTreeMap<String, super::vault::VaultSummary>,
) -> Result<LiveState> {
    let runtime_config_rec = store::head(db, "config", "runtime")?;
    let parsed_config: Option<Config> = runtime_config_rec
        .as_ref()
        .and_then(|r| serde_json::from_value::<Config>(r.body.clone()).ok());
    let working_directory: Option<String> = parsed_config
        .as_ref()
        .map(|c| c.working_directory.display().to_string())
        .or_else(|| {
            runtime_config_rec
                .as_ref()
                .and_then(|r| r.body["working_directory"].as_str().map(str::to_owned))
        });

    let runtime_route = describe_runtime_route(parsed_config.as_ref());

    // Inspect persona records strictly via non-secret whitelisted fields.
    let persona_records = store::list(db, "persona")?;
    let mut active_personas = 0usize;
    let mut bootstrap_personas = 0usize;
    let mut retired_personas = 0usize;
    let mut distinct_models = BTreeSet::<String>::new();
    let mut distinct_weights = BTreeSet::<String>::new();
    let mut configured_modes = BTreeSet::<String>::new();
    let mut configured_provider_models = BTreeSet::<String>::new();
    let mut configured_efforts = BTreeSet::<String>::new();
    let mut configured_account_sha256s = BTreeSet::<String>::new();
    let mut origin_counts = BTreeMap::<&'static str, usize>::new();
    origin_counts.insert("fresh_seed", 0);
    origin_counts.insert("imported_prose", 0);
    origin_counts.insert("imported_compass", 0);
    let mut persona_routes = Vec::with_capacity(persona_records.len());
    let mut persona_maturity = Vec::with_capacity(persona_records.len());
    let mut matching_vault_personas = Vec::<String>::new();

    for rec in &persona_records {
        if let Ok(persona) = serde_json::from_value::<Persona>(rec.body.clone()) {
            let mut active_weight_digest: Option<String> = None;
            let active_model_digest = persona
                .model
                .as_deref()
                .filter(|d| is_sha256_hex(d))
                .map(str::to_owned);
            if persona.lifecycle == "retired" {
                retired_personas += 1;
            } else if persona.model.is_some() {
                active_personas += 1;
                if let Some(model_digest) = active_model_digest.as_deref() {
                    if let Ok(package) = store::object::<ModelPackage>(db, model_digest) {
                        if let Ok(weight_digest) = package.numerical_digest(contract) {
                            distinct_weights.insert(weight_digest.clone());
                            active_weight_digest = Some(weight_digest);
                        }
                    }
                    distinct_models.insert(model_digest.to_owned());
                }
            } else {
                bootstrap_personas += 1;
            }
            let origin_key = match &persona.origin {
                PersonaOrigin::FreshSeed => "fresh_seed",
                PersonaOrigin::ImportedProse { .. } => "imported_prose",
                PersonaOrigin::ImportedCompass { .. } => "imported_compass",
            };
            *origin_counts.entry(origin_key).or_insert(0) += 1;

            let vault_status = match vault_summaries.get(&persona.id) {
                Some(summary) => {
                    matching_vault_personas.push(persona.id.clone());
                    json!({
                        "present": true,
                        "vault_epoch": summary.epoch,
                        "numerical_digest": summary.numerical_digest,
                        "matches_active_weights": active_weight_digest
                            .as_deref()
                            .is_some_and(|w| w == summary.numerical_digest),
                        "updated_unix": summary.updated_unix,
                    })
                }
                None => json!({
                    "present": false,
                }),
            };
            persona_maturity.push(json!({
                "persona_id": persona.id,
                "lifecycle": persona.lifecycle,
                "origin": origin_key,
                "workspace_epoch": persona.epoch,
                "active_model_digest": active_model_digest,
                "active_weight_digest": active_weight_digest,
                "vault": vault_status,
            }));

            let mode_str = serde_json::to_value(persona.provider.mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| persona.provider.mode.destination().to_owned());
            configured_modes.insert(mode_str);
            if !persona.provider.model.is_empty() {
                configured_provider_models.insert(persona.provider.model.clone());
            }
            if !persona.provider.effort.is_empty() {
                configured_efforts.insert(persona.provider.effort.clone());
            }
            let account_sha256 = is_sha256_hex(&persona.provider.evidence.account_sha256)
                .then(|| persona.provider.evidence.account_sha256.clone());
            if let Some(ref digest) = account_sha256 {
                configured_account_sha256s.insert(digest.clone());
            }

            persona_routes.push(json!({
                "persona_id": persona.id,
                "lifecycle": persona.lifecycle,
                "mode": persona.provider.mode,
                "destination": persona.provider.mode.destination(),
                "transport_profile": persona.provider.evidence.transport_profile,
                "model": persona.provider.model,
                "effort": persona.provider.effort,
                "max_output_tokens": persona.provider.max_output_tokens,
                "account_sha256": account_sha256,
            }));
        } else {
            // Historical persona fallback: read only whitelisted non-secret keys.
            let body = &rec.body;
            let lifecycle = body["lifecycle"].as_str().unwrap_or("unknown");
            let active_model = body["model"].as_str().filter(|d| is_sha256_hex(d));
            let mut active_weight_digest: Option<String> = None;
            if lifecycle == "retired" {
                retired_personas += 1;
            } else if let Some(d) = active_model {
                active_personas += 1;
                if let Ok(package) = store::object::<ModelPackage>(db, d) {
                    if let Ok(weight_digest) = package.numerical_digest(contract) {
                        distinct_weights.insert(weight_digest.clone());
                        active_weight_digest = Some(weight_digest);
                    }
                }
                distinct_models.insert(d.to_owned());
            } else {
                bootstrap_personas += 1;
            }
            let origin_key = match body["origin"]["kind"].as_str() {
                Some("imported_prose") => "imported_prose",
                Some("imported_compass") => "imported_compass",
                _ => "fresh_seed",
            };
            *origin_counts.entry(origin_key).or_insert(0) += 1;

            let vault_status = match vault_summaries.get(&rec.reference.id) {
                Some(summary) => {
                    matching_vault_personas.push(rec.reference.id.clone());
                    json!({
                        "present": true,
                        "vault_epoch": summary.epoch,
                        "numerical_digest": summary.numerical_digest,
                        "matches_active_weights": active_weight_digest
                            .as_deref()
                            .is_some_and(|w| w == summary.numerical_digest),
                        "updated_unix": summary.updated_unix,
                    })
                }
                None => json!({
                    "present": false,
                }),
            };
            persona_maturity.push(json!({
                "persona_id": rec.reference.id,
                "lifecycle": lifecycle,
                "origin": origin_key,
                "workspace_epoch": body["epoch"].as_u64(),
                "active_model_digest": active_model,
                "active_weight_digest": active_weight_digest,
                "vault": vault_status,
            }));

            let mode_val = body["provider"]["mode"].as_str();
            if let Some(m) = mode_val {
                configured_modes.insert(m.to_owned());
            }
            let model_val = body["provider"]["model"].as_str();
            if let Some(m) = model_val.filter(|s| !s.is_empty()) {
                configured_provider_models.insert(m.to_owned());
            }
            let effort_val = body["provider"]["effort"].as_str();
            if let Some(e) = effort_val.filter(|s| !s.is_empty()) {
                configured_efforts.insert(e.to_owned());
            }
            let account_sha256 = body["provider"]["evidence"]["account_sha256"]
                .as_str()
                .filter(|d| is_sha256_hex(d))
                .map(str::to_owned);
            if let Some(ref digest) = account_sha256 {
                configured_account_sha256s.insert(digest.clone());
            }

            persona_routes.push(json!({
                "persona_id": rec.reference.id,
                "lifecycle": lifecycle,
                "mode": mode_val,
                "transport_profile": body["provider"]["evidence"]["transport_profile"].as_str(),
                "model": model_val,
                "effort": effort_val,
                "max_output_tokens": body["provider"]["max_output_tokens"].as_u64(),
                "account_sha256": account_sha256,
            }));
        }
    }

    // Live SQLite durability PRAGMAs & table/index verification.
    let journal_mode: String = db
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap_or_else(|_| "unknown".to_owned());
    let synchronous_code: Option<i64> = db
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .optional()?;
    let synchronous_mode = match synchronous_code {
        Some(0) => "OFF",
        Some(1) => "NORMAL",
        Some(2) => "FULL",
        Some(3) => "EXTRA",
        _ => "unknown",
    };
    let foreign_keys: bool = db
        .query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))
        .map(|v| v != 0)
        .unwrap_or(false);
    let trusted_schema: bool = db
        .query_row("PRAGMA trusted_schema", [], |r| r.get::<_, i64>(0))
        .map(|v| v != 0)
        .unwrap_or(false);
    let has_one_decision_authority: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='one_decision_authority')",
        [],
        |r| r.get(0),
    )?;

    let invocation_counts = group_counts(db, "SELECT state, COUNT(*) FROM invocations GROUP BY state")?;
    let outbox_counts = group_counts(db, "SELECT state, COUNT(*) FROM outbox GROUP BY state")?;
    let uncertain_outbox_count = outbox_counts.get("uncertain").copied().unwrap_or(0);
    let uncertain_invocation_count: i64 = db.query_row(
        "SELECT COUNT(*) FROM invocations WHERE state = 'uncertain'",
        [],
        |r| r.get(0),
    )?;

    // Controls (sanitized: scope, state, revision, updated only).
    let controls: Vec<Value> = {
        let mut stmt = db.prepare(
            "SELECT scope, state, revision, updated FROM controls ORDER BY scope",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "scope": r.get::<_, String>(0)?,
                    "state": r.get::<_, String>(1)?,
                    "revision": r.get::<_, i64>(2)?,
                    "updated": r.get::<_, i64>(3)?,
                }))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    // Participation sleeping stops count (single SQL aggregate, avoiding N+1 loads).
    let (total_participations, sleeping_stops): (i64, i64) = db.query_row(
        "SELECT
             COUNT(*),
             COALESCE(SUM(CASE
                 WHEN json_valid(CAST(o.bytes AS TEXT))
                  AND json_extract(CAST(o.bytes AS TEXT), '$.continuation.kind') = 'stop'
                  AND json_extract(CAST(o.bytes AS TEXT), '$.pending_resume') IS NULL
                 THEN 1 ELSE 0 END), 0)
         FROM heads h
         JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'participation'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    // Development items (open vs closed) & relationships & events.
    let event_count: i64 = db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
    let (total_development_items, closed_development_items): (i64, i64) = db.query_row(
        "SELECT
             COUNT(*),
             COALESCE(SUM(CASE
                 WHEN json_valid(CAST(o.bytes AS TEXT))
                  AND json_extract(CAST(o.bytes AS TEXT), '$.interpretation.disposition') IN ('closed_no_change', 'rejected')
                 THEN 1 ELSE 0 END), 0)
         FROM heads h
         JOIN objects o ON o.digest = h.digest
         WHERE h.kind = 'development'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let open_development_items = total_development_items.saturating_sub(closed_development_items);
    let relationship_count = count_heads(db, "relationship")?;

    // Assessments & candidates.
    let assessment_count = count_heads(db, "assessment")?;
    let candidate_count = count_heads(db, "candidate")?;

    // Character use & provider output records.
    let character_use_count = count_heads(db, "character_use")?;
    let provider_output_count: i64 =
        db.query_row("SELECT COUNT(*) FROM provider_outputs", [], |r| r.get(0))?;

    // Active Pegboard warnings & deliveries.
    let (active_pegboard_warnings, resolved_pegboard_warnings) = count_pegboard_warnings(db)?;
    let delivery_count = count_heads(db, "delivery")?;

    Ok(LiveState {
        compass_summary: json!({
            "total": persona_records.len(),
            "active": active_personas,
            "bootstrap": bootstrap_personas,
            "retired": retired_personas,
            "distinct_active_model_digests": distinct_models.len(),
            "distinct_active_weight_digests": distinct_weights.len(),
            "personas": &persona_maturity,
        }),
        provider_summary: json!({
            "runtime_route": runtime_route,
            "configured_modes": configured_modes,
            "configured_models": configured_provider_models,
            "configured_efforts": configured_efforts,
            "configured_account_sha256s": configured_account_sha256s,
            "personas": persona_routes,
        }),
        persistence_summary: json!({
            "journal_mode": journal_mode,
            "synchronous": synchronous_mode,
            "foreign_keys": foreign_keys,
            "trusted_schema": trusted_schema,
            "one_decision_authority_index_present": has_one_decision_authority,
            "invocations_by_state": invocation_counts,
            "outbox_by_state": outbox_counts,
            "uncertain_outside_effects": uncertain_outbox_count,
            "host_persona_vault_enabled": vault_enabled,
            "host_persona_vault_entries_total": vault_summaries.len(),
            "workspace_personas_present_in_vault": matching_vault_personas.len(),
        }),
        execution_summary: json!({
            "working_directory": working_directory,
            "controls": controls,
        }),
        experience_summary: json!({
            "events_total": event_count,
            "open_development_items": open_development_items,
            "closed_development_items": closed_development_items,
            "relationship_notes_total": relationship_count,
        }),
        assessment_summary: json!({
            "assessments_total": assessment_count,
            "candidates_total": candidate_count,
        }),
        observability_summary: json!({
            "character_use_receipts_total": character_use_count,
            "provider_outputs_retained_total": provider_output_count,
        }),
        migration_summary: json!({
            "personas_by_origin": origin_counts,
            "personas": persona_maturity,
            "host_persona_vault_enabled": vault_enabled,
            "host_persona_vault_entries_total": vault_summaries.len(),
            "workspace_personas_in_vault": matching_vault_personas.len(),
            "participations_total": total_participations,
            "sleeping_stops_preserved": sleeping_stops,
            "unresolved_lane_c_invocations": uncertain_invocation_count,
            "unresolved_lane_c_outbox_entries": uncertain_outbox_count,
        }),
        governance_summary: json!({
            "confidential_workspace": parsed_config.as_ref().is_some_and(|c| c.confidential_workspace),
            "host_persona_vault_enabled": vault_enabled,
            "host_persona_vault_matching_personas": matching_vault_personas,
            "active_pegboard_warnings": active_pegboard_warnings,
            "resolved_pegboard_warnings": resolved_pegboard_warnings,
            "issued_deliveries_total": delivery_count,
        }),
    })
}

/// Describe the workspace-level configured provider route without exposing any
/// secret file paths, auth-home directories, credentials, or tokens.
fn describe_runtime_route(config: Option<&Config>) -> Value {
    let Some(cfg) = config else {
        return json!({"kind": "unconfigured"});
    };
    if let Some(local) = cfg.local_llm.as_ref() {
        let safe_base = local_llm::normalize_loopback_endpoint_base(&local.endpoint_base).ok();
        return json!({
            "kind": "local_llm",
            "endpoint_base": safe_base,
            "hf_repo": local.hf_repo,
            "hf_file": local.hf_file,
        });
    }
    if let Some(colab) = cfg.colab_cli.as_ref() {
        let safe_base = colab_cli::normalize_colab_endpoint_base(&colab.endpoint_base).ok();
        return json!({
            "kind": "colab_cli",
            "endpoint_base": safe_base,
            "accelerator": colab.accelerator,
            "high_mem": colab.high_mem,
            "engine": colab.engine,
            "auth_mode": colab.auth_mode,
            "hf_repo": colab.hf_repo,
            "hf_file": colab.hf_file,
        });
    }
    if let Some(acp) = cfg.acp_cli.as_ref() {
        return json!({
            "kind": "acp_cli",
            "configured": true,
            "agent": acp.agent,
            "model": acp.model,
        });
    }
    if let Some(remote) = cfg.remote_endpoint.as_ref() {
        let safe_base = crate::provider::capability_probe::normalize_remote_endpoint_base(
            &remote.endpoint_base,
        )
        .ok()
        .map(|url| crate::secret_hygiene::strip_url_userinfo(&url).unwrap_or(url));
        let auth_source = if remote.key_file.is_some() {
            "key_file"
        } else if remote.api_key_env.is_some() {
            "env"
        } else {
            "none"
        };
        return json!({
            "kind": "remote_endpoint",
            "configured": true,
            "endpoint_base": safe_base,
            "auth_source": auth_source,
            "custom_header_count": remote.custom_headers.len(),
        });
    }
    if cfg.auth_route.is_some() {
        return json!({
            "kind": "oauth_auth_helper",
            "configured": true,
            "codex_cli_orchestrator_in_reasoning_path": false,
        });
    }
    if cfg.platform_key_file.is_some() {
        return json!({
            "kind": "platform_api_key_file",
            "configured": true,
        });
    }
    if cfg.openrouter_key_file.is_some() {
        return json!({
            "kind": "openrouter_api_key_file",
            "configured": true,
        });
    }
    if cfg.anthropic_key_file.is_some() {
        return json!({
            "kind": "anthropic_api_key_file",
            "configured": true,
        });
    }
    if cfg.gemini_key_file.is_some() {
        return json!({
            "kind": "gemini_api_key_file",
            "configured": true,
        });
    }
    json!({"kind": "env_or_per_persona"})
}

fn group_counts(db: &Connection, sql: &str) -> Result<BTreeMap<String, i64>> {
    let mut stmt = db.prepare(sql)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
    Ok(rows)
}

fn count_heads(db: &Connection, kind: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM heads WHERE kind=?1",
        [kind],
        |r| r.get(0),
    )?)
}

fn count_pegboard_warnings(db: &Connection) -> Result<(usize, usize)> {
    let mut stmt = db.prepare(
        "SELECT v.id, v.revision, v.digest, o.bytes
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'asset_feedback'
           AND json_valid(CAST(o.bytes AS TEXT))
         ORDER BY v.rowid ASC",
    )?;
    let rows: Vec<(String, i64, String, Vec<u8>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut warning_refs = BTreeSet::<String>::new();
    let mut resolved_refs = BTreeSet::<String>::new();
    for (id, revision, digest, bytes) in rows {
        let Ok(report) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        match report["kind"].as_str() {
            Some("warning") => {
                let handle = store::Reference {
                    kind: "asset_feedback".into(),
                    id,
                    revision,
                    digest,
                }
                .handle();
                warning_refs.insert(handle);
            }
            Some("resolved") => {
                if let Some(target) = report["reply_to"].as_str() {
                    resolved_refs.insert(target.to_owned());
                }
            }
            _ => {}
        }
    }
    let resolved_count = warning_refs
        .iter()
        .filter(|r| resolved_refs.contains(*r))
        .count();
    let active_count = warning_refs.len().saturating_sub(resolved_count);
    Ok((active_count, resolved_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn base_config() -> Config {
        Config {
            working_directory: PathBuf::from("/tmp/project"),
            auth_route: None,
            platform_key_file: None,
            openrouter_key_file: None,
            anthropic_key_file: None,
            gemini_key_file: None,
            remote_endpoint: None,
            local_llm: None,
            colab_cli: None,
            acp_cli: None,
            allow_local_proxy_env: false,
            confidential_workspace: false,
            auto_direct_wire_failover_disabled: false,
            elastic_pool_routing: false,
            provider_bindings: BTreeMap::new(),
        }
    }

    #[test]
    fn describe_runtime_route_reports_all_configured_routes_without_leaking_secrets() {
        let mut anthropic_cfg = base_config();
        anthropic_cfg.anthropic_key_file = Some(PathBuf::from("/secret/anthropic.key"));
        let anthropic_desc = describe_runtime_route(Some(&anthropic_cfg));
        assert_eq!(anthropic_desc["kind"], "anthropic_api_key_file");
        assert!(!anthropic_desc.to_string().contains("/secret/anthropic.key"));

        let mut gemini_cfg = base_config();
        gemini_cfg.gemini_key_file = Some(PathBuf::from("/secret/gemini.key"));
        let gemini_desc = describe_runtime_route(Some(&gemini_cfg));
        assert_eq!(gemini_desc["kind"], "gemini_api_key_file");
        assert!(!gemini_desc.to_string().contains("/secret/gemini.key"));

        let mut acp_cfg = base_config();
        acp_cfg.acp_cli = Some(crate::neural::runner::WorkspaceAcpConfig {
            agent: Some("opencode".to_owned()),
            model: Some("default".to_owned()),
        });
        let acp_desc = describe_runtime_route(Some(&acp_cfg));
        assert_eq!(acp_desc["kind"], "acp_cli");
        assert_eq!(acp_desc["agent"], "opencode");

        let mut remote_cfg = base_config();
        let mut headers = BTreeMap::new();
        headers.insert("X-API-Key".to_owned(), "super-secret-header-value".to_owned());
        remote_cfg.remote_endpoint = Some(crate::neural::runner::WorkspaceRemoteEndpointConfig {
            endpoint_base: "https://gpu.example.com/v1".to_owned(),
            key_file: Some(PathBuf::from("/secret/remote.key")),
            api_key_env: None,
            custom_headers: headers,
        });
        let remote_desc = describe_runtime_route(Some(&remote_cfg));
        assert_eq!(remote_desc["kind"], "remote_endpoint");
        assert_eq!(remote_desc["auth_source"], "key_file");
        assert_eq!(remote_desc["custom_header_count"], 1);
        let remote_str = remote_desc.to_string();
        assert!(!remote_str.contains("/secret/remote.key"));
        assert!(!remote_str.contains("super-secret-header-value"));
    }

    struct ManifestVaultEnvGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl ManifestVaultEnvGuard {
        fn set(path: &Path) -> Self {
            let prev = std::env::var_os("AI_PERSONAS_VAULT_DIR");
            std::env::set_var("AI_PERSONAS_VAULT_DIR", path);
            Self { prev }
        }
    }

    impl Drop for ManifestVaultEnvGuard {
        fn drop(&mut self) {
            match self.prev.as_deref() {
                Some(v) => std::env::set_var("AI_PERSONAS_VAULT_DIR", v),
                None => std::env::remove_var("AI_PERSONAS_VAULT_DIR"),
            }
        }
    }

    #[test]
    fn manifest_discloses_host_vault_and_per_persona_epochs_without_leaking_seed_prose() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_dir = dir.path().join("vault");
        let _env = ManifestVaultEnvGuard::set(&vault_dir);

        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: "ada".to_owned(),
            contract: contract.digest().expect("contract digest"),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![crate::persona_model::Parameter {
                tensor: crate::persona_model::Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.5,
            }],
            intent: "manifest test".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let pkg_digest = pkg.digest().expect("pkg digest");
        let secret_seed = "PRIVATE_SEED_PROSE_MUST_NOT_APPEAR_IN_MANIFEST";
        let persona = Persona {
            id: "ada".to_owned(),
            label: "Ada".to_owned(),
            seed: secret_seed.to_owned(),
            seed_author: "operator".to_owned(),
            origin: PersonaOrigin::ImportedCompass {
                package_digest: pkg_digest.clone(),
                source: "persona-vault:ada@E3".to_owned(),
            },
            model: Some(pkg_digest),
            epoch: 1,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        };
        let mut vault_persona = persona.clone();
        vault_persona.epoch = 3;
        super::super::vault::save_adopted_persona(&super::super::vault::VaultAdoptionExport {
            persona: vault_persona,
            package: pkg.clone(),
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("Vault E3".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-vault"),
        })
        .expect("save vault")
        .expect("vault path");

        let ws_root = dir.path().join("ws");
        let st = store::Store::create(&ws_root, |db| {
            store::put(db, &pkg)?;
            store::write(db, "persona", "ada", 0, &persona, None)?;
            Ok(())
        })
        .expect("create store");

        let manifest = build(Some(&st.db), Some(&ws_root)).expect("build manifest");
        let serialized = manifest.to_string();
        assert!(!serialized.contains(secret_seed));

        // Label 3 disclosure
        let label3 = &manifest["box_labels"]["persistence_and_atomic_recovery"];
        assert_eq!(label3["host_persona_vault"]["enabled"], true);
        assert_eq!(label3["host_persona_vault"]["vault_entries_total"], 1);
        assert_eq!(label3["live_persistence"]["workspace_personas_present_in_vault"], 1);

        // Label 9 disclosure & per-persona epoch/vault status
        let label9 = &manifest["box_labels"]["truthful_migration_policy"];
        assert_eq!(label9["host_persona_vault_policy"]["enabled"], true);
        assert_eq!(label9["live_migration"]["workspace_personas_in_vault"], 1);
        let personas = label9["live_migration"]["personas"]
            .as_array()
            .expect("personas array");
        assert_eq!(personas.len(), 1);
        assert_eq!(personas[0]["persona_id"], "ada");
        assert_eq!(personas[0]["workspace_epoch"], 1);
        assert_eq!(personas[0]["vault"]["present"], true);
        assert_eq!(personas[0]["vault"]["vault_epoch"], 3);
        assert_eq!(personas[0]["vault"]["matches_active_weights"], true);

        // Label 10 disclosure
        let label10 = &manifest["box_labels"]["governance_sharing_and_privacy"];
        assert_eq!(
            label10["erasure_honesty"]["host_global_persona_vault_disclosed_on_erasure"],
            true
        );
        assert_eq!(label10["host_persona_vault_privacy"]["enabled"], true);
        assert_eq!(
            label10["live_governance"]["host_persona_vault_matching_personas"],
            json!(["ada"])
        );
    }
}
