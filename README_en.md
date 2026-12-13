<p align="center">
  <a href="https://mixin.edwardlyz.top/en/"><img src="website/assets/pinwheel.webp" width="520" alt="Codex Mixin · Switch models. Keep your tools."></a>
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <b>A lightweight, all-in-one, high-craft local AI gateway — use any model in official Codex and 52 coding agents, with native plugins</b><br>
  Pure Rust core · 6.6 MiB idle RAM · 4-protocol translation · Visual routing & fusion · Native plugins · Zero telemetry
</p>

<p align="center">
  <a href="README.md">简体中文</a> | <b>English</b>
</p>

<p align="center">
  <a href="https://github.com/Edward-lyz/codex-mixin/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Edward-lyz/codex-mixin?color=blue&label=version"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/releases"><img alt="Platforms" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux%20%7C%20Docker-lightgrey"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki"><img alt="Docs" src="https://img.shields.io/badge/docs-GitHub%20Wiki-blueviolet"></a>
</p>

<p align="center">
  <a href="https://mixin.edwardlyz.top/en/">Website</a> ·
  <a href="#highlights">Highlights</a> ·
  <a href="#quick-install">Quick Install</a> ·
  <a href="#native-plugins">Native Plugins</a> ·
  <a href="#interface">Interface</a> ·
  <a href="#providers-and-agents">Providers & Agents</a> ·
  <a href="#resource-usage">Resource Usage</a> ·
  <a href="#documentation-and-license">Docs & License</a>
</p>

<p align="center">
  <a href="docs/assets/APP-Console-Routing.png"><img src="docs/assets/APP-Console-Routing.png" width="900" alt="Fusion routing diagram showing direct replies, draft scoring and parallel review"></a><br>
  <sub><b>Fusion</b> · Select <code>auto/fusion</code> once. The gateway chooses how to answer each turn based on the task. <a href="docs/model-routing.md">Routing rules</a></sub>
</p>

---

## Highlights

The native GPUI desktop console (macOS, Windows, Linux), built-in web panel, and standalone CLI share a single Rust gateway core. Lightweight Mode exits the desktop UI and leaves only the background gateway running, with a measured idle memory footprint of **6.6 MiB**. The app brings together multi-protocol translation, client integrations, visual routing, tiered context compression, native plugins, and usage analytics.

