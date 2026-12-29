"""Unit tests for scripts/character_history.py."""

from __future__ import annotations

import hashlib
import json
import os
import sqlite3
import struct
import sys
from pathlib import Path
from typing import Any, Optional

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import character_history as ch  # noqa: E402


def _put_obj(db: sqlite3.Connection, payload: Any) -> str:
    raw = json.dumps(payload, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")
    digest = hashlib.sha256(raw).hexdigest()
    db.execute("INSERT OR IGNORE INTO objects(digest, bytes) VALUES(?, ?)", (digest, raw))
    return digest


def _create_schema(db: sqlite3.Connection) -> None:
    db.executescript(
        """
        CREATE TABLE objects(digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
        CREATE TABLE versions(kind TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL, invocation TEXT, digest TEXT NOT NULL);
        CREATE TABLE events(seq INTEGER PRIMARY KEY, work TEXT NOT NULL, actor TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, invocation TEXT, digest TEXT NOT NULL);
        CREATE TABLE invocations(id TEXT PRIMARY KEY, work TEXT NOT NULL, actor TEXT NOT NULL, state TEXT NOT NULL, snapshot TEXT NOT NULL, response TEXT NOT NULL, receipt TEXT);
        """
    )


def _build_valid_studio_db(
    db_path: Path,
    *,
    event_epoch_override: Any = None,
    tamper_receipt_bytes: bool = False,
    omit_receipt_object: bool = False,
    receipt_null: bool = False,
    receipt_incomplete: bool = False,
    receipt_wrong_invocation: bool = False,
    missing_candidate: bool = False,
    malformed_person_blob: bool = False,
    omit_response_optional_fields: bool = False,
    use_object_prefix: bool = False,
    wrong_event_target: bool = False,
    wrong_previous_package: bool = False,
    param_value_override: Any = None,
    add_rollback: bool = False,
    tamper_rollback_target: bool = False,
    tamper_rollback_non_ancestor: bool = False,
) -> Path:
    db = sqlite3.connect(db_path)
    _create_schema(db)

    owner = "persona-1"
    work = "work-1"
    call_1 = "inv-1"
    call_2 = "inv-2"

    pkg_v1 = {
        "version": 1,
        "persona": owner,
        "contract": "contract-v1",
        "predecessor": None,
        "hidden_units": 8,
        "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 0.25}],
        "intent": "initial character",
        "evidence": ["experience:event-1@1"],
    }
    d_pkg1 = _put_obj(db, pkg_v1)
    num_1 = ch.numerical_digest(pkg_v1)

    v2_val = 0.75 if param_value_override is None else param_value_override
    pkg_v2 = {
        "version": 1,
        "persona": owner,
        "contract": "contract-v1",
        "predecessor": d_pkg1,
        "hidden_units": 8,
        "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": v2_val}],
        "intent": "revised character",
        "evidence": ["experience:event-2@1"],
    }
    d_pkg2 = _put_obj(db, pkg_v2)
    num_2 = None if param_value_override is not None else ch.numerical_digest(pkg_v2)

    p0 = {"id": owner, "epoch": 0, "model": None, "origin": {"kind": "fresh_seed"}} if not malformed_person_blob else ["not", "a", "dict"]
    p1 = {"id": owner, "epoch": 1, "model": d_pkg1, "origin": {"kind": "fresh_seed"}}
    p2 = {"id": owner, "epoch": 2, "model": d_pkg2, "origin": {"kind": "fresh_seed"}}
    d_p0 = _put_obj(db, p0)
    d_p1 = _put_obj(db, p1)
    d_p2 = _put_obj(db, p2)

    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 1, None, d_p0),
    )
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 2, call_1, d_p1),
    )
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 3, call_2, d_p2),
    )

    # E0 -> E1 initial candidate & invocation
    cand_0 = {
        "owner": owner,
        "predecessor": None,
        "model": d_pkg1,
    }
    d_cand0 = _put_obj(db, cand_0)
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("candidate", "cand-0", 1, call_1, d_cand0),
    )
    choice_1_event = {
        "kind": "activate",
        "candidate": "candidate:cand-0@1",
        "current_development": None,
        "follow_up": None,
        "expected_model": None,
        "reason": "initial birth",
    }
    choice_1_reply = (
        {
            "kind": "activate",
            "candidate": "candidate:cand-0@1",
            "expected_model": None,
            "reason": "initial birth",
        }
        if omit_response_optional_fields
        else choice_1_event
    )
    d_snap1 = _put_obj(
        db,
        {
            "invocation": call_1,
            "work": work,
            "actor": owner,
            "epoch": 0,
            "model": None,
        },
    )
    d_reply1 = _put_obj(db, {"invocation": call_1, "next_model": choice_1_reply})
    d_receipt1 = _put_obj(db, {"audit": {"invocation_id": call_1}, "response_completed": True})
    db.execute(
        "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt) VALUES(?,?,?,?,?,?,?)",
        (call_1, work, owner, "accepted", d_snap1, d_reply1, d_receipt1),
    )
    ev1 = {
        "epoch": 1,
        "model": d_pkg1,
        "previous_package": None,
        "prior_numerical": None,
        "numerical": num_1,
        "numerical_change": None,
        "choice": choice_1_event,
    }
    d_ev1 = _put_obj(db, ev1)
    db.execute(
        "INSERT INTO events(seq, work, actor, target, kind, invocation, digest) VALUES(?,?,?,?,?,?,?)",
        (1, work, owner, owner, "model_changed", call_1, d_ev1),
    )

    # E1 -> E2 revision candidate & invocation
    cand_1 = {
        "owner": owner,
        "predecessor": d_pkg1,
        "model": d_pkg2,
    }
    d_cand1 = _put_obj(db, cand_1)
    if not missing_candidate:
        db.execute(
            "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
            ("candidate", "cand-1", 1, call_2, d_cand1),
        )

    expected_m2 = f"object:{d_pkg1}" if use_object_prefix else d_pkg1
    choice_2_event = {
        "kind": "activate",
        "candidate": "candidate:cand-1@1",
        "current_development": None,
        "follow_up": "watch calibration on next task",
        "expected_model": expected_m2,
        "reason": "sharpen bias",
    }
    choice_2_reply = (
        {
            "kind": "activate",
            "candidate": "candidate:cand-1@1",
            "follow_up": "watch calibration on next task",
            "expected_model": expected_m2,
            "reason": "sharpen bias",
        }
        if omit_response_optional_fields
        else choice_2_event
    )
    d_snap2 = _put_obj(
        db,
        {
            "invocation": call_2,
            "work": work,
            "actor": owner,
            "epoch": 1,
            "model": d_pkg1,
        },
    )
    d_reply2 = _put_obj(db, {"invocation": call_2, "next_model": choice_2_reply})

    receipt_digest: Optional[str]
    if receipt_null:
        receipt_digest = None
    elif omit_receipt_object:
        receipt_digest = hashlib.sha256(b"missing-receipt").hexdigest()
    else:
        rec_inv = "wrong-call" if receipt_wrong_invocation else call_2
        rec_done = False if receipt_incomplete else True
        receipt_digest = _put_obj(
            db,
            {"audit": {"invocation_id": rec_inv}, "response_completed": rec_done},
        )
        if tamper_receipt_bytes:
            db.execute("UPDATE objects SET bytes=? WHERE digest=?", (b'{"tampered":true}', receipt_digest))

    db.execute(
        "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt) VALUES(?,?,?,?,?,?,?)",
        (call_2, work, owner, "accepted", d_snap2, d_reply2, receipt_digest),
    )

    ev2_epoch = event_epoch_override if event_epoch_override is not None else 2
    ev2: dict[str, Any] = {
        "epoch": ev2_epoch,
        "model": d_pkg2,
        "previous_package": "wrong-previous-pkg" if wrong_previous_package else d_pkg1,
        "choice": choice_2_event,
    }
    if num_2 is not None:
        ev2["prior_numerical"] = num_1
        ev2["numerical"] = num_2
        ev2["numerical_change"] = num_1 != num_2
    d_ev2 = _put_obj(db, ev2)
    ev2_target = "other-persona" if wrong_event_target else owner
    db.execute(
        "INSERT INTO events(seq, work, actor, target, kind, invocation, digest) VALUES(?,?,?,?,?,?,?)",
        (2, work, owner, ev2_target, "model_changed", call_2, d_ev2),
    )

    if add_rollback:
        call_3 = "inv-3"
        if tamper_rollback_non_ancestor:
            pkg_non_anc = {
                "version": 1,
                "persona": owner,
                "contract": "contract-v1",
                "predecessor": None,
                "hidden_units": 8,
                "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": -0.5}],
                "intent": "unrelated package",
                "evidence": ["experience:event-9@1"],
            }
            rb_after = _put_obj(db, pkg_non_anc)
            rb_after_num = ch.numerical_digest(pkg_non_anc)
        else:
            rb_after = d_pkg1
            rb_after_num = num_1

        p3 = {"id": owner, "epoch": 3, "model": rb_after, "origin": {"kind": "fresh_seed"}}
        d_p3 = _put_obj(db, p3)
        db.execute(
            "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
            ("persona", owner, 4, call_3, d_p3),
        )
        rb_choice_target = "wrong-rollback-target" if tamper_rollback_target else (
            f"object:{rb_after}" if use_object_prefix else rb_after
        )
        rb_expected = f"object:{d_pkg2}" if use_object_prefix else d_pkg2
        choice_3 = {
            "kind": "rollback",
            "model": rb_choice_target,
            "expected_model": rb_expected,
            "reason": "revert regression",
            "evidence": ["experience:event-2@1"],
        }
        d_snap3 = _put_obj(
            db,
            {
                "invocation": call_3,
                "work": work,
                "actor": owner,
                "epoch": 2,
                "model": d_pkg2,
            },
        )
        d_reply3 = _put_obj(db, {"invocation": call_3, "next_model": choice_3})
        d_receipt3 = _put_obj(db, {"audit": {"invocation_id": call_3}, "response_completed": True})
        db.execute(
            "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt) VALUES(?,?,?,?,?,?,?)",
            (call_3, work, owner, "accepted", d_snap3, d_reply3, d_receipt3),
        )
        ev3 = {
            "epoch": 3,
            "model": rb_after,
            "previous_package": d_pkg2,
            "prior_numerical": num_2,
            "numerical": rb_after_num,
            "numerical_change": num_2 != rb_after_num,
            "choice": choice_3,
        }
        d_ev3 = _put_obj(db, ev3)
        db.execute(
            "INSERT INTO events(seq, work, actor, target, kind, invocation, digest) VALUES(?,?,?,?,?,?,?)",
            (3, work, owner, owner, "model_changed", call_3, d_ev3),
        )

    db.commit()
    db.close()
    return db_path


