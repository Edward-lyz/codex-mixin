<p align="center">
  <a href="https://mixin.edwardlyz.top/"><img src="website/assets/pinwheel.webp" width="520" alt="开发者和猫坐在电脑前，一只蓝色纸风车把几个小机器人连在一起"></a>
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <strong>小而美的本地 AI 网关</strong><br>
  极致性能和极致颜值
</p>

<p align="center">
  <a href="#快速安装"><strong>下载</strong></a> ·
  <a href="https://mixin.edwardlyz.top/">官网</a> ·
  <a href="#支持的-agent">52 款 Agent</a> ·
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki">文档</a> ·
  <a href="README_en.md">English</a>
</p>

**原生的 Codex 体验** 用订阅账号或 API Key [添加模型](docs/assets/APP-Console-Models.png)，为[常用助手](docs/assets/APP-Console-Agents.png)打开接入开关。Codex 选择「官方账号 + 自定义模型」后，两类模型并排显示，原来的登录和会话都在。Dots，语音和原生功能全部保留，跨供应商调用子代理兼容加密密文，丝滑无阻。

**极致的性能打磨**。Rust 核心反复优化，UI 层面精雕细琢，不浪费每一次内存使用。仅 [3.6MB](docs/benchmarks/2026-12-15-gateway-memory.md) 内存即可完成所有任务，为你而生。