| Area | Built-in Capabilities |
| --- | --- |
| **4-Protocol Local Translation** | Translates requests and streaming responses across OpenAI Responses, Chat Completions, Anthropic Messages, and Gemini—preserving reasoning content, tool calls, and images, with automatic Anthropic prompt-cache breakpoints and stable prefix caching. |
| **Official Codex Intact & 52 Agents** | One-click setup for **49 coding agents + CrommaCode** (restores original configs cleanly on disconnect), plus native model management for Cursor CLI, Copilot CLI, and Devin. Codex Official Account mode merges custom models into the official picker while keeping ChatGPT sign-in, history, voice, and mobile remote tasks working. |
| **13 Presets & Native CLI Bridge** | Built-in presets for OpenAI, Claude Code, Google Antigravity, Gemini CLI, GitHub Copilot, Kiro, DeepSeek, OpenRouter, Amazon Bedrock, and more, with multi-account suffix isolation. Integrations for Claude Code and AGY preserve full conversation context and bridge through official `claude` (PTY/ConPTY) and `agy --resume` to reuse native session workflows. |
| **Visual Routing & Fusion** | Fusion, Schedule, and named Failover routes are exposed as `auto/<name>`. Edit routes visually on Desktop and Web, or manage them with `codex-mixin route`: **Failover** (switches across 1–4 fallbacks on pre-output error or 30s silence with ordered primary recovery), **Fusion** (chooses between single-model answering, draft scoring, and multi-model review for each turn), and **Schedule** (1–24 local time slots). [Model routing →](docs/model-routing.md) |
| **Native Plugins** | Dual runtime (pure-Rust declarative hot path + on-demand Node.js) to extend providers, redaction and stream guards, health observers, active probes, custom agent patches, and tools—shipped with built-in Coding Agent skills to accelerate plugin authoring and troubleshooting. [Native plugins →](#native-plugins) |
| **Context Engine & Per-Reply Usage** | Optional 3-tier context compression keeps the latest 10,000 tokens verbatim and archives earlier turns losslessly in SQLite for on-demand retrieval; tracks tokens, cost, cache hits, TTFT, and speed for the latest 100,000 replies with per-key client attribution and menu bar / tray quota display. [Context engine →](docs/context-engine.md) |
| **Batteries Included, Zero Telemetry** | Built-in model benchmarking and capability probing (`benchmark`), multi-key `sk-` auth and [CORS allowlist](docs/cors.md), Base64 backup/restore, `doctor` diagnostics, and Ed25519-signed silent updates. Listens on `127.0.0.1` by default with zero analytics, tracking, or crash reporting. |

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

Startup, hot reload, and model catalog refresh use metadata and cached results, not inference, to discover capabilities. To test explicitly, run `codex-mixin providers probe <id>` or `codex-mixin probe-web-search`. These requests go directly to the upstream, may be billed, and are not included in normal gateway request usage. For custom endpoints, a conclusive web search test overrides self-reported metadata; an inconclusive retry preserves the last known result. Trusted provider catalogs remain authoritative. A running gateway picks up results without a restart.

</details>

---

## Quick Install

### One-Click Desktop Download (Recommended)

Click your OS and architecture badge to download the latest package directly (`v1.0.5`; all files and checksums on [Releases](https://github.com/Edward-lyz/codex-mixin/releases/latest)):

<table>
  <tr>
    <th align="center" width="33%">macOS</th>
    <th align="center" width="33%">Windows</th>
    <th align="center" width="34%">Linux (Desktop)</th>
  </tr>
  <tr>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-aarch64-apple-darwin.dmg"><img alt="Download macOS Apple Silicon (ARM64)" src="https://img.shields.io/badge/macOS-ARM64-111111?style=for-the-badge&logo=apple&logoColor=white"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-x86_64-apple-darwin.dmg"><img alt="Download macOS Intel (x64)" src="https://img.shields.io/badge/macOS-x64-555555?style=for-the-badge&logo=apple&logoColor=white"></a><br><br>
      <sub>Apple Silicon / Intel installer (<code>.dmg</code>)</sub>
    </td>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-x86_64-setup.exe"><img alt="Download Windows x64" src="https://img.shields.io/badge/Windows-x64-0078D4?style=for-the-badge&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0id2hpdGUiPjxwYXRoIGQ9Ik0wIDBoMTEuMzc3djExLjM3Mkgwem0xMi42MjMgMEgyNHYxMS4zNzJIMTIuNjIzek0wIDEyLjYyM2gxMS4zNzdWMjRIMHptMTIuNjIzIDBIMjRWMjRIMTIuNjIzIi8%2BPC9zdmc%2B"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-aarch64-setup.exe"><img alt="Download Windows ARM64" src="https://img.shields.io/badge/Windows-ARM64-005A9E?style=for-the-badge&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0id2hpdGUiPjxwYXRoIGQ9Ik0wIDBoMTEuMzc3djExLjM3Mkgwem0xMi42MjMgMEgyNHYxMS4zNzJIMTIuNjIzek0wIDEyLjYyM2gxMS4zNzdWMjRIMHptMTIuNjIzIDBIMjRWMjRIMTIuNjIzIi8%2BPC9zdmc%2B"></a><br><br>
      <sub>Installer (<code>.exe</code>) · Portable ZIP: <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-x86_64.zip">x64</a> / <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-aarch64.zip">ARM64</a></sub>
    </td>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-app-1.0.5-x86_64-unknown-linux-gnu.tar.gz"><img alt="Download Linux x64 Desktop" src="https://img.shields.io/badge/Linux-x64-E95420?style=for-the-badge&logo=linux&logoColor=white"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-app-1.0.5-aarch64-unknown-linux-gnu.tar.gz"><img alt="Download Linux ARM64 Desktop" src="https://img.shields.io/badge/Linux-ARM64-C34113?style=for-the-badge&logo=linux&logoColor=white"></a><br><br>
      <sub>Extract & run <code>./install.sh</code> · DEB: <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-x86_64-unknown-linux-musl.deb">x64</a> / <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-aarch64-unknown-linux-musl.deb">ARM64</a></sub>
    </td>
  </tr>
</table>

Or install the desktop app on macOS via Homebrew:

```bash
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

Open the console (menu bar / system tray → Open Console) and get started in 3 steps:
1. Add a provider in **Providers** (API key or OAuth) and select models (or install plugins in **Plugins → Discover**);
2. Connect installed clients in **Agents** (choose Official Account mode for Codex);
3. Restart the client or start a new session and pick your model (disconnecting restores original configs).

### CLI & Docker (Servers / Headless Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
codex-mixin provider add --preset deepseek --key sk-...   # discovers models automatically
codex-mixin connect codex --custom-only                   # use --codex-oauth-proxy for Official Account mode
codex-mixin service start
curl http://127.0.0.1:8317/v1/models                      # a model list means it works
```

- **Standalone CLI via Homebrew** (macOS / Linux): `brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin && brew install --formula edward-lyz/codex-mixin/codex-mixin`; run `codex-mixin panel` to manage via browser.
- **Docker**: `docker run -d --name codex-mixin -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin` (view the panel URL and token via `docker logs codex-mixin`).

<details>
<summary>Ports, remote access, and access keys</summary>

The gateway listens on `127.0.0.1:8317` by default; the web panel listens on all interfaces on port `8318` with a startup-generated token (falling back to a free port in `8000–9000` if busy).

To expose the gateway beyond localhost, run `codex-mixin service start --bind 0.0.0.0:PORT`; the first non-localhost start generates an `sk-` access key. Local and private-network requests need no key, while external callers must send `Authorization: Bearer <key>` or `x-api-key`. Manage keys with `codex-mixin config keys` or the Access Keys page. See [Installation](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) and [Data and Security](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security).

</details>

---

## Native Plugins

Extend Mixin with new providers, streaming redaction and response guards, model health observers, active fingerprint probes, custom agent connectors, and tools—without waiting for a host release. Declarative plugins execute directly inside Rust with zero child processes; Node.js plugins reuse system Node.js 18+ or download a SHA-256 verified Node.js LTS binary on demand and reclaim idle workers, with explicit least-privilege grants on install.

### How Plugins Reuse Each Layer

```mermaid
flowchart LR
    P["Native Plugin (Declarative / Node.js)"] --> H

    subgraph H["Codex Mixin Host Layers"]
        L5["L5 Desktop / Web UI"] --> C5["Zero frontend code: return 7 semantic blocks for native views, forms, and quota wall"]
        L4["L4 CLI"] --> C4["Integrates into plugin commands plus core provider / agent / quota flows"]
        L3["L3 App Orchestration"] --> C3["Model sync, quota fetch, budgeted probes, browser login, and token refresh"]
        L2["L2 Gateway Runtime"] --> C2["Rust owns HTTP/SSE streaming and 4-protocol translation; health drives failover"]
        L1["L1 Infrastructure"] --> C1["Encrypted per-plugin secrets, bundle verify, atomic agent patches, and rollback"]
        L0["L0 Core Rules"] --> C0["Permission checks plus pure-Rust cache-safe redaction, param, and stream rules"]
    end
```

- **Official Plugin Market**: Install from **Plugins → Discover** or via `codex-mixin plugin install <ID>`. [codex-mixin-plugins](https://github.com/Edward-lyz/codex-mixin-plugins) ships 4 plugins out of the box: `workbuddy-proxy` (WorkBuddy China & Global provider), `model-fingerprint` (ModelTrace v6 active attribution), `stream-redaction` (pure-Rust reversible redaction), and `model-health-observer` (pure-Rust latency/error observer linked to failover).
- **Built-in Skills for Faster Development**: Every package bundles [`mixin-plugin-development`](skills/mixin-plugin-development/SKILL.md) (with runnable template and contract reference) and [`mixin-troubleshooting`](skills/mixin-troubleshooting/SKILL.md). Hand the skill to Codex, Claude Code, or any coding agent and describe what you want—the agent checks live host capabilities, scaffolds the plugin, and verifies it in an isolated profile. See [Plugin Contract](docs/plugin-api.md) and [Local Plugin Guide](docs/extension.md#在本地开发和安装原生插件) for details.

<details>
<summary>Bundled skill locations & local validation commands</summary>

Copy a skill folder into your agent's skills directory or pass the bundled `SKILL.md` path directly:
- **macOS App**: `Codex Mixin.app/Contents/Resources/skills/`
- **Windows / Linux desktop packages & standalone CLI archives**: `skills/` inside the extracted folder
- **Debian packages & Docker image**: `/usr/share/codex-mixin/skills/`
- **Homebrew formula**: `pkgshare/skills/`

Validate and install a local plugin in three steps:

```sh
codex-mixin plugin validate ./my-plugin --json                              # static check without running code
codex-mixin plugin install ./my-plugin --grant ui.view@1 --grant ui.action@1 # explicit grants + install
codex-mixin plugin status --json                                            # inspect active capabilities
```

</details>

---

## Interface

The native GPUI console runs on macOS, Windows, and Linux. Click any screenshot to enlarge it, or [browse the product tour](https://mixin.edwardlyz.top/en/#tour).

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Models.png"><img src="docs/assets/APP-Console-Models.png" alt="Providers page showing selected models, context windows, and benchmark controls"></a><br>
      <sub><b>Providers</b> · Model selection, context windows, capability checks, and benchmarking</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Agents.png"><img src="docs/assets/APP-Console-Agents.png" alt="Agents page showing installed client versions and one-click integration toggles"></a><br>
      <sub><b>Agents</b> · Detect clients and pick separate models for Codex reviews and session titles</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Usage.png"><img src="docs/assets/APP-Console-Usage.png" alt="Trends for requests, cache hits and errors"></a><br>
      <sub><b>Usage</b> · Share trends alone or show token counts, estimated costs and latency</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Context.png"><img src="docs/assets/APP-Console-Context.png" alt="Compression tiers, thresholds and recent message protection"></a><br>
      <sub><b>Context</b> · Configure compression, protect recent messages and hide session statistics</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Plugins.png"><img src="docs/assets/APP-Console-Plugins.png" alt="Plugin discovery with model probes, stream redaction and health monitoring"></a><br>
      <sub><b>Plugins</b> · Discover model probes, stream redaction and provider extensions</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Settings.png"><img src="docs/assets/APP-Console-Settings.png" alt="Gateway status, configuration backups and diagnostics"></a><br>
      <sub><b>Settings</b> · Manage the gateway, migrate settings and run diagnostics</sub>
    </td>
  </tr>
</table>

In **Usage → Requests**, select **Include local sessions** to see token usage recorded by Codex, Claude Code, and Antigravity CLI (`agy`). Filter by Agent without connecting it to the gateway or starting the gateway. The desktop reads the last seven UTC calendar days; click Refresh to read new records. In the CLI, run `codex-mixin --no-tui usage --turns --include-local --agent agy --json`; use `--days` for a wider range.

Local logs are read on demand. Rows are marked **Local session**; when the same call can be matched to the gateway, its gateway record takes precedence. Local usage is not added to the gateway ledger, costs, or subscription quotas. Fields the log does not supply stay blank.

---

## Providers and Agents

### 13 Built-in Provider Presets & Plugin Extensions

| Preset | Provider | Upstream protocol | Authentication |
| --- | --- | --- | --- |
| `openai` | OpenAI | OpenAI Responses | ChatGPT OAuth |
| `chatgpt-api` | ChatGPT API | OpenAI Responses | OpenAI OAuth |
| `claude-code` | Claude Code | Anthropic Messages | Local login via built-in PTY/ConPTY bridge to `claude` (or `setup-token`) |
| `agy` | Google Antigravity Personal | Gemini | Personal Google OAuth with conversation resume through `agy --resume` |
| `gemini-cli` | Gemini CLI (Code Assist) | Gemini | Google OAuth |
| `copilot` | GitHub Copilot | OpenAI Chat Completions | GitHub device-code OAuth |
| `kiro` | Kiro | Anthropic Messages | Reuses local Kiro / `kiro-cli` login |
| `opencode-go` | OpenCode Go | OpenAI Responses | API key (with automatic session affinity header) |
| `baidu-oneapi` | Baidu OneAPI | Anthropic Messages / OpenAI Responses | API key or managed DUCX login |
| `openrouter` | OpenRouter | OpenAI Chat Completions | API key |
| `deepseek` | DeepSeek | OpenAI Responses | API key |
| `aws-bedrock` | Amazon Bedrock (Mantle) | Anthropic Messages | Bedrock API key or AWS SigV4 credentials |
| `custom` | Any compatible endpoint | OpenAI Responses (default; all 4 supported) | Custom headers and key |

- **Multiple accounts**: Add an independent account by name (e.g. `codex-mixin --no-tui provider add --preset openai --display-name Work`). IDs are generated uniquely from the name unless overridden with `--id`. Renaming leaves the ID and model suffix unchanged. To sign into an existing account again, use `provider reauthorize <id>`.
- **Plugin providers**: Add more providers through [Native Plugins](#native-plugins); synced models integrate directly with routing, usage tracking, and connected agents.

### 52 Supported Coding Agents & CrommaCode

**49 coding agents + the CrommaCode orchestration client** use custom gateway models and restore managed fields cleanly on disconnect; **Cursor CLI, Copilot CLI, and Devin** manage vendor-native models via vendor accounts. Unlisted clients can also be connected via native plugins. See [Agent contracts](docs/agent-integration-contracts.md) for prerequisites and isolation details.

<details>
<summary>Show all 52 agents + CrommaCode</summary>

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
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/agy.svg" width="36" height="36" alt="agy logo"><br>
      <sub>agy</sub>
    </td>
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
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/zed-light.svg#gh-light-mode-only" width="36" height="36" alt="Zed logo"><img src="docs/assets/agents/zed-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Zed logo"><br>
      <sub>Zed</sub>
    </td>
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
  </tr>
  <tr>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cindy.svg" width="36" height="36" alt="Cindy logo"><br>
      <sub>Cindy</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/agy.svg" width="36" height="36" alt="Antigravity logo"><br>
      <sub>Antigravity</sub>
    </td>
    <td width="20%" align="center">
      <img src="desktop/assets/agents/crommacode.png" width="36" height="36" alt="CrommaCode logo"><br>
      <sub>CrommaCode · Orchestrator</sub>
    </td>
    <td width="20%"></td>
    <td width="20%"></td>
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
- **Plugins & Architecture**: [Plugin Contract](docs/plugin-api.md) · [Extension Guide](docs/extension.md) · [Official Plugin Market](https://github.com/Edward-lyz/codex-mixin-plugins) · [Architecture](docs/architecture.md) · [Plugin Development Skill](skills/mixin-plugin-development/SKILL.md) · [Troubleshooting Skill](skills/mixin-troubleshooting/SKILL.md)
- **Features & Specs**: [Model routing](docs/model-routing.md) · [Context engine](docs/context-engine.md) · [Agent contracts](docs/agent-integration-contracts.md) · [Google Antigravity](docs/antigravity.md) · [ECH for official GPT](docs/ech-gpt.md) · [CORS allowlist](docs/cors.md) · [RELEASE_NOTES.md](RELEASE_NOTES.md)
- **License**: [CC BY-NC 4.0](LICENSE) (non-commercial use; contact the author for commercial licensing). Third-party notices are in [NOTICE](NOTICE).
