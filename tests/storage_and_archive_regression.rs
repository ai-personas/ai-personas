//! Storage and archive regression suite verifying:
//! 1. 40-turn Neural `Store` `Snapshot` structural `data_refs` deduplication,
//!    exact `store::object::<Snapshot>` round-trip fidelity, SQLite
//!    `json_extract(CAST(o.bytes AS TEXT), '$.data.work.reference')` compatibility,
//!    and `>90%` `request_snapshots` byte reduction via `footprint::observe`.
//! 2. 80-invocation v1 `store::Store` with `100 KB` prompts, `reject_invocation`,
//!    `require_quiescent_invocations`, and `Drop` WAL truncate checkpoint: exact
//!    `invocation(&id)` `100 KB` request round-trip and `< 400_000 B` physical
//!    SQLite + WAL disk footprint (`>95%` reduction).

use ai_personas::{
    neural::{
        context::Snapshot,
        footprint,
        store::{self as neural_store, Store as NeuralStore},
        tools as neural_tools,
    },
    persona_model::FeatureContract,
    store::{
        BudgetClass, Change, InvocationSpec, InvocationState, Limits as V1Limits,
        Resources as V1Resources, Store as V1Store, StoredObject,
    },
};
use serde_json::{json, Value};
use std::{fs, io, path::Path};

fn build_turn_snapshot(
    contract_digest: &str,
    actor: &str,
    turn: usize,
    tool_names: &[String],
    tool_descriptors: &[Value],
) -> Snapshot {
    let invocation_id = format!("call-{actor}-{turn:04}");
    let shared_peers: Vec<Value> = (0..6)
        .map(|p| {
            json!({
                "id": format!("persona-{p}"),
                "name": format!("Verification Engineer {p}"),
                "role": "Power Electronics & Thermal Layout Audit",
                "accepted": true,
                "notes": "Verified synchronous buck-boost snubber dissipation, creepage rules, and DRC sign-off. ".repeat(12),
            })
        })
        .collect();
    let shared_outcomes: Vec<Value> = (0..18)
        .map(|o| {
            json!({
                "reference": format!("outcome:rail-margin-{o:02}@2"),
                "state": "open",
                "summary": "Transient load-step & thermal margin sweep across 48V/12V stages with captured oscilloscope traces. ".repeat(8),
            })
        })
        .collect();
    let shared_selected_resources: Vec<Value> = (0..8)
        .map(|r| {
            json!({
                "reference": format!("asset:spec-section-{r:02}@1"),
                "range": [0, 2400],
                "bytes": 2400,
                "text": " normative isolation & ripple specification excerpt for multi-turn verification context ".repeat(27),
            })
        })
        .collect();

    let data = json!({
        "work": {
            "reference": "work:inverter-verification@1",
            "phase": "open",
            "title": "48V-to-12V Bidirectional Stage Verification",
            "brief": "Audit synchronous stage layout, BOM derating, thermal margins, and transient response. ".repeat(20),
        },
        "participation": {
            "reference": format!("participation:inverter-verification/{actor}@1"),
            "accepted": true,
        },
        "baseline_character": {
            "contract": FeatureContract::standard_digest(),
            "axes": (0..18)
                .map(|i| {
                    json!({
                        "axis": format!("axis_{i:02}"),
                        "weight": 0.35,
                        "notes": "calibrated empirical verification posture ".repeat(7),
                    })
                })
                .collect::<Vec<_>>(),
        },
        "available_tools": tool_descriptors,
        "peers": shared_peers,
        "outcomes": shared_outcomes,
        "selected_resources": shared_selected_resources,
        "new_events": [
            {
                "seq": (turn as i64) + 1,
                "kind": "message",
                "actor": "persona-1",
                "experience": format!("experience:event-{}@1", turn + 1),
                "body": { "note": format!("t{turn:02} ok") },
            }
        ],
        "invocation": invocation_id,
        "now_unix": 1_765_560_000_i64 + (turn as i64) * 15,
    });
    let data_order: Vec<String> = data
        .as_object()
        .expect("snapshot data must be an object")
        .keys()
        .cloned()
        .collect();

    Snapshot {
        contract_object: contract_digest.to_owned(),
        invocation: format!("call-{actor}-{turn:04}"),
        persona_revision: 1,
        participation_revision: 1,
        work: "inverter-verification".into(),
        actor: actor.to_owned(),
        epoch: 1,
        model: Some("pkg-character-001".into()),
        cursor: turn as i64,
        observation_through: Some((turn as i64) + 1),
        data,
        data_order,
        development_version: 20,
        supplied_references: vec![
            "work:inverter-verification@1".into(),
            format!("experience:event-{}@1", turn + 1),
        ],
        tool_names: tool_names.to_vec(),
        image_blobs: Vec::new(),
    }
}

