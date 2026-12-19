# AI Personas

Local desktop studio for continuing AI personas that collaborate on shared tasks, stream live reasoning and file diffs, and produce verifiable deliverables.

![Persona Studio — multi-persona task collaboration](assets/studio.png)

## Launch Studio

Requires **Linux or macOS** and **Rust 1.88+** ([rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/ai-personas/ai-personas.git && cd ai-personas && ./personas
```

Builds automatically on first launch and opens **Persona Studio**. Create a workspace, pick your personas, connect a model provider, and click **+ Brief** to start a task.

<details>
<summary>Linux build dependencies (Ubuntu / Debian)</summary>

```sh
sudo apt-get update && sudo apt-get install -y build-essential pkg-config libxkbcommon-dev libwayland-dev libgl1-mesa-dev
```

</details>

## Links

- [AI Personas Design](https://github.com/ai-personas/ai-personas-design)
- [License (Apache-2.0)](LICENSE)