def test_survey_valid_database_and_as_of_replay(tmp_path: Path) -> None:
    db_path = _build_valid_studio_db(tmp_path / "neural.sqlite")
    report = ch.survey([db_path])
    assert report["format"] == "studio-character-history-v1"
    assert report["totals"]["sources"] == 1
    assert report["totals"]["distinct_decisions"] == 2
    assert report["totals"]["initial_activations"] == 1
    assert report["totals"]["numerical_changes"] == 1
    assert report["totals"]["initial_candidates"] == 1
    assert report["totals"]["revision_candidates"] == 1
    assert report["totals"]["distinct_activated_candidates"] == 2

    # Verify E0->E1 and E1->E2 numerical digests are emitted.
    t1 = report["transitions"]["inv-1"]
    t2 = report["transitions"]["inv-2"]
    assert t1["before"] is None
    assert t1["before_numerical"] is None
    assert len(t1["after_numerical"]) == 64
    assert t2["before_numerical"] == t1["after_numerical"]
    assert t2["after_numerical"] != t2["before_numerical"]
    assert t2["numerical_change"] is True

    # Replay with frozen report must match identically.
    replayed = ch.survey([db_path], frozen=report)
    assert replayed == report


def test_production_schema_omitted_next_model_defaults_and_object_prefix(tmp_path: Path) -> None:
    db_path = _build_valid_studio_db(
        tmp_path / "prod_schema.sqlite",
        omit_response_optional_fields=True,
        use_object_prefix=True,
        add_rollback=True,
    )
    report = ch.survey([db_path])
    assert report["totals"]["distinct_decisions"] == 3
    assert report["totals"]["choices"] == {"activate": 2, "rollback": 1}
    assert report["transitions"]["inv-3"]["after_numerical"] == report["transitions"]["inv-1"]["after_numerical"]
    assert ch.survey([db_path], frozen=report) == report


