<p align="center">
  <img src="docs/assets/banner.jpg" alt="Codex Mixin">
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <b>让官方 Codex 和 50 款 Agent 用上任何模型</b><br>
  Rust 编写的本地模型网关：极低开销，零遥测，数据只留在本机
</p>

<p align="center">
  <b>简体中文</b> | <a href="README_en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/Edward-lyz/codex-mixin/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Edward-lyz/codex-mixin?color=blue&label=version"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/releases"><img alt="Platforms" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki"><img alt="Docs" src="https://img.shields.io/badge/docs-GitHub%20Wiki-blueviolet"></a>
</p>

<table>
  <tr>
    <td width="25%" valign="top"><b>极低开销</b><br><sub>后台空闲 6.6 MiB，40 路 1M token 并发请求 24.8 MiB</sub></td>
    <td width="25%" valign="top"><b>零遥测</b><br><sub>没有统计、埋点和崩溃上报，请求只发往你配置的供应商</sub></td>
    <td width="25%" valign="top"><b>模型路由与融合</b><br><sub>故障转移、多模型融合、定时路由，对外只是一个模型名</sub></td>
    <td width="25%" valign="top"><b>插件扩展供应商</b><br><sub>10 个内置预设与自定义端点，另可安装 Pi 插件接入新供应商</sub></td>
  </tr>
</table>

<p align="center">
  <a href="docs/assets/APP-Console-Routing.png"><img src="docs/assets/APP-Console-Routing.png" width="1000" alt="Codex Mixin 路由页的故障转移配置，显示入口模型与备用顺序"></a>
</p>

<p align="center">
  <a href="#核心能力">核心能力</a> ·
  <a href="#资源占用">资源占用</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#界面">界面</a> ·
  <a href="#供应商">供应商</a> ·
  <a href="#agent-接入">Agent 接入</a> ·
  <a href="#文档">文档</a> ·
  <a href="#faq">FAQ</a>
</p>

---

## 核心能力

Codex Mixin 运行在本机，位于 Agent 与模型供应商之间。它在 OpenAI Responses、Chat Completions、Anthropic Messages 和 Gemini 四种协议之间转换请求与流式响应，包括思考内容和工具调用。macOS、Windows 和 Linux 桌面应用与 CLI、Web 面板共用同一套 Rust 网关核心。

### 极低开销

