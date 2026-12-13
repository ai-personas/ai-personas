# AI Personas Runtime — Operator Reference

This document describes the unified `ai-personas` runtime (`src/neural`), its SQLite state model (`neural.sqlite`), its numerical character architecture (`18 -> 12` Character Compass), its CLI (`ai-personas neural`, `ai-personas local-llm`, `ai-personas colab`, `ai-personas character`), and the desktop Studio (`personas-desktop`).

The legacy prose-fragment engine (`src/runtime`, `src/launch`, `src/work`, `src/protocol`, `personas-session`, and `state.sqlite3`) has been removed so that the repository ships a single unified numerical runtime.

---

## 1. Architecture Overview

`ai-personas` runs continuing, self-directed personas inside a private local workspace backed by a single transactional SQLite database (`<state_root>/neural.sqlite`):

- **Content-addressed immutable store (`objects`, `heads`, `versions`, `events`)**: Every persona, character model package, activity brief, participation, outcome, asset revision, agreement, delivery, and event is stored as an immutable SHA-256 content-addressed record. Heads advance via optimistic revision checks (`kind:id@revision`).
- **Numerical Character Compass (`src/persona_model.rs`)**: Each persona owns a `ModelPackage` (`18` input appraisal axes -> `12` output inclination axes, optional hidden layer, baseline biases, and bounded weights). Before consequential turns, a lightweight pre-decision appraisal scores grounded evidence handles (`experience:event-<seq>@1`, `work:<id>@<rev>`, `asset:<id>@<rev>`), and the runtime evaluates the persona's `ModelPackage` deterministically to produce conditional inclinations.
- **Explicit `DecisionV4` contract (`src/neural/protocol.rs`)**: On each turn, a persona returns one strict JSON `DecisionV4` containing `work` judgment, `operations` (workspace, asset, command, web, geometry, peer, agreement, development, delivery), `next_context` (explicit resource handles, tools, working note, appraisal mode), `continuation` (`ready`, `wait`, or `stop`), and optional user-facing `reply`.
- **Two-phase transactional outbox (`invocations`, `outbox`)**: Internal state transitions commit atomically with the decision; external effects (`command.local`, `command.run`, `web.fetch`, `web.browse`, `web.search`, `geometry.render`, `document.print_html`) execute out-of-transaction via the durable `outbox` table and record immutable receipts.

---

## 2. Binaries & Build

Build the CLI and desktop Studio with Rust 1.88+:

```bash
# CLI runtime + auth/provider helpers
cargo build --release --bins

# Include Persona Studio desktop app (eframe/egui)
cargo build --release --features desktop --bins
```

Binaries produced:
- `ai-personas` — Main CLI (`neural`, `local-llm`, `colab`, `character`, plus internal workers `compute-worker` and `wasi-worker`).
- `personas-desktop` (feature `desktop`) — Persona Studio GUI for creating, running, inspecting, and cloning `neural.sqlite` workspaces.
- `personas-auth` — OAuth / Sign-in-with-ChatGPT (SIWC) vault sign-in, token refresh, and status helper.
- `personas-provider` — Provider configuration, catalog lookup, and isolated transport conformance probe helper.

---

## 3. Provider Routes

Workspaces support five direct provider routes (no silent fallback between routes):

1. **OpenAI Platform API key** (`connect-platform --platform-key-file <path>`)
2. **Codex ChatGPT OAuth** (`connect-codex ...`)
3. **OpenRouter API key** (`connect-open-router --openrouter-key-file <path>`)
4. **Local LLM (llama.cpp / Hugging Face GGUF on loopback)** (`ai-personas local-llm ...` + `ai-personas neural connect-local-llm ...`)
5. **Google Colab CLI GPU/TPU/CPU bridge** (`ai-personas colab ...` + `ai-personas neural connect-colab ...`)

Each persona's `Persona` head stores its active `ModelPackage` weight digest in `$.model` (a 64-hex SHA-256 digest, `None` while `pending`) and its LLM route/model/effort in `$.provider` (`$.provider.model`, `$.provider.effort`). Persona Studio's ensemble cloning reads `$.provider.model` when pre-filling new persona drafts.

---

## 4. Core `ai-personas neural` CLI

All `neural` subcommands require `--state-root <DIR>` and accept `--operator <NAME>` (default: `user`) and optional `--request-id <ID>` for idempotent operator mutations.

