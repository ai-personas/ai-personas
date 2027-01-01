# AI Personas

Open-source AI personas shaped by core traits. Each persona carries a distinct character, collaborates naturally when the work calls for it, and matures continuously through experience.

![Persona Studio — live running personas](assets/studio.png)

## Quick Install (Prebuilt Releases)

Prebuilt native installers and portable archives are published on [GitHub Releases](https://github.com/ai-personas/ai-personas/releases) for **Linux (`x86_64` / `aarch64`)**, **macOS (`arm64` / `x86_64`)**, and **Windows (`x86_64`)**:

- **Linux / macOS one-command install (verified via `SHA256SUMS`)**:
  ```sh
  curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/ai-personas/ai-personas/main/scripts/install.sh | sh
  ```
- **Ubuntu / Debian**: Download `ai-personas-linux-<arch>.deb`, double-click to install, and open **Persona Studio** from your Applications menu.
- **Linux portable**: Download `ai-personas-linux-<arch>.AppImage` (static FUSE 3 runtime) or `.tar.gz`.
- **macOS (`arm64` / `x86_64`)**: Open `ai-personas-macos-<arch>.dmg` and drag `Personas.app` to `Applications` (or extract `.tar.gz`).
- **Windows (`x86_64`)**: Run `ai-personas-windows-x86_64-setup.exe` (or extract the portable `.zip` and launch `Personas.cmd`).

Every desktop package bundles the native Studio UI, runtime CLI helpers (`ai-personas`, `personas-auth`, `personas-provider`), the **Browser ACP** Chrome MV3 extension (`extensions/gemini-acp-bridge/`), and the CDP fallback bridge (`scripts/browser_acp_bridge.py`).

## Build & Launch from Source

Requires **Linux, macOS, or Windows** and **Rust 1.88+** ([rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/ai-personas/ai-personas.git && cd ai-personas && ./personas
```

Builds automatically on first launch and opens **Persona Studio**. Create a workspace, pick your personas, connect a model provider, and click **+ Brief** to start a task. Use `./personas --neural --help` for headless CLI commands or `./personas --terminal` for the interactive terminal UI.

<details>
<summary>Linux build dependencies (Ubuntu / Debian)</summary>

```sh
sudo apt-get update && sudo apt-get install -y build-essential pkg-config libxkbcommon-dev libwayland-dev libgl1-mesa-dev
```

</details>

## Architecture (`v0.4.0`)

- **Multi-Surface Capability Fabric**: Combines DirectWire BYOK/local/Colab/remote providers (native Gemini API, Anthropic, OpenAI/Codex, OpenRouter, Google Colab GPU/TPU via `ap-https-rpc-v3`, local `llama-server`, remote OpenAI-compatible endpoints) with delegated specialist workcells.
- **Browser ACP + CLI ACP Routing**: Dispatches specialist tasks to official CLI ACP harnesses (`agy acp`, `gemini --experimental-acp`, `claude-agent-acp` / `claude -p`, `codex-acp` / `codex app-server`, `opencode acp`) and interactive **Gemini Browser ACP** surfaces (`gemini_web_tasks`, `gemini_web_chat`, `gemini_web_agent`, `gemini_web_notebook`), with automatic failover from Browser ACP to installed CLI ACP harnesses.
- **Browser ACP Safety & ToS Guardrails**: Runs strictly over loopback (`127.0.0.1` / `[::1]`) in the user's signed-in browser tab beneath hard-locked ToS ceilings (`max_concurrent=1`, `>=45s` inter-task spacing, `<=15/hr`, `<=75/day`), read-only passive DOM plan/model detection (`Standard` / `Pro` / `Advanced` / `Ultra`), and an escalating unusual-traffic circuit breaker (`6h -> 12h -> 24h`) persisted across restarts.
- **Homeostasis & Self-Evolution**: Level-1 `18 -> 12` character evolution with blind-twin quarantine and Level-2 out-of-tree worktree forge with isolated canary verification (`ai-personas canary-verify`).

## Links

- [Website (personas.ai)](https://personas.ai)
- [GitHub Repository](https://github.com/ai-personas/ai-personas)
- [Gemini Browser ACP Extension](extensions/gemini-acp-bridge/README.md)
- [Capability Fabric & Multi-Surface Broker](docs/09_CAPABILITY_FABRIC.md)
- [Atomic Bootstrap FSM, Homeostasis & Self-Evolution](docs/10_SELF_EVOLUTION.md)
- [Self-Evolving Multi-Surface Fabric Plan](docs/11_SELF_EVOLVING_FABRIC_PLAN.md)
- [AI Personas Design](https://github.com/ai-personas/ai-personas-design)
- [License (Apache-2.0)](LICENSE) & [Notice](NOTICE)
