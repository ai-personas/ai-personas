"""Unit tests for scripts/personas_studio.py."""

from __future__ import annotations

import json
import os
import stat
import sys
from pathlib import Path
from unittest import mock

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import personas_studio as studio  # noqa: E402


def test_build_task_args_prevents_flag_injection_and_validates_inputs() -> None:
    # Hyphen-prefixed need MUST follow `--` so clap never parses it as a flag
    args = studio.build_task_args("--from-edition evil - fix bug", "persona-1, persona-2")
    assert args == ["request", "--invite=persona-1,persona-2", "--", "--from-edition evil - fix bug"]

    # Empty need rejected
    with pytest.raises(ValueError, match="desired result"):
        studio.build_task_args("   ", "persona-1")

    # Empty invite rejected
    with pytest.raises(ValueError, match="Invite at least one"):
        studio.build_task_args("Implement feature", " , ")

    # Hyphen-prefixed invitee rejected (prevents flag smuggling)
    with pytest.raises(ValueError, match="cannot start with '-'"):
        studio.build_task_args("Implement feature", "--from-edition")


def test_build_social_args_prevents_flag_injection_and_handles_optional_topic() -> None:
    # Hyphen-prefixed topic uses `--topic=...` form
    args = studio.build_social_args("--invite=evil", "persona-1")
    assert args == ["social", "--invite=persona-1", "--topic=--invite=evil"]

    # Empty topic omits `--topic`
    args_empty = studio.build_social_args("   ", "persona-1, persona-2")
    assert args_empty == ["social", "--invite=persona-1,persona-2"]

    # Empty invite rejected
    with pytest.raises(ValueError, match="Invite at least one"):
        studio.build_social_args("Hello", "")


def test_parse_repl_args_blocks_global_override_flags() -> None:
    assert studio.parse_repl_args("status") == ["status"]
    assert studio.parse_repl_args("request --invite=p1 -- -hello") == ["request", "--invite=p1", "--", "-hello"]
    assert studio.parse_repl_args("--help") == ["--help"]

    for forbidden in (
        "status --state-root /tmp/evil",
        "status --state-root=/tmp/evil",
        "status --operator admin",
        "status --operator=admin",
        "status --neural",
        "--state-root /tmp/evil status",
    ):
        with pytest.raises(ValueError):
            studio.parse_repl_args(forbidden)

    # Global flag names appearing AFTER `--` positional terminator are safe positional text
    assert studio.parse_repl_args("request --invite=p1 -- --state-root") == [
        "request",
        "--invite=p1",
        "--",
        "--state-root",
    ]


def test_ensure_launcher_and_call_flag_isolation(tmp_path: Path) -> None:
    missing = tmp_path / "does-not-exist"
    with mock.patch.object(studio, "LAUNCHER", missing):
        with pytest.raises(ValueError, match="launcher not found"):
            studio.ensure_launcher()

    fake_launcher = tmp_path / "personas"
    fake_launcher.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_launcher.chmod(fake_launcher.stat().st_mode | stat.S_IXUSR)

    fake_proc = mock.Mock(returncode=0, stdout='{"ok": true}', stderr="")
    with (
        mock.patch.object(studio, "LAUNCHER", fake_launcher),
        mock.patch.object(studio.subprocess, "run", return_value=fake_proc) as mock_run,
    ):
        out = studio.call(tmp_path / "-weird-root", "-op", ["status"], capture=True)
    assert out == {"ok": True}
    cmd = mock_run.call_args[0][0]
    assert cmd[1] == "--neural"
    assert cmd[2].startswith("--state-root=")
    assert cmd[3] == "--operator=-op"


def test_list_saved_workspaces_deduplicates_symlinks_and_ignores_empty_strings(tmp_path: Path) -> None:
    state_home = tmp_path / "state"
    lib = state_home / "ai-personas/editable-workspaces"
    recent = state_home / "ai-personas/recent-workspaces"
    ws1 = lib / "alpha"
    ws1.mkdir(parents=True)
    (ws1 / "neural.sqlite").write_text("", encoding="utf-8")

    # Symlink pointing to ws1 stored in recent-workspaces must deduplicate
    sym = tmp_path / "alpha-link"
    os.symlink(ws1, sym)
    recent.mkdir(parents=True)
    (recent / "1.json").write_text(json.dumps(str(sym)), encoding="utf-8")
    # Empty string in recent-workspaces must NOT resolve to CWD
    (recent / "2.json").write_text(json.dumps(""), encoding="utf-8")
    (recent / "3.json").write_text(json.dumps("   "), encoding="utf-8")

    # Second workspace with colliding basename `alpha` in another folder
    ws2 = tmp_path / "other/alpha"
    ws2.mkdir(parents=True)
    (ws2 / "neural.sqlite").write_text("", encoding="utf-8")
    (recent / "4.json").write_text(json.dumps(str(ws2)), encoding="utf-8")

    saved, _ = studio.list_saved_workspaces(state_home=state_home)
    assert saved == sorted([ws1.resolve(), ws2.resolve()])


def test_setup_validates_key_file_and_reprompts_empty_persona(tmp_path: Path) -> None:
    fake_launcher = tmp_path / "personas"
    fake_launcher.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_launcher.chmod(fake_launcher.stat().st_mode | stat.S_IXUSR)

    workdir = tmp_path / "work"
    workdir.mkdir()

    # Empty key file path must raise ValueError instead of turning into Path(".")
    answers = iter(
        [
            str(workdir),  # working dir
            "",  # empty name -> re-prompts!
            "",  # empty seed -> re-prompts!
            "Ada",  # valid name
            "Curious architect",  # valid seed
            "n",  # add another persona?
            "key",  # mode
            "",  # empty key file -> MUST raise ValueError
        ]
    )
    with (
        mock.patch.object(studio, "LAUNCHER", fake_launcher),
        mock.patch("builtins.input", side_effect=lambda _p="": next(answers)),
    ):
        with pytest.raises(ValueError, match="private OpenAI key file"):
            studio.setup(tmp_path / "ws", "user")


def test_summary_handles_partial_schema_without_keyerror(capsys: pytest.CaptureFixture[str]) -> None:
    studio.summary({"personas": [{"body": {"id": "p1"}}], "work": [{}]})
    out = capsys.readouterr().out
    assert "p1" in out
    assert "0 deliveries · 0 accepted decisions" in out
