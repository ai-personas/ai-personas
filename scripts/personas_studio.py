"""Interactive terminal for the same native commands and workspace as Personas Desktop."""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import uuid


LAUNCHER = Path(__file__).resolve().parents[1] / "personas"
BLOCKED_REPL_GLOBAL_FLAGS = frozenset({"--state-root", "--operator", "--neural"})


def ensure_launcher():
    if not (LAUNCHER.is_file() and os.access(LAUNCHER, os.X_OK)):
        raise ValueError(f"Personas launcher not found or not executable: {LAUNCHER}")


def validate_invite_list(raw):
    items = [part.strip() for part in str(raw or "").split(",") if part.strip()]
    if not items:
        raise ValueError("Invite at least one persona ID (comma-separated).")
    for item in items:
        if item.startswith("-"):
            raise ValueError(f"Invalid persona ID (cannot start with '-'): {item}")
    return ",".join(items)


def build_task_args(text, invited):
    clean_text = str(text or "").strip()
    if not clean_text:
        raise ValueError("Enter a desired result for a task.")
    clean_invited = validate_invite_list(invited)
    return ["request", f"--invite={clean_invited}", "--", clean_text]


def build_social_args(text, invited):
    clean_invited = validate_invite_list(invited)
    clean_text = str(text or "").strip()
    args = ["social", f"--invite={clean_invited}"]
    if clean_text:
        args.append(f"--topic={clean_text}")
    return args


def parse_repl_args(line):
    tokens = shlex.split(line)
    if not tokens:
        raise ValueError("Enter a workspace command.")
    if tokens[0].startswith("-") and tokens[0] not in ("-h", "--help"):
        raise ValueError(f"Commands cannot start with a flag: {tokens[0]}")
    for tok in tokens:
        if tok == "--":
            break
        flag_name = tok.split("=", 1)[0]
        if flag_name in BLOCKED_REPL_GLOBAL_FLAGS:
            raise ValueError(f"Flag {flag_name} cannot be overridden inside a workspace session.")
    return tokens


def ask(label, default=""):
    suffix = f" [{default}]" if default else ""
    return input(f"{label}{suffix}\n› ").strip() or default


def call(root, operator, args, capture=False):
    ensure_launcher()
    cmd = [
        str(LAUNCHER),
        "--neural",
        f"--state-root={root}",
        f"--operator={operator}",
        *args,
    ]
    if not capture:
        returncode = subprocess.run(cmd).returncode
        if returncode:
            print(f"Command exited with status {returncode}.", file=sys.stderr)
        return returncode
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.returncode:
        raise ValueError(result.stderr.strip() or "The command failed.")
    return json.loads(result.stdout)


def list_saved_workspaces(state_home=None):
    home = Path(state_home) if state_home is not None else Path(
        os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state"
    )
    library = home / "ai-personas/editable-workspaces"
    saved = set()
    for p in library.glob("*/neural.sqlite"):
        try:
            saved.add(p.parent.resolve())
        except OSError:
            continue
    for entry in (library.parent / "recent-workspaces").glob("*.json"):
        try:
            raw = json.loads(entry.read_text(encoding="utf-8"))
            if not isinstance(raw, str) or not raw.strip():
                continue
            path = Path(raw).expanduser().resolve()
            if (path / "neural.sqlite").is_file():
                saved.add(path)
        except (ValueError, TypeError, OSError):
            continue
    return sorted(saved), library


def choose_workspace():
    saved, library = list_saved_workspaces()
    name_counts = Counter(p.name for p in saved)
    for i, path in enumerate(saved, 1):
        label = f"{path.name} ({path.parent})" if name_counts[path.name] > 1 else path.name
        print(f"  {i}  {label}")
    choice = ask("Choose a saved number, enter a folder, or enter new", "new")
    if choice == "new":
        return library / f"workspace-{uuid.uuid4().hex}"
    if choice.isdecimal() and 1 <= int(choice) <= len(saved):
        return saved[int(choice) - 1]
    return Path(choice).expanduser()

