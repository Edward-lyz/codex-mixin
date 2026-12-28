<p align="center">
  <a href="https://mixin.edwardlyz.top/en/"><img src="website/assets/pinwheel.webp" width="520" alt="A developer and a cat at a laptop, with a blue pinwheel connecting small robots"></a>
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <strong>A small, elegant local AI gateway</strong><br>
  Peak performance and beautiful design
</p>

<p align="center">
  <a href="#quick-install"><strong>Download</strong></a> ·
  <a href="https://mixin.edwardlyz.top/en/">Website</a> ·
  <a href="#supported-agents">52 agents</a> ·
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki">Docs</a> ·
  <a href="README.md">简体中文</a>
</p>

**The native Codex experience.** [Add models](docs/assets/APP-Console-Models.png) with a subscription or API key, then [connect your favorite agents](docs/assets/APP-Console-Agents.png). In Codex, choose **Official Account + Custom Models** to see both sets of models side by side without losing your login or conversations. You keep Dots, voice, and all the other native features. Even encrypted content works seamlessly when you call subagents across providers.

**Tuned for performance.** From the finely tuned Rust core to the carefully crafted interface, every byte counts. Built for you, Mixin handles it all with just [3.6 MB](docs/benchmarks/2026-12-15-gateway-memory.md) of memory.

