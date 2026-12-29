"""Index retained numerical character changes in saved Studio databases, offline.

python3 scripts/character_history.py path/to/neural.sqlite [...]
python3 scripts/character_history.py --list paths.txt [--as-of earlier-report.json]

Reads character history, candidate records, import events, change events, packages and
authorizing decisions. Copies count as sources, not independent adoptions. An earlier
report pins both the source set and each read boundary; new ordinary work need not be
stopped to replay it.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import sqlite3
import stat
import struct
from collections import Counter
from contextlib import closing


TENSOR_ORDER = {
    "bias": 0,
    "direct": 1,
    "hidden": 2,
    "hidden_bias": 3,
    "output": 4,
}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def require_dict(obj, message):
    require(isinstance(obj, dict), message)
    return obj


def load_path_list(list_path):
    paths = []
    for raw_line in Path(list_path).read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        paths.append(Path(line))
    return paths


def sha(b):
    return hashlib.sha256(b).hexdigest()


def encoded(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def locator(p):
    # Keep operator paths out of the public index.
    name = "~/" + p.relative_to(Path.home()).as_posix() if p.is_relative_to(Path.home()) else str(p)
    return sha(name.encode())


def blob(db, digest):
    r = db.execute("SELECT bytes FROM objects WHERE digest=?", (digest,)).fetchone()
    require(r is not None and sha(r[0]) == digest, f"missing or altered object {digest}")
    return r[0]


def strip_object_prefix(value):
    if value is None:
        return None
    require(isinstance(value, str), f"expected model digest string or null, got {type(value).__name__}")
    return value[len("object:"):] if value.startswith("object:") else value


def normalize_next_model(obj, message):
    d = dict(require_dict(obj, message))
    kind = d.get("kind")
    if kind == "activate":
        d.setdefault("current_development", None)
        d.setdefault("follow_up", None)
    elif kind in ("rollback", "preserve"):
        pass
    else:
        raise ValueError(f"unknown next_model kind {kind!r}: {message}")
    return d


def coordinates(pack):
    require(isinstance(pack, dict) and isinstance(pack.get("parameters"), list), "malformed model package")
    values = {}
    for p in pack["parameters"]:
        require(isinstance(p, dict), "malformed model parameter entry")
        tensor = p.get("tensor")
        row = p.get("row")
        col = p.get("column")
        val = p.get("value")
        require(isinstance(tensor, str) and bool(tensor), "malformed model parameter tensor")
        require(
            isinstance(row, int) and not isinstance(row, bool) and row >= 0
            and isinstance(col, int) and not isinstance(col, bool) and col >= 0,
            "malformed model parameter coordinate",
        )
        require(
            isinstance(val, (int, float))
            and not isinstance(val, bool)
            and math.isfinite(val),
            "non-finite or non-numeric model parameter value",
        )
        key = (tensor, row, col)
        require(key not in values, "duplicate numerical coordinate")
        values[key] = 0 if val == 0 else val
    return values


def numerical_digest(pack):
    """Compute the exact `persona-numerics-v1` digest matching Rust's ModelPackage::numerical_digest."""
    require(isinstance(pack, dict), "malformed model package")
    contract = pack.get("contract")
    hidden_units = pack.get("hidden_units")
    require(isinstance(contract, str) and bool(contract), "malformed model contract")
    require(
        isinstance(hidden_units, int)
        and not isinstance(hidden_units, bool)
        and hidden_units >= 0,
        "malformed model hidden_units",
    )
    coords = coordinates(pack)
    entries = []
    for (tensor, row, col), val in coords.items():
        fval = float(val)
        if fval != 0.0:
            bits = struct.unpack(">Q", struct.pack(">d", fval))[0]
            entries.append((tensor, row, col, bits))
    entries.sort(
        key=lambda item: (
            TENSOR_ORDER.get(item[0], len(TENSOR_ORDER)),
            item[0],
            item[1],
            item[2],
            item[3],
        )
    )
    payload = [
        "persona-numerics-v1",
        contract,
        hidden_units,
        [[t, r, c, b] for (t, r, c, b) in entries],
    ]
    raw = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    return sha(raw)