**广泛的框架支持**：统一管理 Claude Code、Claude 桌面版、ZCode、DSH、Pi、Pi Roam 等 [52 款编程助手](#支持的-agent)。

**合理的上下文管理**。内置 [Billion Context](docs/context-engine.md#模型侧接口) 原版算法后逐步打磨，为模型长上下文工作保驾护航。

**高级的模型融合。** 建好名为 `fusion` 的[融合路由](https://mixin.edwardlyz.top/#fusion)，兼顾性能和开销。在助手里选 `auto/fusion`。改一句文案，可以让一个模型直接答；重构一个模块，Mixin 可以请多个模型并行复审。也支持[定时切换和故障转移](docs/model-routing.md)。

**实时的查看用量。** 每次请求用了哪个模型、等了多久、预计花了多少，都能在[用量](docs/assets/APP-Console-Usage.png)里查到。

**原生的插件能力**。代码的每一层都做好了[插件](#原生插件)准备，无论远端还是[本地开发](docs/extension.md)都可以丝滑接入。

**高效的数字提醒**。你关心的任何一个额度，都可以直接显示在[菜单栏](RELEASE_NOTES.md#v106)实时刷新，不再为了额度忧心。

## 快速安装

| 平台 | 下载桌面版 | 安装 |
| --- | --- | --- |
| macOS | [Apple Silicon](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-aarch64-apple-darwin.dmg) · [Intel](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-x86_64-apple-darwin.dmg) | 打开 `.dmg`，将应用拖入「应用程序」 |
| Windows | [x64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-windows-x86_64-setup.exe) · [ARM64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-windows-aarch64-setup.exe) | 运行 `.exe` 安装程序 |
| Linux | [x64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-app-x86_64-unknown-linux-gnu.tar.gz) · [ARM64](https://github.com/Edward-lyz/codex-mixin/releases/latest/download/codex-mixin-app-aarch64-unknown-linux-gnu.tar.gz) | 解压后进入目录，运行 `./install.sh` |

在 **服务商** 里登录或填入 API Key，勾选模型并应用更改。在 **Agent** 里接入助手，重启助手后就能选用新模型。要恢复原配置，关闭对应的接入开关。

[Codex Desktop 图解](https://mixin.edwardlyz.top/guides/codex-desktop-custom-models/) · [Claude Code 图解](https://mixin.edwardlyz.top/guides/claude-code-openai-api/) · [全部安装包与校验和](https://github.com/Edward-lyz/codex-mixin/releases/latest)

<details>
<summary>用 Homebrew 安装</summary>

macOS 桌面版：

```sh
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

只安装 CLI（macOS / Linux）时，将第二行的 `--cask` 换成 `--formula`。

</details>

<details>
<summary>命令行与 Web 面板（macOS / Linux）</summary>

无需安装桌面版。运行以下命令安装 CLI，默认目录为 `~/.local/bin`：

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
```

按提示配置 `PATH`，运行 `codex-mixin panel --bind 127.0.0.1:8318`，打开终端打印的带令牌地址。端口被占用时可修改 `--bind` 指定的端口。[CLI 参考](https://github.com/Edward-lyz/codex-mixin/wiki/CLI-Reference)

</details>

<details>
<summary>Docker 部署</summary>

```sh
docker run -d --name codex-mixin \
  -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 \
  -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin
docker logs codex-mixin
```

打开宿主机上的 `http://127.0.0.1:8318`，输入本次启动日志中的令牌。新卷首次启动时，在面板添加服务商并选择模型，网关会自动启动。客户端的 API 地址为 `http://127.0.0.1:8317/v1`。保留 `/data` 卷，重启时会沿用已有配置。

使用反向代理时，将面板转发到 `8318` 端口，保留 `Authorization` 请求头。用 `8318` 端口的 `/` 检查面板是否可用，用 `8317` 端口的 `/healthz` 检查网关是否就绪。首次配置完成前，网关端口尚未监听。

</details>

### 个人云网关

把服务商账号留在 VPS 上，运行 `codex-mixin serve --remote-only --bind 127.0.0.1:8317`，用 HTTPS 反向代理或 SSH 隧道接入。在服务端 **访问密钥 → 远程 Mixin** 生成一次性短链。另一台电脑在 **新增服务商 → Remote Mixin** 粘贴短链，模型和路由会自动同步。客户端可查看各服务商额度，在用量页切换本机明细和云端总量，按模型查看 Token 和预估费用。[部署、配对与吊销设备](docs/remote-mixin.md)

### 更改配置目录

在 **设置 → 诊断 → 配置目录 → 更改目录** 选择私人空目录。迁移会短暂停止空闲网关，复制配置、密钥、登录状态、数据库和恢复记录，校验后再切换。旧目录保留为恢复副本，含敏感凭据。Codex 自己的 `CODEX_HOME` 不变。

```sh
codex-mixin config location --json
codex-mixin config relocate /path/to/mixin --dry-run
codex-mixin config relocate /path/to/mixin
```

优先级：`CODEX_GATEWAY_CONFIG`（文件）→ `CODEX_MIXIN_HOME`（绝对目录，可用于便携部署）→ 已保存目录 → `~/.codex-mixin`。两个环境变量只选择位置，不复制数据，持久迁移前请先取消设置。Linux 在 `$XDG_CONFIG_HOME/codex-mixin/state-home.json` 记录选择，未设置 XDG 时使用 `~/.config`。

如果接入 Pi 或 OpenCode 时指定了自定义路径，迁移前请将 `PI_CODING_AGENT_DIR` 设为 Pi 的实际目录、`OPENCODE_CONFIG` 设为 OpenCode 的实际文件，或先断开自定义接入再迁移。迁移中断后，下次启动会按已保存的位置恢复客户端引用。若客户端文件被手动修改，先核对冲突文件再重试。

回到默认目录时，先用 `config location --json` 查看 `offline`。若为 `false`，先将默认目录的原恢复副本移到安全位置，再运行 `codex-mixin config relocate --reset` 复制当前数据。若为 `true`，可重新接入原磁盘，或直接运行 `--reset` 启用默认目录中可读取的旧副本；旧副本不含迁移后在外置盘上发生的改动。

## 支持的 Agent

**50 款编程助手可以使用网关模型。** Claude Desktop 支持 Code 标签页，Cline 支持 CLI 和 SDK。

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
  <tr><th colspan="2">仅管理厂商原生模型</th><th>编排客户端</th></tr>
  <tr>
    <td align="center" width="25%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/copilot-dark.svg"><img src="docs/assets/agents/copilot-light.svg" width="30" height="30" alt=""></picture><br><sub>Copilot CLI</sub></td>
    <td align="center" width="25%"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/agents/devin-dark.svg"><img src="docs/assets/agents/devin-light.svg" width="30" height="30" alt=""></picture><br><sub>Devin</sub></td>
    <td align="center" width="25%"><img src="desktop/assets/agents/crommacode.png" width="30" height="30" alt=""><br><sub>CrommaCode</sub></td>
  </tr>
</table>

运行 `codex-mixin agent connect piroam`，即可在 Pi Roam 的 `default` 实例中选择 `codex-mixin` 下的模型。Pi CLI 的配置保持不变。

在 CrommaCode 中选择本地 Agent，再将 Codex Mixin 设为模型提供商。[查看各客户端的接入条件](docs/agent-integration-contracts.md)

## 服务商

网关在 OpenAI Responses、Chat Completions、Anthropic Messages 和 Gemini 之间转换请求与流式响应，支持工具调用和图片。

<details>
<summary>13 个服务商预设及登录方式</summary>

| 服务商 | CLI 预设 | 登录方式 |
| --- | --- | --- |
| OpenAI | `openai` | ChatGPT OAuth，可[添加多个账号](docs/official-provider.md) |
| ChatGPT API | `chatgpt-api` | OpenAI OAuth |
| [Claude Code](docs/claude-code.md) | `claude-code` | 本机 `claude` 登录或 `setup-token` |
| [Google Antigravity](docs/antigravity.md) | `agy` | 个人 Google 账号，通过 `agy` 恢复会话 |
| Gemini CLI | `gemini-cli` | Google OAuth |
| GitHub Copilot | `copilot` | GitHub 设备码 |
| [Kiro](docs/kiro.md) | `kiro` | 本机 Kiro 或 `kiro-cli` 登录 |
| OpenCode Go | `opencode-go` | API Key，支持直接查询套餐额度 |
| Baidu OneAPI | `baidu-oneapi` | API Key 或 DUCX 登录 |
| OpenRouter | `openrouter` | API Key |
| DeepSeek | `deepseek` | API Key |
| Amazon Bedrock | `aws-bedrock` | Bedrock API Key 或 AWS SigV4 |
| 自定义兼容端点 | `custom` | 自定义请求头和密钥，按上游选择协议 |

仅配置 OpenCode Go 密钥时，运行 `codex-mixin --no-tui quota --provider <服务商ID>` 即可查看 5 小时、周和月额度及已知重置时间。已配置工作区 ID 与 Cookie 的实例继续读取网页账单。

</details>

## 原生插件

在[插件页](docs/assets/APP-Console-Plugins.png)按需安装新服务商、流式脱敏或模型健康监测。声明式规则直接在 Rust 中运行，只有需要 Node.js 的插件才启动对应进程。Node.js 插件会在本机执行代码，请只安装可信来源的插件。

[官方市场](https://github.com/Edward-lyz/codex-mixin-plugins) · [最小示例与授权](docs/plugin-api.md) · [扩展指南](docs/extension.md) · [插件开发 Skill](skills/mixin-plugin-development/SKILL.md)

## 数据与隐私

Mixin 默认不上报使用统计或崩溃日志。网关默认监听 `127.0.0.1:8317`，请求发给所选模型的服务商。开启[上下文引擎](docs/context-engine.md)后，较早的消息归档在本地，模型需要时可以查回原文。

<details>
<summary>哪些操作会联网？</summary>

- 独立 Web 面板默认监听所有网卡的 `8318` 端口，每次启动生成访问令牌。[访问控制](SECURITY.md) · [CORS 配置](docs/cors.md)
- 添加服务商、刷新模型目录和测试连接会访问上游。主动探测会发起真实请求，可能计费。
- 如果手动开启 Baidu OneAPI 的「向 OneAPI 上报代码变更」，Mixin 会向该服务上传代码使用数据和相关会话记录。
- 网关从 `models.dev` 补全模型信息和价格，从 GitHub 读取官方模型目录、检查更新或下载发布包。
- 检查助手版本或安装插件时会访问相应的软件源、插件市场或下载地址。可选功能还包括[官方 GPT 的 ECH 直连](docs/ech-gpt.md)使用的 DoH 查询，以及 Baidu OneAPI 的 DUCX 登录组件下载。

</details>

## 文档与许可

[Cloudflare 加密中继](cloudflare/relay/README.md) 可独立部署，该目录单独采用 [MIT 许可](cloudflare/relay/LICENSE)。可查看[中继源码](cloudflare/relay/src/index.js)、隐私说明与[线上版本](https://mixin.edwardlyz.top/_mixin/version)。

- **使用**：[版本变更](RELEASE_NOTES.md) · [备份与恢复](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore) · [常见问题](https://github.com/Edward-lyz/codex-mixin/wiki/FAQ) · [排障 Skill](skills/mixin-troubleshooting/SKILL.md)
- **参与项目**：[架构](docs/architecture.md) · [贡献指南](CONTRIBUTING.md) · [反馈问题](https://github.com/Edward-lyz/codex-mixin/issues) · [Linux Do](https://linux.do/)
- **许可**：[CC BY-NC 4.0](LICENSE)，限非商业使用。商业授权请联系作者。[第三方声明](NOTICE)