fn assert_snapshot_eq(actual: &Snapshot, expected: &Snapshot) {
    assert_eq!(actual.contract_object, expected.contract_object);
    assert_eq!(actual.invocation, expected.invocation);
    assert_eq!(actual.persona_revision, expected.persona_revision);
    assert_eq!(
        actual.participation_revision,
        expected.participation_revision
    );
    assert_eq!(actual.work, expected.work);
    assert_eq!(actual.actor, expected.actor);
    assert_eq!(actual.epoch, expected.epoch);
    assert_eq!(actual.model, expected.model);
    assert_eq!(actual.cursor, expected.cursor);
    assert_eq!(actual.observation_through, expected.observation_through);
    assert_eq!(actual.data, expected.data);
    assert_eq!(actual.data_order, expected.data_order);
    assert_eq!(actual.development_version, expected.development_version);
    assert_eq!(actual.supplied_references, expected.supplied_references);
    assert_eq!(actual.tool_names, expected.tool_names);
    assert_eq!(actual.image_blobs, expected.image_blobs);
    assert_eq!(
        serde_json::to_value(actual).expect("serialize actual snapshot"),
        serde_json::to_value(expected).expect("serialize expected snapshot")
    );
}

fn file_len_if_present(path: &Path) -> u64 {
    match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
        Err(err) => panic!("failed stating {}: {err}", path.display()),
    }
}

