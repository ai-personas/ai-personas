"""Unit tests for scripts/character_history.py."""

from __future__ import annotations

import hashlib
import json
import os
import sqlite3
import sys
from pathlib import Path
from typing import Any, Dict, Optional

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


def _build_valid_studio_db(
    db_path: Path,
    *,
    event_epoch_override: Any = None,
    tamper_receipt_bytes: bool = False,
    omit_receipt_object: bool = False,
    receipt_null: bool = False,
    missing_candidate: bool = False,
    malformed_person_blob: bool = False,
) -> Path:
    db = sqlite3.connect(db_path)
    db.executescript(
        """
        CREATE TABLE objects(digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
        CREATE TABLE versions(kind TEXT NOT NULL, id TEXT NOT NULL, revision INTEGER NOT NULL, invocation TEXT, digest TEXT NOT NULL);
        CREATE TABLE events(seq INTEGER PRIMARY KEY, kind TEXT NOT NULL, work TEXT NOT NULL, actor TEXT NOT NULL, invocation TEXT, digest TEXT NOT NULL);
        CREATE TABLE invocations(id TEXT PRIMARY KEY, work TEXT NOT NULL, actor TEXT NOT NULL, state TEXT NOT NULL, snapshot TEXT NOT NULL, response TEXT NOT NULL, receipt TEXT);
        """
    )

    owner = "persona-1"
    work = "work-1"
    call_id = "inv-2"

    pkg_v1 = {
        "persona": owner,
        "contract": "v1",
        "hidden_units": 8,
        "parameters": [{"tensor": "w", "row": 0, "column": 0, "value": 1}],
    }
    pkg_v2 = {
        "persona": owner,
        "contract": "v1",
        "hidden_units": 8,
        "parameters": [{"tensor": "w", "row": 0, "column": 0, "value": 2}],
    }
    d_pkg1 = _put_obj(db, pkg_v1)
    d_pkg2 = _put_obj(db, pkg_v2)

    p1 = {"epoch": 1, "model": d_pkg1} if not malformed_person_blob else ["not", "a", "dict"]
    p2 = {"epoch": 2, "model": d_pkg2}
    d_p1 = _put_obj(db, p1)
    d_p2 = _put_obj(db, p2)

    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 1, "inv-1", d_p1),
    )
    db.execute(
        "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
        ("persona", owner, 2, call_id, d_p2),
    )

    cand_rec = {
        "owner": owner,
        "predecessor": d_pkg1,
        "model": d_pkg2,
    }
    d_cand = _put_obj(db, cand_rec)
    if not missing_candidate:
        db.execute(
            "INSERT INTO versions(kind, id, revision, invocation, digest) VALUES(?,?,?,?,?)",
            ("candidate", "cand-1", 1, call_id, d_cand),
        )

    choice = {
        "kind": "activate",
        "candidate": "candidate:cand-1@1",
        "expected_model": d_pkg1,
    }
    d_snap = _put_obj(
        db,
        {
            "invocation": call_id,
            "work": work,
            "actor": owner,
            "epoch": 1,
            "model": d_pkg1,
        },
    )
    d_reply = _put_obj(
        db,
        {
            "invocation": call_id,
            "next_model": choice,
        },
    )

    receipt_digest: Optional[str]
    if receipt_null:
        receipt_digest = None
    elif omit_receipt_object:
        receipt_digest = hashlib.sha256(b"missing-receipt").hexdigest()
    else:
        receipt_digest = _put_obj(db, {"audit": {"invocation_id": call_id}, "response_completed": True})
        if tamper_receipt_bytes:
            db.execute("UPDATE objects SET bytes=? WHERE digest=?", (b'{"tampered":true}', receipt_digest))

    db.execute(
        "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt) VALUES(?,?,?,?,?,?,?)",
        (call_id, work, owner, "accepted", d_snap, d_reply, receipt_digest),
    )

    ev1 = {"epoch": 1, "model": d_pkg1}
    ev2_epoch = event_epoch_override if event_epoch_override is not None else 2
    ev2 = {"epoch": ev2_epoch, "model": d_pkg2, "choice": choice}
    d_ev1 = _put_obj(db, ev1)
    d_ev2 = _put_obj(db, ev2)
    db.execute(
        "INSERT INTO events(seq, kind, work, actor, invocation, digest) VALUES(?,?,?,?,?,?)",
        (1, "model_changed", work, owner, "inv-1", d_ev1),
    )
    db.execute(
        "INSERT INTO events(seq, kind, work, actor, invocation, digest) VALUES(?,?,?,?,?,?)",
        (2, "model_changed", work, owner, call_id, d_ev2),
    )
    db.commit()
    db.close()
    return db_path


def test_survey_valid_database_and_as_of_replay(tmp_path: Path) -> None:
    db_path = _build_valid_studio_db(tmp_path / "neural.sqlite")
    report = ch.survey([db_path])
    assert report["format"] == "studio-character-history-v1"
    assert report["totals"]["sources"] == 1
    assert report["totals"]["distinct_decisions"] == 1
    assert report["totals"]["numerical_changes"] == 1
    assert report["totals"]["distinct_activated_candidates"] == 1

    # Replay with frozen report must match identically
    replayed = ch.survey([db_path], frozen=report)
    assert replayed == report


def test_rejects_bool_epoch_in_model_changed_event(tmp_path: Path) -> None:
    db_path = _build_valid_studio_db(tmp_path / "bool_epoch.sqlite", event_epoch_override=True)
    with pytest.raises(ValueError, match="invalid model change at event 2"):
        ch.survey([db_path])


def test_verifies_receipt_sha256_integrity(tmp_path: Path) -> None:
    tampered = _build_valid_studio_db(tmp_path / "tampered_receipt.sqlite", tamper_receipt_bytes=True)
    with pytest.raises(ValueError, match="missing or altered object"):
        ch.survey([tampered])

    missing = _build_valid_studio_db(tmp_path / "missing_receipt.sqlite", omit_receipt_object=True)
    with pytest.raises(ValueError, match="missing or altered object"):
        ch.survey([missing])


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