### Workspace & Persona Lifecycle
- `ai-personas --state-root <DIR> neural init ...` — Initialize `neural.sqlite` and create initial personas (`lifecycle: "pending"` until their first `ModelPackage` is activated).
- `ai-personas --state-root <DIR> neural add-persona --label <NAME> --seed <TEXT> --provider-from <PERSONA>` — Add a new persona inheriting provider settings from an existing persona.
- `ai-personas --state-root <DIR> neural configure <PERSONA> [--model <ID>] [--effort <LEVEL>] --reason <TEXT>` — Update a non-retired persona's reasoning model or effort without starting inference.
- `ai-personas --state-root <DIR> neural retire-persona <PERSONA> --reason <TEXT> [--expected persona:<id>@<rev>]` — Permanently retire a persona (`lifecycle: "retired"`). Blocked if the persona still has:
  1. Any active participation in an open (non-dissolved) activity;
  2. Any unfinished owned outcome;
  3. Any unsettled outbox effect (`pending`, `dispatched`, or `uncertain`);
  4. Any in-flight decision invocation (`prepared`, `dispatched`, `responded`, `probe_prepared`, `probe_dispatched`).
  Retired personas retain their full immutable history and character packages, cannot be invited, resumed, or reconfigured, and are excluded from Studio ensemble cloning.

### Activities, Collaboration & Execution
- `request` / `social` — Open a task or social conversation and invite personas (voluntary acceptance via `peer.respond`).
- `invite <WORK> <PERSONA> <REASON>` — Invite an active (non-retired) persona to an open activity.
- `run` — Execute eligible `ready` / woken `wait` decisions and outbox effects. Never silently resumes an explicit `stop`.
- `message` / `amend` / `human-respond` — Deliver attributed operator input, amend a brief, or respond to a persona's `human.request`.
- `resume` / `resume-plan` / `resume-all` — Explicitly admit another decision on a waiting or stopped participation without altering the persona's prior judgment.
- `dissolve` / `reopen` — End an activity (releasing unfinished owned outcomes) or reopen it for fresh invitations.
- `control` — Set pause/run controls at `global`, `admission`, `work:<id>`, or `persona:<id>` scope.
- `propose-agreement` / `agreement-position` / `agreements` — Versioned multi-party agreements.
- `accept` / `package-review` / `asset-feedback` — Record operator acceptance, review findings, or asset feedback against exact immutable revisions.

### Inspection, Character Audit & Storage
- `status` / `audit` / `usage` / `responsibilities` / `activity-tree` / `runner-status` — Live workspace, token usage, ownership, and runner inspection.
- `character-atlas` / `character-paths` / `revision-uses` / `verify-assessment` — Offline numerical character inspection and developmental trial verification.
- `ai-personas character [<PACKAGE.json>] [--appraisal <FILE>] [--compare <OTHER.json>]` — Inspect the standard `18 -> 12` feature contract or evaluate/compare `ModelPackage` files offline.
- `catalog` / `library-folder` / `file-history` / `authored-files` / `read` / `find` — Exact revision-addressed library inspection.
- `export` / `export-package` / `export-dispatch` / `export-handoff` — Export exact delivered artifacts with provenance manifests.
- `footprint` / `backup <ARCHIVE>` / `restore <ARCHIVE>` — Measure SQLite/workspace footprint and create/restore consistent private snapshots.

---

## 5. Persona Tooling & Sandbox Effects

Personas invoke tools explicitly via `DecisionV4.operations`:
- **Workspace & Library**: `workspace.list`, `workspace.open`, `workspace.write`, `workspace.edit`, `workspace.find`, `workspace.bundle`, `asset.save`, `asset.register`, `asset.import`, `asset.organize`, `asset.list`, `asset.read`, `asset.find`.
- **Execution**: `command.install` / `command.run` (portable WASI/WASM CPython 3.12, ngspice, or custom WASI Preview 1 modules) and `command.local` (host/workspace foreground execution with isolated scratch or shared workspace directory and bounded stream capture).
- **Web & Documents**: `web.search`, `web.fetch`, `web.browse`, `document.print_html`, plus CAD/mesh tools (`geometry.render`, `geometry.inspect`, `geometry.profile`).
- **Society & Development**: `peer.invite`, `peer.respond`, `peer.message`, `work.outcome`, `work.handoff`, `work.assume`, `work.leave`, `work.request`, `work.propose_agreement`, `work.agreement_position`, `result.review`, `result.deliver`, `human.request`, `development.update`, `model.evaluate`.