def verify_rollback_ancestry(db, owner, before, after, call):
    require(isinstance(before, str) and bool(before), f"rollback requires an active predecessor model: {call}")
    cur = before
    seen = {cur}
    while True:
        pkg = require_dict(json.loads(blob(db, cur)), f"malformed ancestor package {cur}: {call}")
        require(pkg.get("persona") == owner, f"ancestor package owner mismatch: {call}")
        pred = pkg.get("predecessor")
        if pred is None:
            raise ValueError(f"rollback target {after} is not a predecessor ancestor of {before}: {call}")
        require(isinstance(pred, str) and bool(pred), f"malformed predecessor digest on {cur}: {call}")
        if pred == after:
            return
        require(pred not in seen, f"cycle detected in model predecessor chain: {call}")
        seen.add(pred)
        cur = pred


def census_source(db, cutoff):
    db.execute("PRAGMA query_only=ON")
    db.execute("BEGIN")
    if cutoff is None:
        v = db.execute("SELECT coalesce(max(rowid),0) FROM versions WHERE kind IN ('persona','candidate')").fetchone()[0]
        e = db.execute("SELECT coalesce(max(seq),0) FROM events WHERE kind IN ('model_changed','import')").fetchone()[0]
    else:
        v, e = cutoff
    previous, pairs, imported_expected, changes, imports = {}, {}, {}, {}, {}
    ledger = hashlib.sha256()
    versions = same_epoch_config = 0
    active = False

    for owner, rev, call, digest in db.execute(
        "SELECT id,revision,invocation,digest FROM versions WHERE kind='persona' AND rowid<=? "
        "ORDER BY id,revision", (v,)
    ):
        ledger.update(encoded(["persona", owner, rev, call, digest]) + b"\n")
        versions += 1
        person = require_dict(json.loads(blob(db, digest)), f"malformed persona record: {owner}@{rev}")
        if "id" in person:
            require(person["id"] == owner, f"persona id mismatch: {owner}@{rev}")
        ep, model = person.get("epoch"), person.get("model")
        require(
            isinstance(ep, int) and not isinstance(ep, bool) and ep >= 0,
            "inconsistent active epoch",
        )
        require(
            model is None or (isinstance(model, str) and bool(model)),
            "inconsistent active epoch",
        )
        require((ep > 0) == (model is not None), "inconsistent active epoch")
        old = previous.get(owner)
        if old is None:
            require(rev == 1, f"persona revisions must start at 1: {owner}@{rev}")
        else:
            require(rev == old[0] + 1, f"non-contiguous persona revision: {owner}@{rev}")
        previous[owner] = (rev, ep, model)
        if ep:
            active = True
        if old is None:
            if ep == 0:
                require(call is None, f"initial E0 persona record must not have invocation: {owner}@{rev}")
            elif ep == 1:
                require(call is None, f"imported E1 persona record must not have invocation: {owner}@{rev}")
                origin = require_dict(
                    person.get("origin"),
                    f"epoch 1 initial persona without E0 requires imported_compass origin: {owner}@{rev}",
                )
                require(
                    origin.get("kind") == "imported_compass" and origin.get("package_digest") == model,
                    f"epoch 1 initial persona without E0 must be imported_compass matching model: {owner}@{rev}",
                )
                imported_expected[owner] = (rev, digest, model)
            else:
                raise ValueError(f"missing predecessor or writer: {owner}@{rev}")
        elif old[1] == ep:
            require(old[2] == model, f"package changed without an epoch: {owner}@{rev}")
            require(call is None, f"unexpected invocation on unchanged epoch: {owner}@{rev}")
            if ep >= 1:
                same_epoch_config += 1
        elif ep == old[1] + 1:
            if ep == 1:
                require(
                    old[1] == 0 and old[2] is None and isinstance(call, str) and bool(call),
                    f"missing predecessor or writer: {owner}@{rev}",
                )
                key = (owner, 1, call)
                require(key not in pairs, f"duplicate character transition: {key}")
                pairs[key] = (rev, None, model)
            else:
                require(
                    old[2] is not None and isinstance(call, str) and bool(call),
                    f"missing predecessor or writer: {owner}@{rev}",
                )
                key = (owner, ep, call)
                require(key not in pairs, f"duplicate character transition: {key}")
                pairs[key] = (rev, old[2], model)
        elif ep < old[1]:
            raise ValueError(f"epoch regressed: {owner}@{rev}")
        else:
            raise ValueError(f"epoch skipped: {owner}@{rev}")

    for seq, work, actor, target, call, digest in db.execute(
        "SELECT seq,work,actor,target,invocation,digest FROM events WHERE kind='import' AND seq<=? "
        "ORDER BY seq", (e,)
    ):
        ev = require_dict(json.loads(blob(db, digest)), f"malformed import event {seq}")
        origin_kind = ev.get("origin")
        if origin_kind == "imported_compass":
            ledger.update(encoded(["import", seq, work, actor, target, call, digest]) + b"\n")
            require(call is None, f"imported_compass event must not have invocation: {seq}")
            require(ev.get("persona") == target, f"import event persona/target mismatch: {seq}")
            ev_epoch = ev.get("epoch")
            require(
                isinstance(ev_epoch, int) and not isinstance(ev_epoch, bool) and ev_epoch == 1,
                f"invalid import epoch at event {seq}",
            )
            expected = imported_expected.pop(target, None)
            require(
                expected is not None,
                f"import event has no matching imported_compass persona: {target} (event {seq})",
            )
            rev, person_digest, model = expected
            require(
                ev.get("wrapper_digest") == model,
                f"import event wrapper_digest mismatch: {target} (event {seq})",
            )
            if ev.get("persona_reference") is not None:
                require(
                    ev["persona_reference"] == f"persona:{target}@{rev}:{person_digest}",
                    f"import event persona_reference mismatch: {target} (event {seq})",
                )
            if ev.get("model_object") is not None:
                require(
                    strip_object_prefix(ev["model_object"]) == model,
                    f"import event model_object mismatch: {target} (event {seq})",
                )
            b = require_dict(json.loads(blob(db, model)), f"malformed imported package: {target}")
            require(b.get("persona") == target, f"imported package owner mismatch: {target}")
            require(
                b.get("predecessor") is None,
                f"imported package must not retain workspace predecessor: {target}",
            )
            after_numerical = numerical_digest(b)
            require(
                ev.get("numerical_digest") == after_numerical,
                f"import event numerical_digest mismatch: {target} (event {seq})",
            )
            imp_key = f"import:{target}:{seq}:{digest[:16]}"
            imports[imp_key] = dict(
                owner=target,
                epoch=1,
                event=seq,
                event_sha256=digest,
                source=ev.get("source"),
                original_owner=ev.get("original_owner"),
                original_wrapper_digest=ev.get("original_wrapper_digest"),
                original_predecessor=ev.get("original_predecessor"),
                vault_epoch=ev.get("vault_epoch"),
                after=model,
                after_numerical=after_numerical,
                shape=[b["contract"], b["hidden_units"]],
            )
        elif origin_kind == "imported_prose":
            ledger.update(encoded(["import", seq, work, actor, target, call, digest]) + b"\n")
            require(call is None, f"imported_prose event must not have invocation: {seq}")
            require(ev.get("persona") == target, f"import event persona/target mismatch: {seq}")

    require(
        not imported_expected,
        f"imported_compass personas with no matching import event: {sorted(imported_expected)}",
    )

    for seq, work, owner, target, call, digest in db.execute(
        "SELECT seq,work,actor,target,invocation,digest FROM events WHERE kind='model_changed' AND seq<=? "
        "ORDER BY seq", (e,)
    ):
        ledger.update(encoded(["model_changed", seq, work, owner, target, call, digest]) + b"\n")
        require(target == owner, f"model_changed target/actor mismatch at event {seq}")
        ev = require_dict(json.loads(blob(db, digest)), f"malformed model_changed event {seq}")
        ep, model = ev.get("epoch"), ev.get("model")
        require(
            isinstance(ep, int) and not isinstance(ep, bool) and ep > 0,
            f"invalid model change at event {seq}",
        )
        require(isinstance(model, str) and bool(model), f"invalid model digest at event {seq}")
        require(isinstance(call, str) and bool(call), f"missing invocation on model_changed event {seq}")
        transition = pairs.pop((owner, ep, call), None)
        require(transition is not None, f"change event has no matching persona transition: {call}")
        rev, before, after = transition
        require(after == model, f"event and persona disagree: {call}")
        require(
            "previous_package" in ev and ev["previous_package"] == before,
            f"previous_package mismatch: {call}",
        )
        row = db.execute(
            "SELECT work,actor,state,snapshot,response,receipt FROM invocations WHERE id=?",
            (call,),
        ).fetchone()
        require(row and row[:3] == (work, owner, "accepted"), f"missing accepted owner decision: {call}")
        snap, reply, receipt = row[3:]
        s = require_dict(json.loads(blob(db, snap)), f"malformed snapshot object: {call}")
        y = require_dict(json.loads(blob(db, reply)), f"malformed response object: {call}")
        require(isinstance(receipt, str) and bool(receipt), f"missing or invalid receipt digest: {call}")
        rec_obj = require_dict(json.loads(blob(db, receipt)), f"malformed receipt object: {call}")
        audit = require_dict(rec_obj.get("audit"), f"missing receipt audit metadata: {call}")
        require(
            audit.get("invocation_id") == call and rec_obj.get("response_completed") is True,
            f"receipt does not prove completed invocation: {call}",
        )
        choice = normalize_next_model(ev.get("choice"), f"malformed choice in event {seq}")
        decision_choice = normalize_next_model(
            y.get("next_model"), f"malformed next_model in response: {call}"
        )
        snap_epoch = s.get("epoch")
        require(
            not isinstance(snap_epoch, bool)
            and (s.get("invocation"), s.get("work"), s.get("actor"), snap_epoch, s.get("model"))
            == (call, work, owner, ep - 1, before),
            f"pre-change input mismatch: {call}",
        )
        expected_model = strip_object_prefix(choice.get("expected_model"))
        require(
            y.get("invocation") == call
            and decision_choice == choice
            and expected_model == before,
            f"decision and event disagree: {call}",
        )
        b = require_dict(json.loads(blob(db, after)), f"malformed successor package: {call}")
        require(b.get("persona") == owner, f"package owner mismatch: {call}")
        right = coordinates(b)
        after_numerical = numerical_digest(b)
        if before is None:
            require(b.get("predecessor") is None, f"initial package must have null predecessor: {call}")
            before_numerical = None
            edits = [[*k, 0, right[k]] for k in sorted(right) if right[k] != 0]
            shape = [None, [b["contract"], b["hidden_units"]]]
            numerical_change = None
        else:
            a = require_dict(json.loads(blob(db, before)), f"malformed predecessor package: {call}")
            require(a.get("persona") == owner, f"package owner mismatch: {call}")
            left = coordinates(a)
            before_numerical = numerical_digest(a)
            edits = [
                [*k, left.get(k, 0), right.get(k, 0)]
                for k in sorted(left.keys() | right.keys())
                if left.get(k, 0) != right.get(k, 0)
            ]
            shape = [[a["contract"], a["hidden_units"]], [b["contract"], b["hidden_units"]]]
            numerical_change = before_numerical != after_numerical
        if "numerical" in ev:
            require(ev["numerical"] == after_numerical, f"event numerical digest mismatch: {call}")
        if "prior_numerical" in ev:
            require(
                ev["prior_numerical"] == before_numerical,
                f"event prior_numerical digest mismatch: {call}",
            )
        if "numerical_change" in ev:
            require(
                ev["numerical_change"] is numerical_change,
                f"event numerical_change mismatch: {call}",
            )
        if choice["kind"] == "activate":
            require(b.get("predecessor") == before, f"activated package predecessor mismatch: {call}")
        elif choice["kind"] == "rollback":
            require(before is not None, f"cannot rollback from epoch 0: {call}")
            rb_target = strip_object_prefix(choice.get("model"))
            require(
                rb_target == after,
                f"rollback target disagrees with activated model: {call}",
            )
            verify_rollback_ancestry(db, owner, before, after, call)
        else:
            raise ValueError(f"unknown transition: {call}")
        require(call not in changes, f"reused change decision: {call}")
        changes[call] = dict(
            owner=owner,
            epoch=ep,
            event=seq,
            event_sha256=digest,
            work=work,
            revision=rev,
            choice=choice["kind"],
            candidate=choice.get("candidate"),
            before=before,
            after=after,
            before_numerical=before_numerical,
            after_numerical=after_numerical,
            edits=edits,
            shape=shape,
            numerical_change=numerical_change,
            snapshot=snap,
            response=reply,
            receipt=receipt,
        )
    require(not pairs, f"character transitions with no matching change event: {list(pairs)}")

    all_candidates, initial_candidates, revision_candidates = {}, {}, {}
    for i, call, digest in db.execute(
        "SELECT id,invocation,digest FROM versions WHERE kind='candidate' AND revision=1 AND rowid<=? "
        "ORDER BY id", (v,)
    ):
        record = require_dict(json.loads(blob(db, digest)), f"malformed candidate record: {i}")
        ref = f"candidate:{i}@1"
        cand_entry = dict(
            owner=record["owner"],
            writer=call,
            predecessor=record.get("predecessor"),
            model=record["model"],
            record_sha256=digest,
        )
        all_candidates[ref] = cand_entry
        if cand_entry["predecessor"] is None:
            initial_candidates[ref] = cand_entry
        else:
            revision_candidates[ref] = cand_entry
        ledger.update(encoded([ref, call, digest]) + b"\n")

    for call, change in changes.items():
        if change["choice"] == "activate":
            cand_ref = change["candidate"]
            require(
                isinstance(cand_ref, str) and cand_ref in all_candidates,
                f"missing candidate record {cand_ref}: {call}",
            )
            c = all_candidates[cand_ref]
            require(
                (c["owner"], c["predecessor"], c["model"])
                == (change["owner"], change["before"], change["after"]),
                f"wrong candidate: {call}",
            )
        else:
            require(change["choice"] == "rollback", f"unknown transition: {call}")

    category = "active" if active else "no_persona_records" if not versions else "not_activated"
    return (
        dict(
            cutoff=[v, e],
            history_sha256=ledger.hexdigest(),
            category=category,
            persona_versions=versions,
            unchanged_later_configuration=same_epoch_config,
            imports=sorted(imports),
            changes=sorted(changes),
            initial_candidates=sorted(initial_candidates),
            revision_candidates=sorted(revision_candidates),
        ),
        imports,
        changes,
        initial_candidates,
        revision_candidates,
    )


