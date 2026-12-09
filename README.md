<p align="center">
  <img src="docs/assets/app-icon.png" width="88" alt="Codex Mixin Logo">
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <b>让官方 Codex 和 52 款 Coding Agent 用上任何模型，并接入 CrommaCode 编排客户端</b><br>
  Rust 编写的本地模型网关 · 多协议转换 · 智能路由 · 极低开销 · 零遥测
</p>

<p align="center">
  <b>简体中文</b> | <a href="README_en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/Edward-lyz/codex-mixin/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Edward-lyz/codex-mixin?color=blue&label=version"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/releases"><img alt="Platforms" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki"><img alt="Docs" src="https://img.shields.io/badge/docs-GitHub%20Wiki-blueviolet"></a>
</p>

<p align="center">
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#界面">界面</a> ·
  <a href="#供应商与-agent">供应商与 Agent</a> ·
  <a href="#资源占用">资源占用</a> ·
  <a href="#文档与许可">文档与许可</a>
</p>

<p align="center">
  <a href="docs/assets/APP-Console-Routing.png"><img src="docs/assets/APP-Console-Routing.png" width="900" alt="Codex Mixin 路由页的故障转移配置，显示入口模型与备用顺序"></a>
</p>

---

## 核心亮点

- **官方 Codex 无损共存**：以「官方账号模式」接入后，自定义模型直接并入官方模型选择器，与 GPT 并列；ChatGPT 登录、历史会话、移动端远程任务和语音照常可用，断开即恢复官方默认配置。
- **Claude Code 与 AGY 原生会话桥接**：反代 Claude Code 与 Google Antigravity（AGY）时，先构造完整的真实会话历史（含消息、系统指令与工具调用记录），再通过官方 CLI `--resume` 恢复会话并直接模拟终端交互（PTY／ConPTY）获取输出，与原生客户端行为一致，避免计费异常与风控异常。
- **四协议本地互转**：在 OpenAI Responses、Chat Completions、Anthropic Messages 与 Gemini 之间转换请求和流式响应（含思考内容与工具调用）。macOS、Windows、Linux 桌面端（GPUI）、Web 面板与 CLI 共用同一套 Rust 网关核心。
- **可视化模型路由与融合**：每条路由对外暴露为 `auto/<名称>` 模型，支持三端流程图编辑与 `codex-mixin route`：
  - **故障转移**：原模型输出前报错（含额度用尽）或 30 秒无输出时，按顺序切换 1–4 个备用模型；
  - **多模型融合**：1–8 个模型并行作答，裁判模型评审，最终模型修改并回复；
  - **规划与执行**：显式选择 `auto/<id>`，让一个模型规划，另一个模型接收原任务与计划并执行；工具续调直接交给执行模型。
  - **定时路由**：按本地时间分 1–24 个时段路由到不同模型。[详见模型路由 →](docs/model-routing.md)
- **Mixin 插件扩展模型供应商**：在控制台「插件」页从官方市场安装 Mixin 原生插件（如 `workbuddy-proxy`），即可接入新服务商，并附带额度卡片、模型健康观测与流式脱敏守护。声明式插件与被动的模型指纹遥测均在进程内原生运行；Node.js 插件优先复用系统 Node.js 18+，本机未安装时在首次安装或运行插件时自动按需下载经 SHA-256 校验的 Node.js LTS 单文件，安装包本身保持轻量。同步后的模型可加入路由、计入用量并分发给已接入的 Agent。
- **上下文引擎与逐次用量**：可选的三级分层压缩始终保留最近 10,000 tokens 原文，更早历史由模型按需检索或恢复原消息；本地记录最近 100,000 次回复的 Token、缓存命中、首字延迟和输出速度，并在菜单栏／托盘展示额度。[详见上下文引擎 →](docs/context-engine.md)
- **极低开销，本地零遥测**：关闭窗口后后台网关空闲仅占 **6.6 MiB** 内存（40 路 1M-token 并发 **24.8 MiB**）；默认仅监听 `127.0.0.1`，无任何统计、埋点或崩溃上报，凭据与归档只留在本机，插件子进程关闭厂商遥测环境变量。

