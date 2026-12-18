# AI Personas

Run continuing AI personas locally in **Persona Studio** — collaborate on shared tasks, watch live thoughts and file diffs, and inspect verifiable local deliverables.

## Quick Start

Requires **Linux or macOS** and **Rust 1.88+** ([rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/ai-personas/ai-personas-runtime.git
cd ai-personas-runtime
./personas
```

1. Run `./personas` — builds automatically on first launch and opens **Persona Studio**.
2. Create a workspace, pick your personas, and connect a model provider.
3. Start an **Evening Tea** conversation or press **`Ctrl+K`** / **`⌘K`** (**+ Brief**) to launch a task.

<details>
<summary>Linux build dependencies (Ubuntu / Debian)</summary>

```sh
sudo apt-get update && sudo apt-get install -y build-essential pkg-config libxkbcommon-dev libwayland-dev libgl1-mesa-dev
```

</details>

## Commands

| Command | Description |
| --- | --- |
| `./personas` | Launch Persona Studio (or terminal UI without a display) |
| `./personas --build` | Rebuild release binaries and launch Persona Studio |
| `./personas --terminal` | Open the terminal UI |
| `./personas --neural --help` | Run CLI commands |

## Links

- [AI Personas Design](https://github.com/ai-personas/ai-personas-design)
- [License (Apache-2.0)](LICENSE)