def remember_workspace(root):
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    recent = state / "ai-personas/recent-workspaces"
    recent.mkdir(mode=0o700, parents=True, exist_ok=True)
    root = root.resolve()
    key = hashlib.sha256(os.fsencode(root)).hexdigest()
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=recent, delete=False) as stage:
            temporary = Path(stage.name)
            stage.write(json.dumps(str(root)).encode("utf-8"))
            stage.flush()
        os.replace(temporary, recent / (key + ".json"))
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def setup(root, operator):
    ensure_launcher()
    print(f"New workspace at {root}")
    working_raw = ask("Existing shared working directory", str(Path.cwd()))
    working = Path(working_raw).expanduser()
    if not working_raw or not working.is_dir():
        raise ValueError("Choose an existing working directory.")
    profiles = []
    while True:
        name = ask("Persona display name")
        seed = ask("Initial character and temperament")
        if not name or not seed:
            print("Each persona needs a display name and starting character. Please try again.", file=sys.stderr)
            continue
        profiles.append({"id": f"persona-{len(profiles) + 1}", "label": name, "seed": seed})
        if ask("Add another persona? (y/n)", "n").lower() not in ("y", "yes"):
            break
    mode = ask("Use an OpenAI key file or existing provider configuration? (key/config)", "key")
    if mode == "key":
        cred_raw = ask("Private OpenAI key file")
        if not cred_raw:
            raise ValueError("Provide a valid path to a private OpenAI key file.")
        credential = Path(cred_raw).expanduser()
        if not credential.is_file():
            raise ValueError(f"Private OpenAI key file not found: {credential}")
        model = ask("Exact model")
        if not model:
            raise ValueError("Provide an exact model name.")
        effort = ask("Reasoning effort", "low")
        args = [
            f"--platform-key-file={credential}",
            f"--model={model}",
            f"--effort={effort}",
        ]
    elif mode == "config":
        cfg_raw = ask("Provider configuration file")
        if not cfg_raw:
            raise ValueError("Provide a valid path to a provider configuration file.")
        cfg_path = Path(cfg_raw).expanduser()
        if not cfg_path.is_file():
            raise ValueError(f"Provider configuration file not found: {cfg_path}")
        args = [f"--provider-config={cfg_path}"]
    else:
        raise ValueError("Choose key or config.")
    with tempfile.TemporaryDirectory(prefix="personas-seeds-") as temporary:
        seeds = Path(temporary) / "profiles.json"
        seeds.write_text(json.dumps({"personas": profiles}), encoding="utf-8")
        call(
            root,
            operator,
            ["init", f"--seeds={seeds}", f"--working-directory={working}", *args],
            True,
        )


def summary(state):
    if not isinstance(state, dict):
        raise ValueError("Invalid workspace status payload.")
    for item in state.get("personas") or []:
        p = item.get("body") if isinstance(item, dict) else None
        if not isinstance(p, dict):
            continue
        print(
            f"  {p.get('label', '?')} · {p.get('id', '?')} · "
            f"{p.get('lifecycle', '?')} · epoch {p.get('epoch', '?')}"
        )
    for item in state.get("work") or []:
        w = item.get("body") if isinstance(item, dict) else None
        if not isinstance(w, dict):
            continue
        title = w.get("original_need") or "Open conversation"
        print(f"  {w.get('id', '?')}  {title}")
    deliveries = state.get("deliveries") or []
    invocations = state.get("invocations") if isinstance(state.get("invocations"), dict) else {}
    print(f"{len(deliveries)} deliveries · {invocations.get('accepted', 0)} accepted decisions")


def session(root, operator):
    ensure_launcher()
    if not (root / "neural.sqlite").is_file():
        setup(root, operator)
    summary(call(root, operator, ["status"], True))
    try:
        remember_workspace(root)
    except OSError as error:
        print(f"Could not save this folder in the workspace library. {error}", file=sys.stderr)
    print("Enter task, social, summary, help or a native workspace command. Enter quit to leave.")
    while True:
        try:
            line = input("studio › ").strip()
            if line in ("q", "quit", "exit"):
                return
            if not line:
                continue
            if line == "summary":
                summary(call(root, operator, ["status"], True))
                continue
            if line in ("task", "social"):
                text = ask("Desired result" if line == "task" else "Opening topic (optional)")
                invited = ask("Invite persona IDs, separated by commas")
                args = build_task_args(text, invited) if line == "task" else build_social_args(text, invited)
                call(root, operator, args)
            else:
                args = ["--help"] if line == "help" else parse_repl_args(line)
                call(root, operator, args)
        except ValueError as error:
            print(error, file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description="Open a numerical Personas Studio workspace.")
    parser.add_argument("--state-root", dest="root", type=Path)
    parser.add_argument("--operator", default="user")
    options = parser.parse_args()
    print("PERSONAS  /  STUDIO")
    root = options.root.expanduser() if options.root else choose_workspace()
    session(root, options.operator)


if __name__ == "__main__":
    try:
        main()
    except (EOFError, KeyboardInterrupt):
        print()
    except (ValueError, OSError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
