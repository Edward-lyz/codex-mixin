<p align="center">
  <img src="docs/assets/app-icon.png" width="88" alt="Codex Mixin Logo">
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <b>Use any model in official Codex and 52 coding agents</b><br>
  A local model gateway written in Rust · Multi-protocol translation · Smart routing · Minimal overhead · Zero telemetry
</p>

<p align="center">
  <a href="README.md">简体中文</a> | <b>English</b>
</p>

<p align="center">
  <a href="https://github.com/Edward-lyz/codex-mixin/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Edward-lyz/codex-mixin?color=blue&label=version"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/releases"><img alt="Platforms" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki"><img alt="Docs" src="https://img.shields.io/badge/docs-GitHub%20Wiki-blueviolet"></a>
</p>

<p align="center">
  <a href="#highlights">Highlights</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#interface">Interface</a> ·
  <a href="#providers-and-agents">Providers & Agents</a> ·
  <a href="#resource-usage">Resource Usage</a> ·
  <a href="#documentation-and-license">Docs & License</a>
</p>

<p align="center">
  <a href="docs/assets/APP-Console-Routing.png"><img src="docs/assets/APP-Console-Routing.png" width="900" alt="Codex Mixin failover routing with a primary model and ordered fallbacks"></a>
</p>

---

## Highlights

- **Official Codex stays intact**: Connect Codex in Official Account mode and your custom models join the official model picker alongside GPT. ChatGPT sign-in, session history, mobile remote tasks, and voice keep working, and disconnecting restores the official OpenAI defaults.
- **Native CLI resume for Claude Code & AGY**: When proxying Claude Code and Google Antigravity (AGY), Codex Mixin constructs a real local conversation history (messages, system instructions, and tool round trips), restores it via official CLI `--resume`, and simulates terminal I/O (PTY/ConPTY) to stream output—matching genuine client behavior to avoid billing anomalies and risk-control flags.
- **Four-protocol local translation**: Translates requests and streaming responses—including reasoning content and tool calls—across OpenAI Responses, Chat Completions, Anthropic Messages, and Gemini. The macOS, Windows, and Linux desktop apps (GPUI), web panel, and CLI share one Rust gateway core.
- **Visual routing and fusion (`auto/<name>`)**: Edit routes directly on a flow chart or with `codex-mixin route`:
  - **Failover**: Automatically switches across 1–4 fallback models when the source model errors before output (including exhausted quota) or produces nothing for 30 seconds;
  - **Fusion**: Runs 1–8 models in parallel, lets a judge model review, and produces a revised final reply;
  - **Plan and execute**: Explicitly select `auto/<id>` to ask one model for a short plan and another to answer. Tool continuations go directly to the executor.
  - **Schedule**: Routes requests by local time across 1–24 time slots. [Model routing details →](docs/model-routing.md)
- **Extend providers with Mixin plugins**: Install native Mixin plugins such as `workbuddy-proxy` from the official marketplace on the console's **Plugins** page to add providers, quota cards, model health signals, and stream redaction. Declarative plugins and passive model-fingerprint telemetry run natively in-process; Node.js plugins reuse system Node.js 18+ when available or automatically download a SHA-256 verified Node.js LTS binary on demand on first use, keeping the installer small. Synced models are available to routing, usage tracking, and connected agents.
- **Context engine and per-reply usage**: Optional 3-tier context compression keeps the latest 10,000 tokens verbatim while letting the model search and restore earlier archived messages on demand; tracks tokens, cache hits, TTFT, and throughput for the latest 100,000 replies with menu bar / tray quota display. [Context engine details →](docs/context-engine.md)
- **Minimal overhead, zero telemetry**: The background gateway uses **6.6 MiB** idle and **24.8 MiB** under 40 concurrent 1M-token requests. Listens on `127.0.0.1` by default with no analytics, tracking, or crash reporting; credentials and archives stay local, and plugin subprocesses start from a cleared environment with only a non-secret allowlist.

<details>
<summary>View all outbound requests made by the gateway (zero usage data sent)</summary>