def test_numerical_digest_matches_persona_numerics_v1_ieee754_specification() -> None:
    pkg = {
        "contract": "c1",
        "hidden_units": 2,
        "parameters": [
            {"tensor": "output", "row": 1, "column": 0, "value": -0.5},
            {"tensor": "bias", "row": 0, "column": 0, "value": 0.25},
            {"tensor": "direct", "row": 0, "column": 1, "value": 0.0},  # zero pruned
            {"tensor": "hidden", "row": 0, "column": 0, "value": -0.0},  # -0.0 pruned
        ],
    }
    bits_bias = struct.unpack(">Q", struct.pack(">d", 0.25))[0]
    bits_out = struct.unpack(">Q", struct.pack(">d", -0.5))[0]
    expected_payload = [
        "persona-numerics-v1",
        "c1",
        2,
        [
            ["bias", 0, 0, bits_bias],
            ["output", 1, 0, bits_out],
        ],
    ]
    expected = hashlib.sha256(
        json.dumps(expected_payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    assert ch.numerical_digest(pkg) == expected


def test_imported_compass_verification_and_cross_workspace_numerical_chaining(tmp_path: Path) -> None:
    # Workspace A: FreshSeed E0 -> E1 -> E2 (d_num_2)
    ws_a = _build_valid_studio_db(tmp_path / "ws_a.sqlite")
    rep_a = ch.survey([ws_a])
    ws_a_final_num = rep_a["transitions"]["inv-2"]["after_numerical"]

    # Workspace B: ImportedCompass starting at E1 with predecessor=None (different wrapper digest,
    # identical persona-numerics-v1 digest!) followed by E1 -> E2 revision.
    ws_b = tmp_path / "ws_b.sqlite"
    db = sqlite3.connect(ws_b)
    _create_schema(db)
    owner = "persona-1"
    work = "work-b"
    call_b2 = "inv-b2"

    pkg_b1 = {
        "version": 1,
        "persona": owner,
        "contract": "contract-v1",
        "predecessor": None,
        "hidden_units": 8,
        "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 0.75}],
        "intent": "revised character",
        "evidence": ["experience:event-2@1"],
    }
    d_b1 = _put_obj(db, pkg_b1)
    num_b1 = ch.numerical_digest(pkg_b1)
    assert num_b1 == ws_a_final_num

    pkg_b2 = {
        "version": 1,
        "persona": owner,
        "contract": "contract-v1",
        "predecessor": d_b1,
        "hidden_units": 8,
        "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 1.25}],
        "intent": "cross-workspace E3",
        "evidence": ["experience:event-b1@1"],
    }
    d_b2 = _put_obj(db, pkg_b2)
    num_b2 = ch.numerical_digest(pkg_b2)

    p_b1 = {
        "id": owner,
        "epoch": 1,
        "model": d_b1,
        "origin": {
            "kind": "imported_compass",
            "package_digest": d_b1,
            "source": "persona-vault:persona-1@E2",
        },
    }
    d_pb1 = _put_obj(db, p_b1)
    p_b2 = {
        "id": owner,
        "epoch": 2,
        "model": d_b2,
        "origin": p_b1["origin"],
    }
    d_pb2 = _put_obj(db, p_b2)

    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 1, None, d_pb1),
    )
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 2, call_b2, d_pb2),
    )
    imp_ev = {
        "imported": True,
        "origin": "imported_compass",
        "source": "persona-vault:persona-1@E2",
        "persona": owner,
        "persona_reference": f"persona:{owner}@1:{d_pb1}",
        "wrapper_digest": d_b1,
        "numerical_digest": num_b1,
        "model_object": f"object:{d_b1}",
        "epoch": 1,
        "vault_epoch": 2,
    }
    d_imp_ev = _put_obj(db, imp_ev)
    db.execute(
        "INSERT INTO events(seq, work, actor, target, kind, invocation, digest) VALUES(?,?,?,?,?,?,?)",
        (1, "", "operator", owner, "import", None, d_imp_ev),
    )

    d_cand = _put_obj(db, {"owner": owner, "predecessor": d_b1, "model": d_b2})
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("candidate", "cand-b1", 1, call_b2, d_cand),
    )
    choice_b2 = {
        "kind": "activate",
        "candidate": "candidate:cand-b1@1",
        "current_development": None,
        "follow_up": "verify improvement",
        "expected_model": d_b1,
        "reason": "evolve imported persona",
    }
    d_snap = _put_obj(
        db,
        {"invocation": call_b2, "work": work, "actor": owner, "epoch": 1, "model": d_b1},
    )
    d_reply = _put_obj(db, {"invocation": call_b2, "next_model": choice_b2})
    d_rec = _put_obj(db, {"audit": {"invocation_id": call_b2}, "response_completed": True})
    db.execute(
        "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt) VALUES(?,?,?,?,?,?,?)",
        (call_b2, work, owner, "accepted", d_snap, d_reply, d_rec),
    )
    d_ev_b2 = _put_obj(
        db,
        {
            "epoch": 2,
            "model": d_b2,
            "previous_package": d_b1,
            "prior_numerical": num_b1,
            "numerical": num_b2,
            "numerical_change": True,
            "choice": choice_b2,
        },
    )
    db.execute(
        "INSERT INTO events(seq, work, actor, target, kind, invocation, digest) VALUES(?,?,?,?,?,?,?)",
        (2, work, owner, owner, "model_changed", call_b2, d_ev_b2),
    )
    db.commit()
    db.close()

    combined = ch.survey([ws_a, ws_b])
    assert combined["totals"]["sources"] == 2
    assert combined["totals"]["distinct_imports"] == 1
    assert combined["totals"]["distinct_decisions"] == 3
    imp_record = next(iter(combined["imports"].values()))
    assert imp_record["after_numerical"] == ws_a_final_num
    assert imp_record["vault_epoch"] == 2
    assert combined["transitions"]["inv-b2"]["before_numerical"] == ws_a_final_num
    assert combined["transitions"]["inv-b2"]["after_numerical"] == num_b2

    # Removing the import event must fail verification (and imports contribute to history_sha256).
    db_missing = sqlite3.connect(ws_b)
    db_missing.execute("DELETE FROM events WHERE kind='import'")
    db_missing.commit()
    db_missing.close()
    with pytest.raises(ValueError, match="imported_compass personas with no matching import event"):
        ch.survey([ws_b])