**Broad support for agent frameworks.** Connect and manage [52 agent harnesses](#supported-agents) in one place, including Claude Code, Claude Desktop, ZCode, DSH, Pi, and Pi Roam.

**Smarter context management.** We started with the original [Billion Context](docs/context-engine.md#模型侧接口) algorithm and refined it over time to help models stay on track through long conversations.

**Advanced model fusion.** Create a [Fusion route](https://mixin.edwardlyz.top/en/#fusion) named `fusion` to balance performance and cost, then select `auto/fusion` in your agent. One model can handle a quick rewrite, while several can review a refactor in parallel. Mixin also supports [scheduled switching and failover](docs/model-routing.md).

**Real-time usage tracking.** Open [Usage](docs/assets/APP-Console-Usage.png) to see which model handled each request, how long it took, and how much it likely cost.

**Native plugin support.** Every layer of Mixin supports [plugins](#native-plugins), so you can integrate them whether you develop remotely or [locally](docs/extension.md).

**Quotas at a glance.** Pin the quota you care about to the [menu bar](RELEASE_NOTES.md#v106-2) and watch it update in real time. You’ll always know how much you have left.

## Quick install

| Platform | Desktop download | Installation |
| --- | --- | --- |
| macOS | [Apple Silicon](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-aarch64-apple-darwin.dmg) · [Intel](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-x86_64-apple-darwin.dmg) | Open the `.dmg` and drag the app to Applications. |
| Windows | [x64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-windows-x86_64-setup.exe) · [ARM64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-windows-aarch64-setup.exe) | Run the `.exe` installer. |
| Linux | [x64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-app-x86_64-unknown-linux-gnu.tar.gz) · [ARM64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-app-aarch64-unknown-linux-gnu.tar.gz) | Run `./install.sh` from the extracted directory. |

In **Providers**, sign in or enter an API key, select your models, and click **Apply model changes**. Connect your coding assistant in **Agents**, then restart it to see the new models. Toggle the connection off to restore the original settings.

[Codex Desktop guide (Chinese)](https://mixin.edwardlyz.top/guides/codex-desktop-custom-models/) · [Claude Code guide (Chinese)](https://mixin.edwardlyz.top/guides/claude-code-openai-api/) · [All downloads and checksums](https://github.com/Edward-lyz/codex-mixin/releases/latest)

<details>
<summary>Install with Homebrew</summary>

For the macOS desktop app:

```sh
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

For the standalone CLI on macOS or Linux, replace `--cask` with `--formula` on the second line.

</details>

<details>
<summary>CLI and web panel (macOS / Linux)</summary>

Install the standalone CLI without the desktop app. The default location is `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
```

Follow the printed `PATH` instructions. Run `codex-mixin panel --bind 127.0.0.1:8318` and open the URL with the token printed in your terminal. If the port is busy, choose another port with `--bind`. [CLI reference](https://github.com/Edward-lyz/codex-mixin/wiki/CLI-Reference)

</details>

<details>
<summary>Run the gateway and web panel in Docker</summary>

```sh
docker run -d --name codex-mixin \
  -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 \
  -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin
docker logs codex-mixin
```

Open `http://127.0.0.1:8318` on the host and enter the token from the latest startup logs. On a fresh volume, add a provider and select models in the panel. The gateway starts automatically and clients can use `http://127.0.0.1:8317/v1`. Keep the `/data` volume to reuse the configuration across restarts.

When using a reverse proxy, forward the panel to port `8318` and preserve the `Authorization` header. Check panel availability at `/` on port `8318` and gateway readiness at `/healthz` on port `8317`. The gateway port stays closed until a provider is configured.

</details>

### Personal cloud gateway

Keep your provider accounts on a VPS. Run `codex-mixin serve --remote-only --bind 127.0.0.1:8317` behind an HTTPS reverse proxy or SSH tunnel. Create a one-time link in **Access keys → Remote Mixin** on the server and paste it into **Add provider → Remote Mixin** on another computer. Models and routes sync automatically. Check each provider's quota and switch between local usage and gateway totals to see tokens and estimated costs by model. [Deployment and pairing guide](docs/remote-mixin.md)

### Change the configuration folder

In **Settings → Diagnostics → Config Folder → Change Folder**, choose an empty private folder. Mixin pauses an idle gateway, copies and checks settings, credentials, databases and recovery records, then switches locations. The original folder remains a recovery copy containing credentials. Codex's `CODEX_HOME` stays separate.

```sh
codex-mixin config location --json
codex-mixin config relocate /path/to/mixin --dry-run
codex-mixin config relocate /path/to/mixin
```

Precedence: `CODEX_GATEWAY_CONFIG` (file), `CODEX_MIXIN_HOME` (absolute folder for portable use), saved location, then `~/.codex-mixin`. Environment variables select a location without copying data; unset both before relocating. Linux stores the selection in `$XDG_CONFIG_HOME/codex-mixin/state-home.json` (default: `~/.config/codex-mixin/state-home.json`).

For custom Pi or OpenCode paths, set `PI_CODING_AGENT_DIR` to the actual Pi directory or `OPENCODE_CONFIG` to the actual OpenCode file, or disconnect the custom integration first. After an interruption, the next launch reconciles client references with the saved location. Resolve conflicting manual edits before retrying.

To return to the default, check `offline` in `config location --json`. When online, move the original recovery copy aside securely, then run `codex-mixin config relocate --reset` to copy the current data back. When offline, reconnect the drive or run `--reset` to use the readable recovery copy in the default folder. That copy omits changes made on the drive after relocation.

## Supported agents

**50 coding agents can use gateway models.** For Claude Desktop, use the Code tab. For Cline, use the CLI or SDK.

<table>
  <tr>
    <td align="center" width="20%"><img src="desktop/assets/agents/codex.svg" width="30" height="30" alt=""><br><sub>Codex</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/claude.svg" width="30" height="30" alt=""><br><sub>Claude Code</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/opencode-dark.svg"><img src="docs/assets/agents/opencode-light.svg" width="30" height="30" alt=""></picture><br><sub>OpenCode</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/grok-build-dark.svg"><img src="docs/assets/agents/grok-build-light.svg" width="30" height="30" alt=""></picture><br><sub>Grok Build Private Inference</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/gemini.svg" width="30" height="30" alt=""><br><sub>Gemini CLI</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/vscode-dark.svg"><img src="docs/assets/agents/vscode-light.svg" width="30" height="30" alt=""></picture><br><sub>VS Code</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/zed-dark.svg"><img src="docs/assets/agents/zed-light.svg" width="30" height="30" alt=""></picture><br><sub>Zed</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/agy.svg" width="30" height="30" alt=""><br><sub>agy</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/air.svg" width="30" height="30" alt=""><br><sub>Air</sub></td>
    <td align="center" width="20%"><img src="docs/assets/agents/alma.svg" width="30" height="30" alt=""><br><sub>Alma</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><img src="desktop/assets/agents/ante.svg" width="30" height="30" alt=""><br><sub>Ante</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/agy.svg" width="30" height="30" alt=""><br><sub>Antigravity</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/aside.svg" width="30" height="30" alt=""><br><sub>Aside</sub></td>
    <td align="center" width="20%"><img src="docs/assets/agents/atomcode.svg" width="30" height="30" alt=""><br><sub>AtomCode</sub></td>
    <td align="center" width="20%"><img src="docs/assets/agents/cindy.svg" width="30" height="30" alt=""><br><sub>Cindy</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><img src="desktop/assets/agents/claude-desktop.svg" width="30" height="30" alt=""><br><sub>Claude Desktop</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/cline-dark.svg"><img src="docs/assets/agents/cline-light.svg" width="30" height="30" alt=""></picture><br><sub>Cline</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/codebuddy.svg" width="30" height="30" alt=""><br><sub>CodeBuddy</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/commandcode-dark.svg"><img src="docs/assets/agents/commandcode-light.svg" width="30" height="30" alt=""></picture><br><sub>Command Code</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/copilot-jetbrains-dark.svg"><img src="docs/assets/agents/copilot-jetbrains-light.svg" width="30" height="30" alt=""></picture><br><sub>Copilot (JetBrains)</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><img src="docs/assets/agents/crush.svg" width="30" height="30" alt=""><br><sub>Crush</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/droid-dark.svg"><img src="docs/assets/agents/droid-light.svg" width="30" height="30" alt=""></picture><br><sub>Droid</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/dsh.svg" width="30" height="30" alt=""><br><sub>DSH</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/empryo.svg" width="30" height="30" alt=""><br><sub>Empryo</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/freehand.svg" width="30" height="30" alt=""><br><sub>FreeHand</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/fx-dark.svg"><img src="docs/assets/agents/fx-light.svg" width="30" height="30" alt=""></picture><br><sub>fx</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/goose-dark.svg"><img src="docs/assets/agents/goose-light.svg" width="30" height="30" alt=""></picture><br><sub>Goose</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/grok-build-dark.svg"><img src="docs/assets/agents/grok-build-light.svg" width="30" height="30" alt=""></picture><br><sub>Grok Build CLI</sub></td>
    <td align="center" width="20%"><img src="docs/assets/agents/hanako.svg" width="30" height="30" alt=""><br><sub>Hanako</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/hermes-dark.svg"><img src="docs/assets/agents/hermes-light.svg" width="30" height="30" alt=""></picture><br><sub>Hermes Agent</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/kimi-dark.svg"><img src="docs/assets/agents/kimi-light.svg" width="30" height="30" alt=""></picture><br><sub>Kimi Code</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/mimocode-dark.svg"><img src="docs/assets/agents/mimocode-light.svg" width="30" height="30" alt=""></picture><br><sub>MiMo Code</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/minimax-code.svg" width="30" height="30" alt=""><br><sub>MiniMax Code</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/morph.svg" width="30" height="30" alt=""><br><sub>Mister Morph</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/muse.svg" width="30" height="30" alt=""><br><sub>Muse</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/omp-dark.svg"><img src="docs/assets/agents/omp-light.svg" width="30" height="30" alt=""></picture><br><sub>Oh My Pi</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/omo-dark.svg"><img src="docs/assets/agents/omo-light.svg" width="30" height="30" alt=""></picture><br><sub>OmO</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/openchamber.svg" width="30" height="30" alt=""><br><sub>OpenChamber</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/pencil.svg" width="30" height="30" alt=""><br><sub>Pencil</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/pi-dark.svg"><img src="docs/assets/agents/pi-light.svg" width="30" height="30" alt=""></picture><br><sub>Pi</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><img src="desktop/assets/agents/piroam.png" width="30" height="30" alt=""><br><sub>Pi Roam</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/qoder-dark.svg"><img src="docs/assets/agents/qoder-light.svg" width="30" height="30" alt=""></picture><br><sub>Qoder</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/qoder-cn-dark.svg"><img src="docs/assets/agents/qoder-cn-light.svg" width="30" height="30" alt=""></picture><br><sub>Qoder CN</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/qwen.svg" width="30" height="30" alt=""><br><sub>Qwen Code</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/reasonix.svg" width="30" height="30" alt=""><br><sub>Reasonix</sub></td>
  </tr>
  <tr>
    <td align="center" width="20%"><img src="desktop/assets/agents/t3code.svg" width="30" height="30" alt=""><br><sub>T3 Code</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/vscode-insiders-dark.svg"><img src="docs/assets/agents/vscode-insiders-light.svg" width="30" height="30" alt=""></picture><br><sub>VS Code Insiders</sub></td>
    <td align="center" width="20%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/vscodium-dark.svg"><img src="docs/assets/agents/vscodium-light.svg" width="30" height="30" alt=""></picture><br><sub>VSCodium</sub></td>
    <td align="center" width="20%"><img src="desktop/assets/agents/workbuddy.svg" width="30" height="30" alt=""><br><sub>WorkBuddy</sub></td>
    <td align="center" width="20%"><img src="docs/assets/agents/zcode.svg" width="30" height="30" alt=""><br><sub>ZCode</sub></td>
  </tr>
</table>

<table>
  <tr><th colspan="2">Vendor-native models only</th><th>Orchestration client</th></tr>
  <tr>
    <td align="center" width="25%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/copilot-dark.svg"><img src="docs/assets/agents/copilot-light.svg" width="30" height="30" alt=""></picture><br><sub>Copilot CLI</sub></td>
    <td align="center" width="25%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/devin-dark.svg"><img src="docs/assets/agents/devin-light.svg" width="30" height="30" alt=""></picture><br><sub>Devin</sub></td>
    <td align="center" width="25%"><img src="desktop/assets/agents/crommacode.png" width="30" height="30" alt=""><br><sub>CrommaCode</sub></td>
  </tr>
</table>

Run `codex-mixin agent connect piroam`, then choose a model under `codex-mixin` in Pi Roam's `default` instance. Pi CLI settings stay unchanged.

In CrommaCode, choose a local agent and select Codex Mixin as its model provider. [Client requirements and configuration details](docs/agent-integration-contracts.md)

## Providers

The gateway translates requests and streaming responses between OpenAI Responses, Chat Completions, Anthropic Messages, and Gemini, including tool calls and images.

<details>
<summary>13 provider presets and sign-in methods</summary>

| Provider | CLI preset | Sign-in method |
| --- | --- | --- |
| OpenAI | `openai` | ChatGPT OAuth with [multiple accounts](docs/official-provider.md) |
| ChatGPT API | `chatgpt-api` | OpenAI OAuth |
| [Claude Code](docs/claude-code.md) | `claude-code` | Local `claude` login or `setup-token` |
| [Google Antigravity](docs/antigravity.md) | `agy` | Personal Google account with session resume via `agy` |
| Gemini CLI | `gemini-cli` | Google OAuth |
| GitHub Copilot | `copilot` | GitHub device code |
| [Kiro](docs/kiro.md) | `kiro` | Local Kiro or `kiro-cli` login |
| OpenCode Go | `opencode-go` | API key, including plan usage |
| Baidu OneAPI | `baidu-oneapi` | API key or DUCX login |
| OpenRouter | `openrouter` | API key |
| DeepSeek | `deepseek` | API key |
| Amazon Bedrock | `aws-bedrock` | Bedrock API key or AWS SigV4 |
| Custom endpoint | `custom` | Custom headers and key; choose the upstream protocol |

With just an OpenCode Go API key, run `codex-mixin --no-tui quota --provider <provider-id>` to see five-hour, weekly and monthly usage and known reset times. Providers with a saved workspace ID and cookie continue to use the billing dashboard.

</details>

## Native plugins

Open [Plugins](docs/assets/APP-Console-Plugins.png) to add providers, redact streaming responses, or monitor model health. Declarative rules run in Rust. Only plugins that need Node.js start a Node.js process. They execute code locally, so install them only from sources you trust.

[Official marketplace](https://github.com/Edward-lyz/codex-mixin-plugins) · [Minimal example and permissions](docs/plugin-api.md) · [Extension guide](docs/extension.md) · [Plugin development skill](skills/mixin-plugin-development/SKILL.md)

## Data and privacy

By default, Mixin sends no usage analytics or crash reports. The gateway listens on `127.0.0.1:8317` by default and forwards requests to your chosen providers. The optional [context engine](docs/context-engine.md) archives older messages locally so the model can retrieve them when needed.

<details>
<summary>When does Mixin make network requests?</summary>

- The standalone web panel listens on port `8318` on all interfaces by default and generates a token on startup. [Access control](SECURITY.md) · [CORS settings](docs/cors.md)
- Adding providers, refreshing model catalogs, and testing connections contact upstream services. Active probes make real requests that may incur charges.
- If you enable **Report code changes to OneAPI** for Baidu OneAPI, Mixin sends code usage data and related session transcripts to that service.
- Mixin looks up model metadata and pricing on `models.dev` and uses GitHub for the official model catalog, update checks, and release downloads.
- Agent version checks and plugin installs contact the relevant registries, marketplace, or download servers. Optional features include DoH lookups for [ECH connections to GPT](docs/ech-gpt.md) and downloading the DUCX login component for Baidu OneAPI.

</details>

## Documentation and license

The [Cloudflare relay](cloudflare/relay/README.md) is independently deployable. Its directory is licensed separately under [MIT](cloudflare/relay/LICENSE). Review the [relay source](cloudflare/relay/src/index.js) and [deployed source digest](https://mixin.edwardlyz.top/_mixin/version).

- **Help**: [Release notes](RELEASE_NOTES.md) · [Backup and restore](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore) · [FAQ](https://github.com/Edward-lyz/codex-mixin/wiki/FAQ) · [Troubleshooting skill](skills/mixin-troubleshooting/SKILL.md)
- **Contribute**: [Architecture](docs/architecture.md) · [Contributing](CONTRIBUTING.md) · [Issues](https://github.com/Edward-lyz/codex-mixin/issues) · [Linux Do](https://linux.do/)
- **License**: [CC BY-NC 4.0](LICENSE) for non-commercial use. Contact the author for commercial licensing. [Third-party notices](NOTICE)