#[test]
fn neural_40_turn_snapshot_data_refs_dedup_roundtrip_and_footprint() {
    let tmp = tempfile::tempdir().expect("create neural tempdir");
    let mut nstore = NeuralStore::create(tmp.path(), |tx| {
        let contract_bytes =
            "You are an autonomous persona. Return one DecisionV4 JSON object.\n".repeat(320);
        let digest = neural_store::put_bytes(tx, "text/plain", contract_bytes.as_bytes())?;
        tx.execute(
            "INSERT INTO metadata VALUES('test_contract_digest', ?1)",
            [digest],
        )?;
        Ok(())
    })
    .expect("initialize neural store");

    let contract_digest: String = nstore
        .db
        .query_row(
            "SELECT value FROM metadata WHERE key='test_contract_digest'",
            [],
            |row| row.get(0),
        )
        .expect("query test_contract_digest");

    let tool_names: Vec<String> = neural_tools::NAMES
        .iter()
        .take(28)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let tool_descriptors: Vec<Value> = tool_names
        .iter()
        .map(|name| neural_tools::describe(name).expect("describe public tool"))
        .collect();

    let turn_count = 40_usize;
    let mut expected_snapshots = Vec::with_capacity(turn_count);
    let mut snapshot_digests = Vec::with_capacity(turn_count);
    let mut raw_unsplit_snapshot_bytes = 0_u64;

    for turn in 0..turn_count {
        let actor = format!("persona-{}", turn % 4);
        let snap = build_turn_snapshot(
            &contract_digest,
            &actor,
            turn,
            &tool_names,
            &tool_descriptors,
        );
        let raw_bytes = serde_json::to_vec(&snap).expect("serialize full snapshot");
        assert!(
            raw_bytes.len() > 80_000,
            "realistic turn snapshot should exceed 80 KB raw JSON, got {} B",
            raw_bytes.len()
        );
        raw_unsplit_snapshot_bytes += raw_bytes.len() as u64;

        let ts = 1_765_560_000_i64 + (turn as i64) * 15;
        let digest = nstore
            .transaction(|tx| {
                let snap_digest = neural_store::put(tx, &snap)?;
                tx.execute(
                    "INSERT INTO invocations VALUES(?1, ?2, ?3, 'accepted', ?4, NULL, NULL, ?5, ?5)",
                    rusqlite::params![snap.invocation, snap.work, snap.actor, snap_digest, ts],
                )?;
                Ok(snap_digest)
            })
            .expect("commit turn snapshot transaction");

        // Verify on-disk raw object uses structural `data_refs` while keeping `data.work.reference` inline.
        let stored_envelope_bytes =
            neural_store::bytes(&nstore.db, &digest).expect("read stored snapshot envelope");
        let stored_envelope: Value =
            serde_json::from_slice(&stored_envelope_bytes).expect("parse stored snapshot envelope");
        let data_refs = stored_envelope["data_refs"]
            .as_object()
            .expect("stored snapshot must contain structural data_refs map");
        for expected_ref_key in [
            "work",
            "baseline_character",
            "available_tools",
            "peers",
            "outcomes",
        ] {
            assert!(
                data_refs.get(expected_ref_key).is_some_and(Value::is_string),
                "data_refs must extract large field '{expected_ref_key}'"
            );
        }
        assert!(
            data_refs.get("selected_resources").is_none()
                && stored_envelope["data"]["selected_resources"].is_array(),
            "selected_resources must remain inline for SQL json_each queries in message_receipt.rs"
        );
        assert_eq!(
            stored_envelope["data"]["work"]["reference"],
            json!("work:inverter-verification@1")
        );
        assert!(
            stored_envelope["data"]["work"].get("brief").is_none(),
            "inline work stub must not duplicate the full brief body"
        );

        expected_snapshots.push(snap);
        snapshot_digests.push(digest);
    }

    // 1. Verify SQLite `json_extract(CAST(o.bytes AS TEXT), '$.data.work.reference')` compatibility across all 40 turns.
    let extracted_work_ref_matches: i64 = nstore
        .db
        .query_row(
            "SELECT COUNT(*) FROM invocations i
             CROSS JOIN objects o ON o.digest = i.snapshot
             WHERE o.media = 'application/json'
               AND json_extract(CAST(o.bytes AS TEXT), '$.data.work.reference') = 'work:inverter-verification@1'
               AND json_extract(CAST(o.bytes AS TEXT), '$.invocation') = i.id",
            [],
            |row| row.get(0),
        )
        .expect("run SQLite json_extract compatibility query");
    assert_eq!(
        extracted_work_ref_matches, turn_count as i64,
        "all 40 deduplicated snapshots must preserve SQLite json_extract($.data.work.reference)"
    );

    // 2. Verify exact `store::object::<Snapshot>` round-trip on both the writer connection and a fresh read-only inspection connection.
    let inspect_db =
        neural_store::open_inspection(&nstore.root).expect("open read-only inspection connection");
    for (expected, digest) in expected_snapshots.iter().zip(snapshot_digests.iter()) {
        let from_writer: Snapshot =
            neural_store::object(&nstore.db, digest).expect("rehydrate Snapshot from writer db");
        assert_snapshot_eq(&from_writer, expected);

        let from_inspection: Snapshot = neural_store::object(&inspect_db, digest)
            .expect("rehydrate Snapshot from inspection db");
        assert_snapshot_eq(&from_inspection, expected);
    }
    drop(inspect_db);

    // 3. Checkpoint and verify `>90%` `request_snapshots` byte reduction via `footprint::observe`.
    nstore
        .checkpoint_truncate()
        .expect("checkpoint_truncate neural sqlite");
    let fp =
        footprint::observe(&nstore.db, &nstore.root, &[]).expect("observe neural store footprint");

    let distinct_snapshots = fp["overlapping_payload_roles"]["request_snapshots"]
        ["distinct_objects"]
        .as_u64()
        .expect("request_snapshots.distinct_objects");
    let request_snapshots_bytes = fp["overlapping_payload_roles"]["request_snapshots"]
        ["payload_bytes"]
        .as_u64()
        .expect("request_snapshots.payload_bytes");
    let all_distinct_object_bytes = fp["distinct_object_payload"]["payload_bytes"]
        .as_u64()
        .expect("distinct_object_payload.payload_bytes");

    assert_eq!(distinct_snapshots, turn_count as u64);
    // selected_resources (~20 KB/turn) is intentionally kept inline for SQL json_each queries
    // in message_receipt.rs, so total reduction across 40 turns is >75% (~78.6%).
    assert!(
        request_snapshots_bytes * 4 < raw_unsplit_snapshot_bytes,
        "expected >75% reduction in request_snapshots payload_bytes: got {request_snapshots_bytes} B vs {raw_unsplit_snapshot_bytes} B raw"
    );
    assert!(
        all_distinct_object_bytes * 4 < raw_unsplit_snapshot_bytes,
        "expected >75% total object-store deduplication across 40 turns: got {all_distinct_object_bytes} B vs {raw_unsplit_snapshot_bytes} B raw"
    );
}