def test_rejects_bool_epoch_in_model_changed_event(tmp_path: Path) -> None:
    db_path = _build_valid_studio_db(tmp_path / "bool_epoch.sqlite", event_epoch_override=True)
    with pytest.raises(ValueError, match="invalid model change at event 2"):
        ch.survey([db_path])


def test_verifies_receipt_presence_integrity_invocation_id_and_completion(tmp_path: Path) -> None:
    tampered = _build_valid_studio_db(tmp_path / "tampered_receipt.sqlite", tamper_receipt_bytes=True)
    with pytest.raises(ValueError, match="missing or altered object"):
        ch.survey([tampered])

    missing = _build_valid_studio_db(tmp_path / "missing_receipt.sqlite", omit_receipt_object=True)
    with pytest.raises(ValueError, match="missing or altered object"):
        ch.survey([missing])

    null_receipt = _build_valid_studio_db(tmp_path / "null_receipt.sqlite", receipt_null=True)
    with pytest.raises(ValueError, match="missing or invalid receipt digest"):
        ch.survey([null_receipt])

    incomplete_receipt = _build_valid_studio_db(tmp_path / "incomplete_receipt.sqlite", receipt_incomplete=True)
    with pytest.raises(ValueError, match="receipt does not prove completed invocation"):
        ch.survey([incomplete_receipt])

    wrong_inv_receipt = _build_valid_studio_db(tmp_path / "wrong_inv_receipt.sqlite", receipt_wrong_invocation=True)
    with pytest.raises(ValueError, match="receipt does not prove completed invocation"):
        ch.survey([wrong_inv_receipt])