<details>
<summary>查看网关全部外发请求（均服务于具体功能，不携带使用数据）</summary>

| 目的地 | 触发时机 |
| --- | --- |
| 你添加的模型供应商 | 转发 Agent 请求、刷新模型列表、测试连接、探测模型能力 |
| `models.dev` | 补全模型上下文窗口、能力与价格；失败时使用本地缓存或内置快照 |
| GitHub | 检查与下载更新；读取官方 Codex 模型目录；探测 Web Search 能力时取参考答案 |
| npm 源或 Homebrew | 查询或升级 Coding Agent 版本 |
| 插件市场索引（`raw.githubusercontent.com`，可换地址） | 拉取 Mixin 插件列表与下载安装包 |
| 社区公益 DoH 服务 | 仅在手动开启 [官方 GPT 的 ECH 直连](docs/ech-gpt.md) 后 |
| 百度 BOS | 仅在 Baidu OneAPI 配置 DUCX 登录时下载登录组件 |

</details>

---

## 快速开始

### 桌面端（推荐）

从 [Releases](https://github.com/Edward-lyz/codex-mixin/releases/latest) 下载对应安装包（macOS `.dmg`、Windows `setup.exe` 或便携 ZIP、Linux 桌面 `codex-mixin-app-*-linux-gnu.tar.gz` 运行 `./install.sh`），或通过 Homebrew 安装：

```bash
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

打开控制台（菜单栏／系统托盘图标 → 打开控制台）：
1. 在 **服务商** 添加供应商并完成 API Key 或 OAuth 授权，勾选要启用的模型；
2. 在 **Agent** 一键接入已安装的客户端（Codex 选择「官方账号模式」）；
3. 重启客户端或新建会话，在模型选择器中挑选模型即可（断开即恢复客户端原配置）。

### 命令行与容器（Linux 服务器 / 无桌面环境）

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
codex-mixin provider add --preset deepseek --key sk-...   # 自动发现模型
codex-mixin connect codex
codex-mixin service start
curl http://127.0.0.1:8317/v1/models                      # 返回模型列表即成功
```

- **Homebrew 独立 CLI**（macOS / Linux）：`brew install --formula edward-lyz/codex-mixin/codex-mixin`；远程管理可运行 `codex-mixin panel` 打开 Web 面板。
- **Docker**：`docker run -d --name codex-mixin -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin`（面板地址和 Token 通过 `docker logs codex-mixin` 查看）。

<details>
<summary>端口、远程访问与访问密钥</summary>

网关默认监听 `127.0.0.1:8317`，Web 面板监听所有网卡 `8318` 端口并要求启动时生成的 Token（端口冲突时自动回退至 `8000–9000`）。

需要跨设备访问网关时，使用 `codex-mixin service start --bind 0.0.0.0:PORT` 启动；首次非本机监听会自动生成 `sk-` 密钥。本机与局域网私网请求无需密钥，其他来源需通过 `Authorization: Bearer <key>` 或 `x-api-key` 认证，可用 `codex-mixin config keys` 或控制面板「访问密钥」页管理。详见 [安装指南](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) 与 [数据与安全](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security)。

</details>

---

## 界面

macOS、Windows 与 Linux 桌面应用共用同一套 GPUI 界面，控制台、Web 面板与 CLI 保持一致的能力边界。

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Models.png"><img src="docs/assets/APP-Console-Models.png" alt="服务商页的模型列表、勾选状态和上下文窗口"></a><br>
      <sub><b>服务商</b> · 模型选择、上下文窗口与能力探测</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Agents.png"><img src="docs/assets/APP-Console-Agents.png" alt="Agent 页的客户端版本与接入开关"></a><br>
      <sub><b>Agent</b> · 客户端版本检查与一键接入／断开</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Usage.png"><img src="docs/assets/APP-Console-Usage.png" alt="用量页的每日 Token 趋势与按模型统计"></a><br>
      <sub><b>用量</b> · 请求趋势、缓存命中与首字延迟</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Context.png"><img src="docs/assets/APP-Console-Context.png" alt="桌面控制台中的上下文引擎设置与会话统计"></a><br>
      <sub><b>上下文</b> · 分层压缩规则与会话节省统计</sub>
    </td>
  </tr>
</table>

---

## 供应商与 Agent

### 内置供应商预设与 Mixin 插件

| 预设 | 供应商 | 上游协议 | 鉴权方式 |
| --- | --- | --- | --- |
| `openai` | OpenAI 官方 | OpenAI Responses | ChatGPT OAuth |
| `claude-code` | Claude Code | Anthropic Messages | 复用本机登录，经内置 PTY／ConPTY 桥接官方 `claude`（或 `setup-token`） |
| `baidu-oneapi` | Baidu OneAPI | Anthropic Messages / OpenAI Responses | API Key |
| `openrouter` | OpenRouter | OpenAI Chat Completions | API Key |
| `deepseek` | DeepSeek | OpenAI Responses | API Key |
| `agy` | Google Antigravity 个人版 | Gemini | 个人 Google OAuth，经官方 `agy` 恢复会话 |
| `kiro` | Kiro | Anthropic Messages | 复用本机 Kiro / `kiro-cli` 登录 |
| `opencode-go` | OpenCode Go | OpenAI Responses | API Key（自动附加会话亲和 Header） |
| `aws-bedrock` | Amazon Bedrock (Mantle) | Anthropic Messages | Bedrock API Key 或 AWS 访问密钥 |
| `custom` | 任意兼容端点 | OpenAI Responses（默认） | 自定义 Header 与 Key |

- **多账号**：通过 `--id` 添加独立账号（如 `codex-mixin --no-tui providers add --preset openai --id work`），模型名自动附带后缀（如 `gpt-5.5-work`）。
- **Mixin 插件扩展**：在控制台「插件 → 发现」安装插件（如 `workbuddy-proxy`），到「已安装」里打开详情连接账号。插件供应商可参与路由和用量统计，额度卡片与健康信号显示在插件详情中。开发者可用 `codex-mixin plugin install --source ./my-plugin` 直接安装本地目录。[本地插件开发示例](docs/extension.md#在本地开发和安装原生插件)

### 给 Coding Agent 使用的技能

- [`mixin-troubleshooting`](skills/mixin-troubleshooting/SKILL.md) 指导 Agent 沿客户端、网关、模型路由、上游请求和流式响应逐层排障，也覆盖用量、桌面端、Web 面板和插件。
- [`mixin-plugin-development`](skills/mixin-plugin-development/SKILL.md) 指导 Agent 创建、安装和验证本地插件，并附带可运行的示例。

可以把整个技能目录复制到 Agent 的技能目录，也可以直接把安装包里的 `SKILL.md` 路径交给 Agent。macOS App 中的位置是 `Contents/Resources/skills/`，Windows 和 Linux 桌面包及独立 CLI 压缩包中的位置是 `skills/`。Debian 包和容器使用 `/usr/share/codex-mixin/skills/`，Homebrew 使用公式 `pkgshare` 下的 `skills/`。

### 支持 52 款 Coding Agent 与 CrommaCode 编排客户端

其中 **49 款 Coding Agent 与 CrommaCode 编排客户端** 经网关使用自定义模型（断开时恢复托管字段并保留无关配置）；**Cursor CLI、Copilot CLI、Devin** 通过厂商账号管理原生模型。CrommaCode 本身不是 Agent 引擎，而是选择本地 Agent 的前端与编排客户端，Codex Mixin 在其中作为模型提供商出现。各客户端前提与隔离细节见 [接入契约](docs/agent-integration-contracts.md)。

<details>
<summary>展开完整接入列表</summary>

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
      <sub>Cursor CLI · 原生模型</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/cursor-local-light.svg#gh-light-mode-only" width="36" height="36" alt="Cursor logo"><img src="docs/assets/agents/cursor-local-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Cursor logo"><br>
      <sub>Cursor</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/copilot-light.svg#gh-light-mode-only" width="36" height="36" alt="Copilot CLI logo"><img src="docs/assets/agents/copilot-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Copilot CLI logo"><br>
      <sub>Copilot CLI · 原生模型</sub>
    </td>
    <td width="20%" align="center">
      <img src="docs/assets/agents/devin-light.svg#gh-light-mode-only" width="36" height="36" alt="Devin logo"><img src="docs/assets/agents/devin-dark.svg#gh-dark-mode-only" width="36" height="36" alt="Devin logo"><br>
      <sub>Devin · 原生模型</sub>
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
    <td width="20%" align="center">
      <img src="desktop/assets/agents/crommacode.png" width="36" height="36" alt="CrommaCode logo"><br>
      <sub>CrommaCode · 编排客户端</sub>
    </td>
  </tr>
</table>

</details>

---

## 资源占用

2026-11-24 在 Apple M2（16 GiB、macOS 27.2）上以每路 1,000,000 文本 token + 两张 1024×768 PNG 的并发请求实测（Codex Mixin 1.0.0、Magpie 0.1.4734、CC Switch 4.0.40；物理内存取三个连续 20 秒窗口均值中位数）：

| 模式 · 测量项 | Codex Mixin | Magpie | CC Switch |
| --- | ---: | ---: | ---: |
| 轻量模式（仅后台网关）· 空闲内存 | **6.6 MiB** | 100.3 MiB | 30.2 MiB |
| 轻量模式（仅后台网关）· 40 路并发 | **24.8 MiB** | 549.7 MiB | 382.4 MiB |
| 标准模式（完整桌面 UI）· 空闲内存 | **160.9 MiB** | 182.5 MiB | 182.5 MiB |
| 标准模式（完整桌面 UI）· 40 路并发 | **175.6 MiB** | 637.6 MiB | 602.7 MiB |
| 标准模式（完整桌面 UI）· 40 路 CPU | **1.492%** | 5.822% | 1.721% |

<p align="center">
  <a href="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight.png"><img src="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight.png" width="900" alt="轻量模式下 0、10、20、40 路活动请求的物理内存与网关 CPU 实测曲线"></a>
</p>

完整 0/10/20/40 路阶梯数据、标准模式曲线、测量方法与校验数据见 [基准报告](docs/benchmarks/2026-11-24-desktop-resource-repeat/README.md)。

---

## 文档与许可

- **使用教程（[GitHub Wiki](https://github.com/Edward-lyz/codex-mixin/wiki)）**：[安装](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) · [快速上手](https://github.com/Edward-lyz/codex-mixin/wiki/Quick-Start) · [供应商与模型](https://github.com/Edward-lyz/codex-mixin/wiki/Providers-and-Models) · [客户端接入](https://github.com/Edward-lyz/codex-mixin/wiki/Client-Integrations) · [用量与额度](https://github.com/Edward-lyz/codex-mixin/wiki/Usage-and-Quota) · [备份与恢复](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore) · [CLI 参考](https://github.com/Edward-lyz/codex-mixin/wiki/CLI-Reference) · [数据与安全](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security) · [FAQ](https://github.com/Edward-lyz/codex-mixin/wiki/FAQ)
- **设计与机制**：[架构边界](docs/architecture.md) · [模型路由](docs/model-routing.md) · [长上下文引擎](docs/context-engine.md) · [Agent 接入契约](docs/agent-integration-contracts.md) · [Google Antigravity](docs/antigravity.md) · [官方 GPT 的 ECH 直连](docs/ech-gpt.md) · [CORS 白名单](docs/cors.md) · [版本变更](RELEASE_NOTES.md)
- **许可证**：本项目以 [CC BY-NC 4.0](LICENSE) 授权（非商业使用，商业授权请联系作者），第三方声明见 [NOTICE](NOTICE)。
- **Links**：[Linux Do](https://linux.do/)