关闭主窗口后，只有后台网关继续运行：空闲占用 6.6 MiB 内存，40 路并发、每路 1,000,000 token 的请求下为 24.8 MiB。同样条件下 Magpie 为 549.7 MiB，CC Switch 为 382.4 MiB。打开完整桌面界面时，40 路并发也只比空闲多 15 MiB。测量条件与完整数据见 [资源占用](#资源占用)。

### 零遥测，数据只留在本机

Codex Mixin 不包含任何统计、埋点或崩溃上报，也不运营自己的服务器。会话归档、用量记录、上下文压缩数据和供应商凭据都保存在本机状态目录。网关默认只监听 `127.0.0.1`。

网关发起的全部外发请求如下，每一项都服务于具体功能，不携带使用数据：

| 目的地 | 触发时机 |
| --- | --- |
| 你添加的模型供应商 | 转发 Agent 请求、刷新模型列表、测试连接、探测模型能力 |
| `models.dev` | 补全模型的上下文窗口、能力和价格；失败时使用本地缓存或内置快照 |
| GitHub | 检查和下载 Codex Mixin 更新；读取官方 Codex 模型目录；探测 Web Search 能力时取参考答案 |
| npm 源（默认 `registry.npmmirror.com`，可更换）或 Homebrew | 安装、升级 Pi 插件，查询或升级 Agent 版本 |
| 社区公益 DoH 服务 | 仅在手动开启 [官方 GPT 的 ECH 直连](docs/ech-gpt.md) 后 |
| 百度 BOS | 仅在 Baidu OneAPI 配置 DUCX 登录时下载登录组件 |

Pi 插件进程启动时固定设置 `PI_TELEMETRY=0`。

### 模型路由与融合：一个模型名背后是一组模型

每条路由对外是一个 `auto/<名称>` 模型，所有接入的客户端都能在模型列表里选到它。三端都可以直接在流程图上编辑路由，命令行使用 `codex-mixin route`。

| 路由类型 | 行为 |
| --- | --- |
| 故障转移 | 原模型在输出前报错（包括额度用尽），或 30 秒内没有输出，按顺序切换到 1–4 个备用模型 |
| 模型融合 | 1–8 个模型并行作答，裁判模型评审，最终模型修改并回复 |
| 定时路由 | 按本地时间把请求交给不同模型，支持 1–24 个时段 |

触发条件、上限与覆盖范围见 [模型路由](docs/model-routing.md)。

### 插件扩展供应商

内置 10 个供应商预设，覆盖 OpenAI、Claude Code、DeepSeek、OpenRouter、Google Antigravity、Kiro、Amazon Bedrock 等，任意兼容端点可用「自定义」接入。内置预设之外的供应商，可以在「插件」→「市场」安装 Pi 插件接入，例如用 `pi-provider-workbuddy` 接入 WorkBuddy 国内版和国际版。插件同步的模型与内置供应商的模型一样，可以加入路由、计入用量、提供给所有接入的 Agent。见 [供应商](#供应商) 和 [用 Pi 插件接入供应商](#用-pi-插件接入供应商)。

### 官方 Codex 原样保留

Codex 以「官方账号模式」接入后，自定义模型加入官方模型选择器，与 GPT 并列。ChatGPT 登录、历史会话、移动端远程任务和语音照常可用。接入和断开都不改动 Codex 的会话数据库与账号状态；断开后，Codex 配置恢复为官方 OpenAI 默认配置。其余 50 款 Agent 的接入方式见 [Agent 接入](#agent-接入)。

### 上下文引擎：压缩历史，原文可恢复

网关为每个会话保存原始消息归档和一份压缩视图。模型通过网关注入的内部工具自行压缩较早的历史，需要时检索或恢复原文；最近 10,000 tokens 始终保持原文。压缩分三级，规则移植自 Billion Context。

引擎默认关闭，用 `codex-mixin context config set --enabled true` 或控制台开关启用。适用的请求路径与全部配置项见 [上下文引擎](docs/context-engine.md)。

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Context.png"><img src="docs/assets/APP-Console-Context.png" alt="桌面控制台中的上下文引擎设置与会话统计"></a><br>
      <sub><b>控制台</b> · 会话数、压缩次数、节省的 Token</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/context-engine-comparison.svg"><img src="docs/assets/context-engine-comparison.svg" alt="内置压缩与归档式分层上下文管理的机制对比"></a><br>
      <sub><b>机制示意</b> · 内置压缩与归档式分层管理</sub>
    </td>
  </tr>
</table>

### 用量逐次可查

本地保留最近 100,000 次回复，记录每次的 Token、缓存命中、思考消耗、首字延迟和输出速度，失败的回复同样入账。菜单栏和托盘直接显示供应商额度。

---

## 资源占用

2026-11-24 在 Apple M2、16 GiB 内存、macOS 27.2 上，使用 Codex Mixin 1.0.0、Magpie 0.1.4734 和 CC Switch 4.0.40 连接本机受控上游。每个请求包含 1,000,000 文本 token 和两张 1024 × 768 PNG，分别测量 0、10、20、40 路并发。

**标准模式**下加载完整桌面界面并隐藏窗口：

| 测量项 | Codex Mixin | Magpie | CC Switch |
| --- | ---: | ---: | ---: |
| 空闲内存 | **160.9 MiB** | 182.5 MiB | 182.5 MiB |
| 10 路活动请求 | **164.9 MiB** | 390.3 MiB | 317.3 MiB |
| 20 路活动请求 | **167.7 MiB** | 397.3 MiB | 346.0 MiB |
| 40 路活动请求 | **175.6 MiB** | 637.6 MiB | 602.7 MiB |
| CPU · 40 路活动请求 | **1.492%** | 5.822% | 1.721% |

<p align="center">
  <a href="docs/benchmarks/2026-11-24-desktop-resource-repeat/normal.png"><img src="docs/benchmarks/2026-11-24-desktop-resource-repeat/normal.png" width="1000" alt="标准模式下 0、10、20、40 路活动请求的物理内存与网关 CPU 实测曲线"></a>
</p>

**轻量模式**下关闭主窗口并保留后台服务；Magpie 在 WebContent 和 GPU 进程均退出后开始采样：

| 测量项 | Codex Mixin | Magpie | CC Switch |
| --- | ---: | ---: | ---: |
| 空闲内存 | **6.6 MiB** | 100.3 MiB | 30.2 MiB |
| 10 路活动请求 | **10.2 MiB** | 273.7 MiB | 140.2 MiB |
| 20 路活动请求 | **15.3 MiB** | 312.1 MiB | 299.0 MiB |
| 40 路活动请求 | **24.8 MiB** | 549.7 MiB | 382.4 MiB |
| CPU · 40 路活动请求 | 1.884% | 6.371% | **1.778%** |

<p align="center">
  <a href="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight.png"><img src="docs/benchmarks/2026-11-24-desktop-resource-repeat/lightweight.png" width="1000" alt="轻量模式下 0、10、20、40 路活动请求的物理内存与网关 CPU 实测曲线"></a>
</p>

内存为应用进程组的 macOS 物理占用，CPU 为网关进程及其已等待子进程的单核占比；各值取三个连续 20 秒窗口均值的中位数。每种模式各进行一次逐档升压，历史和缓存会累积；每轮 210 条请求均通过校验。测量方法、各窗口范围、原始采样和校验数据见 [基准报告](docs/benchmarks/2026-11-24-desktop-resource-repeat/README.md)。

---

## 快速开始

### 安装

从 [Releases](https://github.com/Edward-lyz/codex-mixin/releases/latest) 下载对应平台的发布包，无需安装 Rust 或从源码编译。桌面 App 会自动检查新版本，也可在「设置」里下载并重启。macOS 和 Windows 支持后台下载和安装。关闭窗口、保存草稿并完成当前操作后，运行中的网关空闲满 30 分钟才会自动重启 App。更新包用内置的 Ed25519 公钥校验签名。

| 平台 | 安装 | 入口 |
| --- | --- | --- |
| macOS | 下载 Apple Silicon 或 Intel 的 `.dmg`，将 App 拖入「应用程序」 | 菜单栏图标 →「打开控制台…」 |
| Windows | 选择 x86_64 或 ARM64（`aarch64`），运行 `setup.exe` 安装到当前用户，或解压便携 ZIP 后运行 `Codex Mixin.exe` | 系统托盘图标 →「打开控制台」 |
| Linux 桌面 | 选择 x86_64 或 ARM64 的 `codex-mixin-app-*-linux-gnu.tar.gz`，解压后运行 `./install.sh` | 应用启动器 → Codex Mixin |
| Linux 命令行 | 解压 `codex-mixin-cli-*-linux-musl.tar.gz` 或安装 `.deb`，运行 `codex-mixin panel` | 浏览器打开终端打印的地址 |

```bash
# Homebrew（macOS）安装桌面 App
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

只需要 CLI 时，添加同一个 tap 后运行 `brew install --formula edward-lyz/codex-mixin/codex-mixin`（macOS / Linux）。改用桌面 App 后，可用 `brew uninstall --formula edward-lyz/codex-mixin/codex-mixin` 移除独立 CLI。

```bash
# Docker：8317 是网关，8318 是控制面板；面板地址和 token 用 docker logs codex-mixin 查看
docker run -d --name codex-mixin -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin
```

系统要求、文件名和远程访问方法见 [安装指南](https://github.com/Edward-lyz/codex-mixin/wiki/Installation)。

### 在控制台配置

1. 在「服务商」页添加供应商，填写 API Key 或完成 OAuth 登录。
2. 在模型列表中勾选要使用的模型并保存。
3. 在「Agent」页接入已安装的客户端。接入 Codex 时选择「官方账号模式」。
4. 重启客户端或打开新会话，在模型选择器中选择自定义模型。

需要恢复客户端原配置时，在同一页面断开接入。

### 或者只用命令行

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
codex-mixin provider add --preset deepseek --key sk-...   # 自动发现模型
codex-mixin connect codex
codex-mixin service start
curl http://127.0.0.1:8317/v1/models                      # 返回模型列表即成功
```

<details>
<summary>端口、远程访问与访问密钥</summary>

网关默认只监听本机 `127.0.0.1:8317`，Web 面板默认监听所有网卡的 8318 端口并要求本次启动生成的 Token；端口被占用时，两者都回退到 8000–9000 的空闲端口。

需要让其他设备访问网关时，用 `codex-mixin service start --bind 0.0.0.0:PORT` 启动，监听地址会被保存。监听本机以外的地址时，网关首次启动会生成一个 `sk-` 开头的访问密钥并打印在终端。本机和局域网（10.0.0.0/8、172.16.0.0/12、192.168.0.0/16、169.254.0.0/16、fc00::/7、fe80::/10）的请求不需要密钥；其他来源必须在 `Authorization: Bearer <key>` 或 `x-api-key` 头里携带密钥，否则返回 401。多把密钥用 `codex-mixin config keys list / create / revoke` 或控制面板的「访问密钥」页管理。

访问边界详见 [数据与安全](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security)。

</details>

---

## 界面

macOS、Windows 和 Linux 桌面应用采用同一套 GPUI 界面，页面布局和操作方式在三个平台上一致。你可以在控制台管理服务商和模型、接入 Agent、查看用量，也可以配置上下文引擎和路由。CLI 和 Web 面板同样可以管理网关。

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Models.png"><img src="docs/assets/APP-Console-Models.png" alt="服务商页的模型列表、勾选状态和上下文窗口"></a><br>
      <sub><b>服务商</b> · 模型选择、上下文窗口与能力</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Agents.png"><img src="docs/assets/APP-Console-Agents.png" alt="Agent 页的客户端版本与接入开关"></a><br>
      <sub><b>Agent</b> · 安装版本与接入状态</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Usage.png"><img src="docs/assets/APP-Console-Usage.png" alt="用量页的每日 Token 趋势与按模型统计"></a><br>
      <sub><b>用量</b> · 请求数、Token 趋势与模型统计</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Settings.png"><img src="docs/assets/APP-Console-Settings.png" alt="设置页的应用更新、网关控制、配置备份和诊断"></a><br>
      <sub><b>设置</b> · 网关、应用更新与配置备份</sub>
    </td>
  </tr>
</table>

更多界面见 [产品展示](https://github.com/Edward-lyz/codex-mixin/wiki/Product-Tour)。

---

## 供应商

添加供应商时可选择以下预设，其余兼容端点选择「自定义」。添加后可测试连接、刷新模型列表并探测 Reasoning、Function Calling、Tool Search、Web Search 能力；探测会发送真实请求，可能消耗额度。

添加多个 OAuth 账号时，为每个额外账号指定不同 ID，例如 `codex-mixin --no-tui providers add --preset openai --id work --name Work` 或 `codex-mixin --no-tui providers add --preset agy --id agy-2`。重新登录时追加 `--reauthorize`；模型名称带账号 ID 后缀，例如 `gpt-5.5-work`。Claude Code 可通过 `claude setup-token` 获取令牌，并使用 `--preset claude-code --id work-claude --key @env:CLAUDE_SETUP_TOKEN` 添加独立账号。

| 预设 | 供应商 | 上游协议 | 鉴权 |
| --- | --- | --- | --- |
| `openai` | OpenAI 官方 | OpenAI Responses | ChatGPT OAuth |
| `claude-code` | Claude Code | Anthropic Messages | 复用本机 Claude Code 登录，经内置 PTY／ConPTY 桥接调用官方 `claude` |
| `baidu-oneapi` | Baidu OneAPI | Anthropic Messages；GPT 系列走 OpenAI Responses | API Key |
| `openrouter` | OpenRouter | OpenAI Chat Completions | API Key |
| `deepseek` | DeepSeek | OpenAI Responses | API Key |
| `agy` | Google Antigravity | Gemini | Google OAuth |
| `kiro` | Kiro | Anthropic Messages | 复用本机 Kiro / `kiro-cli` 登录 |
| `opencode-go` | OpenCode Go | OpenAI Responses | API Key，自动附加会话亲和 Header |
| `aws-bedrock` | Amazon Bedrock (Mantle) | Anthropic Messages | Bedrock API Key 或 AWS 访问密钥 |
| `custom` | 任意兼容端点 | OpenAI Responses（默认） | 自定义 Header 与 Key |

Claude Code 订阅复用本机登录，通过内置的 PTY／ConPTY 桥接运行官方交互式 `claude`，支持流式输出、MCP 工具往返和进程内会话复用。此路径需要安装 Claude Code，流式采集依赖其 Bun 运行时；运行时不兼容时会明确报错。

### 用 Pi 插件接入供应商

Codex Mixin 1.0.1 支持把 Pi 插件注册的模型供应商接入网关，运行插件需要 Node.js 22.19 或更新版本。例如，`pi-provider-workbuddy` 可以接入 WorkBuddy 国内版和国际版的模型。

1. 在桌面控制台或 Web 面板打开「插件」→「市场」，搜索并安装 `pi-provider-workbuddy`。
2. 在「已安装」里管理插件。如需授权，选择相应的供应商登录，再点「同步模型」。
3. 在「服务商」查看同步后的模型，在「Agent」接入客户端后即可通过网关使用。

<p align="center">
  <a href="docs/assets/APP-Console-Plugins.png"><img src="docs/assets/APP-Console-Plugins.png" width="1000" alt="Codex Mixin 插件页中的 WorkBuddy 供应商插件详情与同步模型按钮"></a>
</p>

---

## Agent 接入

支持 51 款 Agent。其中 48 款经网关使用自定义模型，断开时恢复托管字段并保留无关配置；Cursor CLI、Copilot CLI、Devin 使用厂商账号管理厂商原生模型。各客户端的接入前提见 [接入契约](docs/agent-integration-contracts.md)。

<details>
<summary>展开 51 款 Agent 列表</summary>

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
  </tr>
</table>

</details>

---

## 文档

使用教程在 [GitHub Wiki](https://github.com/Edward-lyz/codex-mixin/wiki)：

- [安装](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) 与 [快速上手](https://github.com/Edward-lyz/codex-mixin/wiki/Quick-Start)
- [供应商与模型](https://github.com/Edward-lyz/codex-mixin/wiki/Providers-and-Models)
- [客户端接入](https://github.com/Edward-lyz/codex-mixin/wiki/Client-Integrations)
- [用量与额度](https://github.com/Edward-lyz/codex-mixin/wiki/Usage-and-Quota)
- [配置备份与恢复](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore)
- [CLI 参考](https://github.com/Edward-lyz/codex-mixin/wiki/CLI-Reference)
- [故障排查](https://github.com/Edward-lyz/codex-mixin/wiki/Troubleshooting) 与 [FAQ](https://github.com/Edward-lyz/codex-mixin/wiki/FAQ)

设计与机制文档在仓库内：

- [架构与模块边界](docs/architecture.md)
- [模型路由](docs/model-routing.md)
- [长上下文引擎](docs/context-engine.md)
- [Agent 接入契约](docs/agent-integration-contracts.md)
- [Google Antigravity](docs/antigravity.md)
- [官方 GPT 的 ECH 直连（实验性）](docs/ech-gpt.md)
- [浏览器跨域白名单](docs/cors.md)

版本变更见 [RELEASE_NOTES.md](RELEASE_NOTES.md)。

---

## FAQ

<details>
<summary>接入后还能用 ChatGPT 登录和官方 GPT 吗？</summary>

可以。Codex 选择「官方账号模式」接入后，自定义模型加入官方模型选择器，登录、历史会话与移动端远程任务继续可用。接入和断开都不改动 Codex 的会话数据库与账号状态。详见 [客户端接入](https://github.com/Edward-lyz/codex-mixin/wiki/Client-Integrations)。

</details>

<details>
<summary>51 款 Agent 都能使用自定义网关模型吗？</summary>

48 款支持网关配置或原生应用接入；Cursor CLI、Copilot CLI、Devin 通过厂商账号管理厂商原生模型。原生应用和终端启动各有前提，见 [接入契约](docs/agent-integration-contracts.md)。

</details>

<details>
<summary>远程 Linux 开发机怎么打开面板？</summary>

解压发布包后运行 `./codex-mixin panel`，保持进程运行，使用可访问的主机地址打开终端打印的面板地址。面板默认监听所有网卡的 8318 端口（被占用时回退到 8000–9000 的空闲端口），需要本次启动生成的 Token。详见 [安装指南](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) 和 [数据与安全](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security)。

</details>

<details>
<summary>上下文引擎会压缩所有请求吗？</summary>

默认关闭。开启后需要会话标识和支持的请求路径：Responses 及可保真映射的原生 Anthropic Messages 内容可进入共享回路；托管工具及无法保真映射的原生内容继续直通。详见 [上下文引擎](docs/context-engine.md)。

</details>

<details>
<summary>导出的备份文件加密了吗？</summary>

没有。备份包含 API Key，使用 Base64 编码，请按凭据妥善保管。详见 [配置备份与恢复](https://github.com/Edward-lyz/codex-mixin/wiki/Configuration-Backup-and-Restore)。

</details>

---

## 许可证

本项目以 [CC BY-NC 4.0](LICENSE) 授权：可以自由使用、修改和再分发，需署名，不得用于商业目的。商业授权请联系作者。第三方声明见 [NOTICE](NOTICE)。

---

## Links

- [Linux Do](https://linux.do/)