def test_verifies_rollback_target_and_predecessor_ancestry(tmp_path: Path) -> None:
    bad_target = _build_valid_studio_db(
        tmp_path / "bad_rb_target.sqlite",
        add_rollback=True,
        tamper_rollback_target=True,
    )
    with pytest.raises(ValueError, match="rollback target disagrees"):
        ch.survey([bad_target])

    non_ancestor = _build_valid_studio_db(
        tmp_path / "bad_rb_ancestor.sqlite",
        add_rollback=True,
        tamper_rollback_non_ancestor=True,
    )
    with pytest.raises(ValueError, match="not a predecessor ancestor"):
        ch.survey([non_ancestor])


def test_rejects_target_mismatch_previous_package_mismatch_and_invalid_coordinates(tmp_path: Path) -> None:
    wrong_target = _build_valid_studio_db(tmp_path / "wrong_target.sqlite", wrong_event_target=True)
    with pytest.raises(ValueError, match="target/actor mismatch"):
        ch.survey([wrong_target])

    wrong_prev = _build_valid_studio_db(tmp_path / "wrong_prev.sqlite", wrong_previous_package=True)
    with pytest.raises(ValueError, match="previous_package mismatch"):
        ch.survey([wrong_prev])

    bool_param = _build_valid_studio_db(tmp_path / "bool_param.sqlite", param_value_override=True)
    with pytest.raises(ValueError, match="non-finite or non-numeric model parameter value"):
        ch.survey([bool_param])

    nan_param = _build_valid_studio_db(tmp_path / "nan_param.sqlite", param_value_override=float("nan"))
    with pytest.raises(ValueError, match="non-finite or non-numeric model parameter value"):
        ch.survey([nan_param])

    inf_param = _build_valid_studio_db(tmp_path / "inf_param.sqlite", param_value_override=float("inf"))
    with pytest.raises(ValueError, match="non-finite or non-numeric model parameter value"):
        ch.survey([inf_param])