| Destination | When |
| --- | --- |
| Model providers you add | Forwarding agent requests, refreshing model lists, testing connections, probing model capabilities |
| `models.dev` | Filling in context windows, capabilities, and prices; falls back to local cache or bundled snapshot |
| GitHub | Checking/downloading updates; reading the official Codex model catalog; fetching Web Search probe references |
| npm registry or Homebrew | Checking and upgrading agent versions |
| Plugin marketplace index (`raw.githubusercontent.com`, configurable) | Listing Mixin plugins and downloading bundles |
| Community-run public DoH service | Only after enabling [ECH direct connection for official GPT](docs/ech-gpt.md) |
| Baidu BOS | Only when setting up DUCX sign-in for Baidu OneAPI |

</details>

---

## Quick Start

### Desktop App (Recommended)

Download the package for your platform from [Releases](https://github.com/Edward-lyz/codex-mixin/releases/latest) (macOS `.dmg`, Windows `setup.exe` or portable ZIP, Linux desktop `codex-mixin-app-*-linux-gnu.tar.gz` via `./install.sh`), or install on macOS with Homebrew:

```bash
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

Open the console (menu bar / system tray → Open Console):
1. Add a provider in **Providers** (API key or OAuth) and select the models you want;
2. Connect installed clients in **Agents** (choose Official Account mode for Codex);
3. Restart the client or open a new session and pick your model (disconnecting restores original configs).

### CLI & Docker (Servers / Headless Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
codex-mixin provider add --preset deepseek --key sk-...   # discovers models automatically
codex-mixin connect codex
codex-mixin service start
curl http://127.0.0.1:8317/v1/models                      # a model list means it works
```

- **Standalone CLI via Homebrew** (macOS / Linux): `brew install --formula edward-lyz/codex-mixin/codex-mixin`; run `codex-mixin panel` to manage via browser.
- **Docker**: `docker run -d --name codex-mixin -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin` (view the panel URL and token via `docker logs codex-mixin`).

<details>
<summary>Ports, remote access, and access keys</summary>

The gateway listens on `127.0.0.1:8317` by default; the web panel listens on all interfaces on port `8318` with a startup-generated token (falling back to a free port in `8000–9000` if busy).

To expose the gateway beyond localhost, run `codex-mixin service start --bind 0.0.0.0:PORT`; the first non-localhost start generates an `sk-` access key. Local and private-network requests need no key, while external callers must send `Authorization: Bearer <key>` or `x-api-key`. Manage keys with `codex-mixin config keys` or the Access Keys page. See [Installation](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) and [Data and Security](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security).

</details>

---

## Interface

The macOS, Windows, and Linux desktop apps share one GPUI interface with feature parity across the web panel and CLI.

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Models.png"><img src="docs/assets/APP-Console-Models.png" alt="Providers page showing selected models and their context windows"></a><br>
      <sub><b>Providers</b> · Model selection, context windows, and capabilities</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Agents.png"><img src="docs/assets/APP-Console-Agents.png" alt="Agents page showing installed client versions and connection toggles"></a><br>
      <sub><b>Agents</b> · Installed versions and one-click integration</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Usage.png"><img src="docs/assets/APP-Console-Usage.png" alt="Usage page showing daily token trends and per-model statistics"></a><br>
      <sub><b>Usage</b> · Token trends, cache hits, and TTFT</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Context.png"><img src="docs/assets/APP-Console-Context.png" alt="Context engine settings and session statistics in the desktop console"></a><br>
      <sub><b>Context</b> · Tiered compression and token savings</sub>
    </td>
  </tr>
</table>

---

## Providers and Agents

### Built-in Presets & Mixin Plugins

| Preset | Provider | Upstream protocol | Authentication |
| --- | --- | --- | --- |
| `openai` | OpenAI | OpenAI Responses | ChatGPT OAuth |
| `claude-code` | Claude Code | Anthropic Messages | Local login via built-in PTY/ConPTY bridge to `claude` (or `setup-token`) |
| `baidu-oneapi` | Baidu OneAPI | Anthropic Messages / OpenAI Responses | API key |
| `openrouter` | OpenRouter | OpenAI Chat Completions | API key |
| `deepseek` | DeepSeek | OpenAI Responses | API key |
| `agy` | Google Antigravity Personal | Gemini | Personal Google OAuth with conversation resume through `agy` |
| `kiro` | Kiro | Anthropic Messages | Reuses local Kiro / `kiro-cli` login |
| `opencode-go` | OpenCode Go | OpenAI Responses | API key (with session affinity header) |
| `aws-bedrock` | Amazon Bedrock (Mantle) | Anthropic Messages | Bedrock API key or AWS access key |
| `custom` | Any compatible endpoint | OpenAI Responses (default) | Custom headers and key |

- **Multiple accounts**: Specify `--id` for extra accounts (e.g. `codex-mixin --no-tui providers add --preset openai --id work`), producing suffixed slugs like `gpt-5.5-work`.
- **Mixin plugins**: Install a provider plugin such as `workbuddy-proxy` from **Plugins → Discover** and connect its account under **Installed**. Plugin models work with routing and usage tracking, and the details page shows quota and health signals. Developers can install a local folder with `codex-mixin plugin install --source ./my-plugin`. [Runnable local plugin example](docs/extension.md#在本地开发和安装原生插件)

### Skills for coding agents

- [`mixin-troubleshooting`](skills/mixin-troubleshooting/SKILL.md) traces failures from the client through the gateway and model routing to the upstream and streamed response. It also covers usage, Desktop, the Web panel, and plugins.
- [`mixin-plugin-development`](skills/mixin-plugin-development/SKILL.md) shows how to build, install, and verify a local plugin and includes a runnable example.

Copy the whole folder into your agent's skills directory or give the agent the bundled `SKILL.md` path. The skills are under `Contents/Resources/skills/` in the macOS app and `skills/` in Windows and Linux desktop packages and standalone CLI archives. Debian and container packages use `/usr/share/codex-mixin/skills/`. Homebrew installs them under the formula's `pkgshare/skills/`.

### 52 Supported Agents

**49 agents** use custom gateway models and restore managed fields cleanly on disconnect; **Cursor CLI, Copilot CLI, and Devin** manage vendor-native models via vendor accounts. See [Agent contracts](docs/agent-integration-contracts.md) for prerequisites.

<details>
<summary>Show all 52 agents</summary>

<table>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/codex.svg" width="36" height="36" alt="Codex logo"><br>
      <sub>Codex</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/claude.svg" width="36" height="36" alt="Claude Code logo"><br>
      <sub>Claude Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/claude-desktop.svg" width="36" height="36" alt="Claude Desktop logo"><br>
      <sub>Claude Desktop</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/dsh.svg" width="36" height="36" alt="DSH logo"><br>
      <sub>DSH</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/opencode-light.svg#gh-light-mode-only" width="36" height="36" alt="OpenCode logo"><img src="docs/assets/agents/opencode-dark.svg#gh-dark-mode-only" width="36" height="36" alt="OpenCode logo"><br>
      <sub>OpenCode</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/pi-light.svg#gh-light-mode-only" width="36" height="36" alt="Pi logo"><img src="docs/assets/agents/pi-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Pi logo"><br>
      <sub>Pi</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/openchamber.svg" width="36" height="36" alt="OpenChamber logo"><br>
      <sub>OpenChamber</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/mimocode-light.svg#gh-light-mode-only" width="36" height="36" alt="MiMo Code logo"><img src="docs/assets/agents/mimocode-dark.svg#gh-dark-mode-only" width="36" height="36" alt="MiMo Code logo"><br>
      <sub>MiMo Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/omo-light.svg#gh-light-mode-only" width="36" height="36" alt="OmO logo"><img src="docs/assets/agents/omo-dark.svg#gh-dark-mode-only" width="36" height="36" alt="OmO logo"><br>
      <sub>OmO</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/goose-light.svg#gh-light-mode-only" width="36" height="36" alt="Goose logo"><img src="docs/assets/agents/goose-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Goose logo"><br>
      <sub>Goose</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/vscode-light.svg#gh-light-mode-only" width="36" height="36" alt="VS Code logo"><img src="docs/assets/agents/vscode-dark.svg#gh-dark-mode-only" width="36" height="36" alt="VS Code logo"><br>
      <sub>VS Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/vscode-insiders-light.svg#gh-light-mode-only" width="36" height="36" alt="VS Code Insiders logo"><img src="docs/assets/agents/vscode-insiders-dark.svg#gh-dark-mode-only" width="36" height="36" alt="VS Code Insiders logo"><br>
      <sub>VS Code Insiders</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/copilot-jetbrains-light.svg#gh-light-mode-only" width="36" height="36" alt="Copilot for JetBrains logo"><img src="docs/assets/agents/copilot-jetbrains-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Copilot for JetBrains logo"><br>
      <sub>Copilot (JetBrains)</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/air.svg" width="36" height="36" alt="Air logo"><br>
      <sub>Air</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/crush.svg" width="36" height="36" alt="Crush logo"><br>
      <sub>Crush</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/omp-light.svg#gh-light-mode-only" width="36" height="36" alt="Oh My Pi logo"><img src="docs/assets/agents/omp-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Oh My Pi logo"><br>
      <sub>Oh My Pi</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/hermes-light.svg#gh-light-mode-only" width="36" height="36" alt="Hermes Agent logo"><img src="docs/assets/agents/hermes-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Hermes Agent logo"><br>
      <sub>Hermes Agent</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/morph.svg" width="36" height="36" alt="Mister Morph logo"><br>
      <sub>Mister Morph</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/kimi-light.svg#gh-light-mode-only" width="36" height="36" alt="Kimi Code logo"><img src="docs/assets/agents/kimi-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Kimi Code logo"><br>
      <sub>Kimi Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/qwen.svg" width="36" height="36" alt="Qwen Code logo"><br>
      <sub>Qwen Code</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/droid-light.svg#gh-light-mode-only" width="36" height="36" alt="Droid logo"><img src="docs/assets/agents/droid-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Droid logo"><br>
      <sub>Droid</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/qoder-light.svg#gh-light-mode-only" width="36" height="36" alt="Qoder logo"><img src="docs/assets/agents/qoder-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Qoder logo"><br>
      <sub>Qoder</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/qoder-cn-light.svg#gh-light-mode-only" width="36" height="36" alt="Qoder CN logo"><img src="docs/assets/agents/qoder-cn-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Qoder CN logo"><br>
      <sub>Qoder CN</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/grok-light.svg#gh-light-mode-only" width="36" height="36" alt="Grok Build logo"><img src="docs/assets/agents/grok-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Grok Build logo"><br>
      <sub>Grok Build</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/zcode.svg" width="36" height="36" alt="ZCode logo"><br>
      <sub>ZCode</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/workbuddy.svg" width="36" height="36" alt="WorkBuddy logo"><br>
      <sub>WorkBuddy</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/codebuddy.svg" width="36" height="36" alt="CodeBuddy logo"><br>
      <sub>CodeBuddy</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/pencil.svg" width="36" height="36" alt="Pencil logo"><br>
      <sub>Pencil</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/t3code.svg" width="36" height="36" alt="T3 Code logo"><br>
      <sub>T3 Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/atomcode.svg" width="36" height="36" alt="AtomCode logo"><br>
      <sub>AtomCode</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/vscodium-light.svg#gh-light-mode-only" width="36" height="36" alt="VSCodium logo"><img src="docs/assets/agents/vscodium-dark.svg#gh-dark-mode-only" width="36" height="36" alt="VSCodium logo"><br>
      <sub>VSCodium</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/reasonix.svg" width="36" height="36" alt="Reasonix logo"><br>
      <sub>Reasonix</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/commandcode-light.svg#gh-light-mode-only" width="36" height="36" alt="Command Code logo"><img src="docs/assets/agents/commandcode-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Command Code logo"><br>
      <sub>Command Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/fx-light.svg#gh-light-mode-only" width="36" height="36" alt="fx logo"><img src="docs/assets/agents/fx-dark.svg#gh-dark-mode-only" width="36" height="36" alt="fx logo"><br>
      <sub>fx</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/empryo.svg" width="36" height="36" alt="Empryo logo"><br>
      <sub>Empryo</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/ante.svg" width="36" height="36" alt="Ante logo"><br>
      <sub>Ante</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/minimax-code.svg" width="36" height="36" alt="MiniMax Code logo"><br>
      <sub>MiniMax Code</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/freehand.svg" width="36" height="36" alt="FreeHand logo"><br>
      <sub>FreeHand</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cline-light.svg#gh-light-mode-only" width="36" height="36" alt="Cline logo"><img src="docs/assets/agents/cline-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Cline logo"><br>
      <sub>Cline</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/gemini.svg" width="36" height="36" alt="Gemini CLI logo"><br>
      <sub>Gemini CLI</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/agy.svg" width="36" height="36" alt="agy logo"><br>
      <sub>agy</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cursor-light.svg#gh-light-mode-only" width="36" height="36" alt="Cursor CLI logo"><img src="docs/assets/agents/cursor-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Cursor CLI logo"><br>
      <sub>Cursor CLI · native models</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cursor-local-light.svg#gh-light-mode-only" width="36" height="36" alt="Cursor logo"><img src="docs/assets/agents/cursor-local-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Cursor logo"><br>
      <sub>Cursor</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/copilot-light.svg#gh-light-mode-only" width="36" height="36" alt="Copilot CLI logo"><img src="docs/assets/agents/copilot-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Copilot CLI logo"><br>
      <sub>Copilot CLI · native models</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/devin-light.svg#gh-light-mode-only" width="36" height="36" alt="Devin logo"><img src="docs/assets/agents/devin-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Devin logo"><br>
      <sub>Devin · native models</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/zed-light.svg#gh-light-mode-only" width="36" height="36" alt="Zed logo"><img src="docs/assets/agents/zed-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Zed logo"><br>
      <sub>Zed</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/aside.svg" width="36" height="36" alt="Aside logo"><br>
      <sub>Aside</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/muse.svg" width="36" height="36" alt="Muse logo"><br>
      <sub>Muse</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/hanako.svg" width="36" height="36" alt="Hanako logo"><br>
      <sub>Hanako</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/alma.svg" width="36" height="36" alt="Alma logo"><br>
      <sub>Alma</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cindy.svg" width="36" height="36" alt="Cindy logo"><br>
      <sub>Cindy</sub>
    </td>
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/agy.svg" width="36" height="36" alt="Antigravity logo"><br>
      <sub>Antigravity</sub>
    </td>
  </tr>
</table>

</details>

---

## Resource Usage

Measured on Nov 24, 2026 (Apple M2, 16 GiB RAM, macOS 27.2) comparing Codex Mixin 1.0.0, Magpie 0.1.4734, and CC Switch 4.0.40 under concurrent requests of 1,000,000 text tokens + two 1024×768 PNGs (physical footprint medians across three 20s windows):

| Mode · Metric | Codex Mixin | Magpie | CC Switch |
| --- | ---: | ---: | ---: |
| Lightweight (background only) · Idle memory | **6.6 MiB** | 100.3 MiB | 30.2 MiB |
| Lightweight (background only) · 40 concurrent | **24.8 MiB** | 549.7 MiB | 382.4 MiB |
| Standard (full desktop UI) · Idle memory | **160.9 MiB** | 182.5 MiB | 182.5 MiB |
| Standard (full desktop UI) · 40 concurrent | **175.6 MiB** | 637.6 MiB | 602.7 MiB |
| Standard (full desktop UI) · 40-concurrency CPU | **1.492%** | 5.822% | 1.721% |

<p align="center">
  <a href="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight-en.svg"><img src="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight-en.svg" width="900" alt="Lightweight mode physical memory and gateway CPU at 0, 10, 20, and 40 active requests"></a>
</p>

Full 0/10/20/40-concurrency data, standard-mode charts, methodology, and validation logs are in the [benchmark report](docs/benchmarks/2026-11-24-desktop-resource-repeat/README.md).

---

## Documentation and License

- **Guides ([GitHub Wiki](https://github.com/Edward-lyz/codex-mixin/wiki))**: [Installation](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) · [Quick Start](https://github.com/Edward-lyz/codex-mixin/wiki/Quick-Start) · [Providers & Models](https://github.com/Edward-lyz/codex-mixin/wiki/Providers-and-Models) · [Client Integrations](https://github.com/Edward-lyz/codex-mixin/wiki/Client-Integrations) · [Usage & Quota](https://github.com/Edward-lyz/codex-mixin/wiki/Usage-and-Quota) · [Backup & Restore](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore) · [CLI Reference](https://github.com/Edward-lyz/codex-mixin/wiki/CLI-Reference) · [Data & Security](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security) · [FAQ](https://github.com/Edward-lyz/codex-mixin/wiki/FAQ)
- **Design & specs**: [Architecture](docs/architecture.md) · [Model routing](docs/model-routing.md) · [Context engine](docs/context-engine.md) · [Agent contracts](docs/agent-integration-contracts.md) · [Google Antigravity](docs/antigravity.md) · [ECH for official GPT](docs/ech-gpt.md) · [CORS allowlist](docs/cors.md) · [RELEASE_NOTES.md](RELEASE_NOTES.md)
- **License**: [CC BY-NC 4.0](LICENSE) (non-commercial use; contact the author for commercial licensing). Third-party notices are in [NOTICE](NOTICE).