def survey(paths, frozen=None):
    sources, imports, changes, initial_candidates, revision_candidates, inodes = {}, {}, {}, {}, {}, set()
    for p in sorted({Path(p).expanduser().resolve(strict=True) for p in paths}):
        st = p.stat()
        require(stat.S_ISREG(st.st_mode), f"{p}: not a regular file")
        if (st.st_dev, st.st_ino) in inodes:
            continue
        inodes.add((st.st_dev, st.st_ino))
        key = locator(p)
        try:
            cutoff = None if frozen is None else frozen["sources"][key]["cutoff"]
            with closing(sqlite3.connect(p.as_uri() + "?mode=ro", uri=True)) as db:
                entry, found_imports, found, proposed_initial, proposed_revision = census_source(db, cutoff)
            sources[key] = entry
            for imp_key, imp in found_imports.items():
                require(imports.setdefault(imp_key, imp) == imp, f"contradictory copies of {imp_key}")
            for call, change in found.items():
                require(changes.setdefault(call, change) == change, f"contradictory copies of {call}")
            for ref, proposal in proposed_initial.items():
                require(
                    initial_candidates.setdefault(ref, proposal) == proposal,
                    f"contradictory copies of {ref}",
                )
            for ref, proposal in proposed_revision.items():
                require(
                    revision_candidates.setdefault(ref, proposal) == proposal,
                    f"contradictory copies of {ref}",
                )
        except (KeyError, TypeError, ValueError, sqlite3.Error) as err:
            raise ValueError(f"{p}: {err}") from err
    require(sources, "no Studio databases supplied")
    totals = dict(
        sources=len(sources),
        categories=dict(Counter(x["category"] for x in sources.values())),
        sources_with_changes=sum(bool(x["changes"]) for x in sources.values()),
        change_occurrences=sum(len(x["changes"]) for x in sources.values()),
        distinct_decisions=len(changes),
        initial_activations=sum(x["before"] is None for x in changes.values()),
        distinct_imports=len(imports),
        choices=dict(Counter(x["choice"] for x in changes.values())),
        numerical_changes=sum(x["numerical_change"] is True for x in changes.values()),
        initial_candidates=len(initial_candidates),
        revision_candidates=len(revision_candidates),
        distinct_activated_candidates=len(
            {x["candidate"] for x in changes.values() if x["candidate"]}
        ),
    )
    result = dict(
        format="studio-character-history-v1",
        totals=totals,
        sources=sources,
        imports=imports,
        transitions=changes,
        initial_candidates=initial_candidates,
        revision_candidates=revision_candidates,
    )
    if frozen is not None:
        require(result == frozen, "replay differs from the frozen history index")
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("databases", nargs="*", type=Path)
    parser.add_argument("--list", type=Path, help="text file with one database path per line")
    parser.add_argument("--as-of", type=Path, help="reproduce this report at its saved boundaries")
    args = parser.parse_args()
    paths = args.databases + (load_path_list(args.list) if args.list else [])
    report = survey(paths, json.loads(args.as_of.read_bytes()) if args.as_of else None)
    print(json.dumps(report, indent=2, sort_keys=True))