def test_rejects_non_regular_file_and_malformed_objects_and_missing_candidate(tmp_path: Path) -> None:
    # Directory passed instead of regular sqlite file
    with pytest.raises(ValueError, match="not a regular file"):
        ch.survey([tmp_path])

    # FIFO passed instead of regular file (must NOT hang sqlite3.connect)
    fifo = tmp_path / "pipe.sqlite"
    os.mkfifo(fifo)
    with pytest.raises(ValueError, match="not a regular file"):
        ch.survey([fifo])

    # Missing candidate raises clean ValueError (not raw KeyError)
    missing_cand = _build_valid_studio_db(tmp_path / "no_cand.sqlite", missing_candidate=True)
    with pytest.raises(ValueError, match="missing candidate record"):
        ch.survey([missing_cand])

    # Malformed non-dict blob raises clean ValueError (not raw TypeError/AttributeError)
    bad_blob = _build_valid_studio_db(tmp_path / "bad_blob.sqlite", malformed_person_blob=True)
    with pytest.raises(ValueError, match="malformed persona record"):
        ch.survey([bad_blob])


def test_load_path_list_strips_whitespace_and_ignores_comments_and_blank_lines(tmp_path: Path) -> None:
    list_file = tmp_path / "paths.txt"
    list_file.write_text(
        "\n  # comment line\n  /tmp/a/neural.sqlite  \n   \n# another comment\n/tmp/b/neural.sqlite\n",
        encoding="utf-8",
    )
    paths = ch.load_path_list(list_file)
    assert paths == [Path("/tmp/a/neural.sqlite"), Path("/tmp/b/neural.sqlite")]