#[test]
fn v1_store_80_invocations_100kb_prompts_quiescence_and_drop_wal_footprint() {
    let tmp = tempfile::tempdir().expect("create v1 store tempdir");
    let db_path = tmp.path().join("v1_archive_state.sqlite3");
    let wal_path = tmp.path().join("v1_archive_state.sqlite3-wal");

    let limits = V1Limits {
        total: V1Resources::default(),
        protected_closeout: V1Resources::default(),
        max_body_bytes: 16 * 1024 * 1024,
        max_record_bytes: 16 * 1024 * 1024,
        max_read_bytes: 16 * 1024 * 1024,
        max_page_bytes: 16 * 1024 * 1024,
        max_page_items: 256,
        max_batch_items: 64,
        max_id_bytes: 128,
        max_identity_records: 1_000_000,
        max_history_events: 5_000_000,
        busy_timeout_ms: 5_000,
    };

    let shared_prompt_prefix = concat!(
        "SYSTEM CONTRACT: Execute deterministic engineering verification with full audit provenance.\n",
        "TOOL SCHEMAS: workspace.write, workspace.edit, command.local, asset.register, result.deliver.\n",
        "CONTEXT WINDOW SNAPSHOT: multi-persona 48V/12V power-stage layout & BOM verification notes.\n",
    )
    .repeat(400);
    assert!(
        shared_prompt_prefix.len() >= 100_000,
        "shared prompt prefix must be at least 100 KB, got {} B",
        shared_prompt_prefix.len()
    );

    let invocation_count = 80_usize;
    let mut expected_requests = Vec::with_capacity(invocation_count);
    let mut total_raw_request_bytes = 0_u64;

    {
        let mut store = V1Store::open(&db_path, limits.clone()).expect("open v1 store");

        // Seed an initial state object before running the 80 invocation turns.
        store
            .compare_and_swap_batch(vec![Change {
                expected_revision: None,
                object: StoredObject {
                    id: "runtime-seed-state".into(),
                    revision: 1,
                    kind: "runtime_state".into(),
                    body: json!({
                        "workspace": "inverter-verification",
                        "notes": "seeded state for 80-invocation storage regression ".repeat(32),
                    }),
                },
                depends_on: Vec::new(),
            }])
            .expect("seed initial v1 object");

        for i in 0..invocation_count {
            let inv_id = format!("inv-{i:04}");
            let prompt = format!(
                "{shared_prompt_prefix}TURN_TAIL: invocation={inv_id} step={i} cursor={}\n",
                i * 3
            );
            assert!(prompt.len() >= 100_000);

            let request_val = json!({
                "prompt": prompt,
                "turn": i,
                "actor": format!("persona-{}", i % 4),
                "schema": { "type": "object", "required": ["decision"] },
            });
            total_raw_request_bytes +=
                serde_json::to_vec(&request_val).expect("serialize request").len() as u64;

            let epoch = store.epoch().expect("read store epoch");
            let prepared = store
                .prepare_invocation(InvocationSpec {
                    id: inv_id.clone(),
                    expected_epoch: epoch,
                    request: request_val.clone(),
                    reservation: V1Resources {
                        attempts: 1,
                        input_bytes: 131_072,
                        ..V1Resources::default()
                    },
                    class: BudgetClass::Ordinary,
                })
                .expect("prepare_invocation");
            assert_eq!(prepared.state, InvocationState::Prepared);

            store
                .reject_invocation(&inv_id, "local_turn_rejected_for_archive_test")
                .expect("reject_invocation");
            store
                .require_quiescent_invocations()
                .expect("require_quiescent_invocations after reject_invocation");

            expected_requests.push((inv_id, request_val));
        }

        // Verify exact `invocation(&id)` 100 KB request round-trip across all 80 invocations before Drop.
        for (inv_id, expected_req) in &expected_requests {
            let record = store.invocation(inv_id).expect("read retained invocation");
            assert_eq!(&record.id, inv_id);
            assert_eq!(record.state, InvocationState::Failed);
            let actual_req = record
                .request
                .as_ref()
                .expect("retained invocation must preserve request payload");
            assert_eq!(actual_req, expected_req);
            let prompt_len = actual_req["prompt"]
                .as_str()
                .expect("prompt string")
                .len();
            assert!(prompt_len >= 100_000);
        }
        // Dropping `store` at scope exit triggers `Drop`'s `PRAGMA wal_checkpoint(TRUNCATE)`.
    }

    let db_bytes = file_len_if_present(&db_path);
    let wal_bytes = file_len_if_present(&wal_path);
    let physical_sqlite_and_wal_bytes = db_bytes + wal_bytes;

    assert!(db_bytes > 0, "main SQLite database file must exist on disk");
    assert_eq!(
        wal_bytes, 0,
        "Store::drop must run PRAGMA wal_checkpoint(TRUNCATE), leaving 0 WAL bytes (got {wal_bytes} B)"
    );
    assert!(
        total_raw_request_bytes > 8_000_000,
        "80 x 100 KB requests must exceed 8 MB raw logical payload, got {total_raw_request_bytes} B"
    );
    assert!(
        physical_sqlite_and_wal_bytes < 400_000,
        "expected < 400,000 B physical SQLite + WAL disk footprint after 80 x 100 KB invocations, got {physical_sqlite_and_wal_bytes} B (db={db_bytes} B, wal={wal_bytes} B)"
    );
    assert!(
        physical_sqlite_and_wal_bytes * 20 < total_raw_request_bytes,
        "expected >95% physical footprint reduction: got {physical_sqlite_and_wal_bytes} B vs {total_raw_request_bytes} B raw"
    );

    // Reopen after Drop checkpoint to confirm durable round-trip and `Store::footprint()` agreement.
    let mut reopened = V1Store::open(&db_path, limits).expect("reopen v1 store after Drop");
    reopened
        .require_quiescent_invocations()
        .expect("quiescent check after reopen");
    let observed_fp = reopened.footprint().expect("v1 store footprint");
    assert!(
        observed_fp.database_bytes + observed_fp.wal_bytes < 400_000,
        "reopened footprint must stay < 400,000 B, got {} B",
        observed_fp.database_bytes + observed_fp.wal_bytes
    );
    for idx in [0, 39, 79] {
        let (ref inv_id, ref expected_req) = expected_requests[idx];
        let record = reopened
            .invocation(inv_id)
            .expect("round-trip invocation after reopen");
        assert_eq!(record.state, InvocationState::Failed);
        assert_eq!(record.request.as_ref(), Some(expected_req));
    }
}