def test_e0_to_e1_verification_rejects_bad_snapshot_or_missing_initial_candidate(tmp_path: Path) -> None:
    # Tampering E0->E1 snapshot epoch from 0 -> 1 must fail.
    db_path = _build_valid_studio_db(tmp_path / "bad_e1_snap.sqlite")
    db = sqlite3.connect(db_path)
    bad_snap = _put_obj(
        db,
        {
            "invocation": "inv-1",
            "work": "work-1",
            "actor": "persona-1",
            "epoch": 1,
            "model": None,
        },
    )
    db.execute("UPDATE invocations SET snapshot=? WHERE id='inv-1'", (bad_snap,))
    db.commit()
    db.close()
    with pytest.raises(ValueError, match="pre-change input mismatch"):
        ch.survey([db_path])

    # Deleting the E0->E1 initial candidate must fail.
    db_path2 = _build_valid_studio_db(tmp_path / "missing_e1_cand.sqlite")
    db2 = sqlite3.connect(db_path2)
    db2.execute("DELETE FROM versions WHERE kind='candidate' AND id='cand-0'")
    db2.commit()
    db2.close()
    with pytest.raises(ValueError, match="missing candidate record"):
        ch.survey([db_path2])


def test_multihop_rollback_and_same_epoch_e1_configuration(tmp_path: Path) -> None:
    db_path = tmp_path / "multihop.sqlite"
    db = sqlite3.connect(db_path)
    _create_schema(db)

    owner = "ada"
    work = "work-1"
    pkg1 = {
        "version": 1,
        "persona": owner,
        "contract": "c1",
        "predecessor": None,
        "hidden_units": 0,
        "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 0.1}],
        "intent": "E1",
        "evidence": ["e1"],
    }
    d1 = _put_obj(db, pkg1)
    n1 = ch.numerical_digest(pkg1)

    pkg2 = {**pkg1, "predecessor": d1, "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 0.2}], "intent": "E2"}
    d2 = _put_obj(db, pkg2)
    n2 = ch.numerical_digest(pkg2)

    pkg3 = {**pkg1, "predecessor": d2, "parameters": [{"tensor": "bias", "row": 0, "column": 0, "value": 0.3}], "intent": "E3"}
    d3 = _put_obj(db, pkg3)
    n3 = ch.numerical_digest(pkg3)

    origin = {"kind": "imported_compass", "package_digest": d1, "source": "persona-vault:ada@E1"}
    d_p1 = _put_obj(db, {"id": owner, "epoch": 1, "model": d1, "origin": origin})
    d_p1_cfg = _put_obj(db, {"id": owner, "epoch": 1, "model": d1, "origin": origin, "label": "Ada Configured"})
    d_p2 = _put_obj(db, {"id": owner, "epoch": 2, "model": d2, "origin": origin})
    d_p3 = _put_obj(db, {"id": owner, "epoch": 3, "model": d3, "origin": origin})
    d_p4 = _put_obj(db, {"id": owner, "epoch": 4, "model": d1, "origin": origin})

    db.execute("INSERT INTO versions VALUES('persona',?,1,NULL,?)", (owner, d_p1))
    db.execute("INSERT INTO versions VALUES('persona',?,2,NULL,?)", (owner, d_p1_cfg))
    db.execute("INSERT INTO versions VALUES('persona',?,3,'inv-2',?)", (owner, d_p2))
    db.execute("INSERT INTO versions VALUES('persona',?,4,'inv-3',?)", (owner, d_p3))
    db.execute("INSERT INTO versions VALUES('persona',?,5,'inv-4',?)", (owner, d_p4))

    d_imp = _put_obj(
        db,
        {
            "origin": "imported_compass",
            "persona": owner,
            "persona_reference": f"persona:{owner}@1:{d_p1}",
            "wrapper_digest": d1,
            "numerical_digest": n1,
            "epoch": 1,
        },
    )
    db.execute("INSERT INTO events VALUES(1,'','operator',?,'import',NULL,?)", (owner, d_imp))

    for seq, call, ep, prev_d, next_d, prev_n, next_n, cand_id in [
        (2, "inv-2", 2, d1, d2, n1, n2, "c2"),
        (3, "inv-3", 3, d2, d3, n2, n3, "c3"),
    ]:
        d_c = _put_obj(db, {"owner": owner, "predecessor": prev_d, "model": next_d})
        db.execute("INSERT INTO versions VALUES('candidate',?,1,?,?)", (cand_id, call, d_c))
        choice = {
            "kind": "activate",
            "candidate": f"candidate:{cand_id}@1",
            "current_development": None,
            "follow_up": "check",
            "expected_model": prev_d,
            "reason": f"E{ep}",
        }
        d_s = _put_obj(db, {"invocation": call, "work": work, "actor": owner, "epoch": ep - 1, "model": prev_d})
        d_r = _put_obj(db, {"invocation": call, "next_model": choice})
        d_rc = _put_obj(db, {"audit": {"invocation_id": call}, "response_completed": True})
        db.execute("INSERT INTO invocations VALUES(?,?,?,'accepted',?,?,?)", (call, work, owner, d_s, d_r, d_rc))
        d_e = _put_obj(db, {"epoch": ep, "model": next_d, "previous_package": prev_d, "prior_numerical": prev_n, "numerical": next_n, "numerical_change": True, "choice": choice})
        db.execute("INSERT INTO events VALUES(?,?,?,?, 'model_changed',?,?)", (seq, work, owner, owner, call, d_e))

    # Multi-hop rollback from E3 (d3) directly back to E1 (d1) across d3 -> d2 -> d1!
    rb_choice = {"kind": "rollback", "model": f"object:{d1}", "expected_model": f"object:{d3}", "reason": "back to E1", "evidence": ["experience:event-2@1"]}
    d_s4 = _put_obj(db, {"invocation": "inv-4", "work": work, "actor": owner, "epoch": 3, "model": d3})
    d_r4 = _put_obj(db, {"invocation": "inv-4", "next_model": rb_choice})
    d_rc4 = _put_obj(db, {"audit": {"invocation_id": "inv-4"}, "response_completed": True})
    db.execute("INSERT INTO invocations VALUES('inv-4',?,?,'accepted',?,?,?)", (work, owner, d_s4, d_r4, d_rc4))
    d_e4 = _put_obj(db, {"epoch": 4, "model": d1, "previous_package": d3, "prior_numerical": n3, "numerical": n1, "numerical_change": True, "choice": rb_choice})
    db.execute("INSERT INTO events VALUES(4,?,?,?,'model_changed','inv-4',?)", (work, owner, owner, d_e4))
    db.commit()
    db.close()

    report = ch.survey([db_path])
    src = next(iter(report["sources"].values()))
    assert src["unchanged_later_configuration"] == 1
    assert report["totals"]["choices"] == {"activate": 2, "rollback": 1}
    assert report["transitions"]["inv-4"]["after_numerical"] == n1
    assert ch.survey([db_path], frozen=report) == report
