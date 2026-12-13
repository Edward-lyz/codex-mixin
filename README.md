<p align="center">
  <a href="https://mixin.edwardlyz.top/"><img src="website/assets/pinwheel.webp" width="520" alt="Codex Mixin · 换个模型，不用换工具"></a>
</p>

<h1 align="center">Codex Mixin</h1>

<p align="center">
  <b>轻量全能的高颜值本地 AI 网关 —— 让官方 Codex 与 52 款 Coding Agent 用上任何模型，原生支持插件扩展</b><br>
  Rust 单核驱动 · 6.6 MiB 空闲内存 · 四协议互转 · 可视化路由与融合 · 原生插件 · 零遥测
</p>

<p align="center">
  <b>简体中文</b> | <a href="README_en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/Edward-lyz/codex-mixin/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Edward-lyz/codex-mixin?color=blue&label=version"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/releases"><img alt="Platforms" src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux%20%7C%20Docker-lightgrey"></a>
  <a href="https://github.com/Edward-lyz/codex-mixin/wiki"><img alt="Docs" src="https://img.shields.io/badge/docs-GitHub%20Wiki-blueviolet"></a>
</p>

<p align="center">
  <a href="https://mixin.edwardlyz.top/">官网</a> ·
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#快速安装">快速安装</a> ·
  <a href="#原生插件">原生插件</a> ·
  <a href="#界面预览">界面预览</a> ·
  <a href="#供应商与-agent">供应商与 Agent</a> ·
  <a href="#资源占用">资源占用</a> ·
  <a href="#文档与许可">文档与许可</a>
</p>

<p align="center">
  <a href="docs/assets/APP-Console-Routing.png"><img src="docs/assets/APP-Console-Routing.png" width="900" alt="Codex Mixin 的 Fusion 路由图：直接回答、串联打分与专家复审"></a><br>
  <sub><b>多模型融合</b> · 在助手中选一次 <code>auto/fusion</code>，每轮对话按任务难度选择回答方式。<a href="docs/model-routing.md">查看调度规则</a></sub>
</p>

---

## 核心亮点

macOS、Windows、Linux 原生 GPUI 桌面控制台、内置 Web 面板与独立 CLI 共用同一套 Rust 网关核心。轻量模式退出桌面界面、仅保留后台网关时，实测空闲内存为 **6.6 MiB**；多协议转换、全客户端接入、可视化路由、长上下文压缩、原生插件与用量观测集于一个本地应用。

| 能力 | 一站式开箱体验 |
| --- | --- |
| **四协议本地互转** | OpenAI Responses、Chat Completions、Anthropic Messages 与 Gemini 之间互转请求与流式响应，完整保留思考内容、工具调用与图片；自动标注 Anthropic 缓存断点并稳定前缀缓存。 |
| **官方 Codex 无损共存 & 52 款 Agent** | 一键接入 **49 款 Coding Agent 与 CrommaCode**（断开自动恢复原配置），另支持 Cursor CLI、Copilot CLI、Devin 原生模型管理；Codex「官方账号模式」把自定义模型并入官方选择器，ChatGPT 登录、历史会话、语音与移动端远程任务照常可用。 |
| **13 预设与原生 CLI 桥接** | 内置 OpenAI、Claude Code、Google Antigravity、Gemini CLI、GitHub Copilot、Kiro、DeepSeek、OpenRouter、Amazon Bedrock 等 13 个预设，支持多账号独立凭据与模型后缀；接入 Claude Code 与 AGY 时自动维护完整会话上下文，分别经官方 `claude`（PTY／ConPTY 终端桥接）与 `agy --resume` 复用原生会话能力。 |
| **可视化路由与融合** | 融合、定时与具名故障转移路由对外暴露为 `auto/<名称>`，桌面端与 Web 面板支持流程图编辑，命令行使用 `codex-mixin route`：**故障转移**（报错或 30s 无输出顺切 1–4 备选并有序恢复主线）、**多模型融合**（按每轮对话在单模型作答、草稿评估和多模型评审间自适应切换）、**定时路由**（1–24 本地时段分流）。[模型路由 →](docs/model-routing.md) |
| **原生支持插件** | 纯 Rust 声明式热路径 + 按需 Node.js 双运行时，自由扩展供应商、流式脱敏与守护、健康观测、主动探测、Agent 接入与工具；自带 Coding Agent Skill，用自然语言就能辅助写插件和排障。[详见原生插件 →](#原生插件) |
| **长上下文与逐次用量** | 可选三级分层压缩，始终保留最近 10,000 tokens 原文，历史归档在本地 SQLite 供模型按需检索恢复；记录最近 100,000 次回复的 Token、费用、缓存命中、首字延迟与速度并按密钥分客户端统计，菜单栏／托盘直看额度。[上下文引擎 →](docs/context-engine.md) |
| **开箱即用，本地零遥测** | 内置模型测速与能力探测（`benchmark`）、多把 `sk-` 访问密钥与 [CORS 白名单](docs/cors.md)、Base64 备份恢复、`doctor` 一键诊断、桌面端 Ed25519 签名静默更新；默认仅监听 `127.0.0.1`，无任何统计、埋点或崩溃上报。 |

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

启动、热重载和刷新模型目录只读取元数据及已有探测结果，不会为了补全未知能力而发起推理。需要实测时，运行 `codex-mixin providers probe <id>` 或 `codex-mixin probe-web-search`；这些命令会直接请求上游，可能计费，不会计入普通网关请求的用量记录。自定义端点的联网搜索以明确的实测结果为准；检测失败不会抹掉先前的结论。可信供应商仍以目录声明为准。运行中的网关会自动读取结果，不必重启。

</details>

### Fusion 如何处理一轮对话

<p align="center">
  <a href="https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/#one-workflow-per-turn"><img src="https://blog.github.com/media/blog/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/diagram.png" width="760" alt="Copilot Fusion 流程图：每一轮在 Single、Cascade 和 Critique 三条路径中选择一条"></a><br>
  <sub>图 1 来自 GitHub 官方博客，展示的是 Copilot Fusion 的架构。点击图片可查看原文。</sub>
</p>

在 Mixin 中，客户端选中已配置的融合模型 `auto/<id>`（如 `auto/coding`）。每逢新一轮对话，网关根据任务难度、结果是否容易验证和配置的档位，在本地选路，不额外调用模型：

- **Single**：一个模型直接作答。
- **Cascade**：快速模型起草，只读裁判给完整草稿评分。达标就返回草稿；不达标或草稿被截断，就交给主模型修订。
- **Critique**：主模型起草，评审模型并行检查，只提意见不改稿。评审通过可直接返回原稿；有修改意见时，由起草的主模型修订。

后续轮次优先沿用主模型，尽量复用对话前缀缓存；工具结果优先交回发起调用的模型，不重新选路。配置示例见[模型路由](docs/model-routing.md)。

---

## 快速安装

### 一键下载桌面端（推荐）

点击对应平台与架构图标即可直接下载最新安装包（`v1.0.5`，完整文件与校验和见 [Releases](https://github.com/Edward-lyz/codex-mixin/releases/latest)）：

<table>
  <tr>
    <th align="center" width="33%">macOS</th>
    <th align="center" width="33%">Windows</th>
    <th align="center" width="34%">Linux（桌面版）</th>
  </tr>
  <tr>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-aarch64-apple-darwin.dmg"><img alt="下载 macOS Apple Silicon (ARM64)" src="https://img.shields.io/badge/macOS-ARM64-111111?style=for-the-badge&logo=apple&logoColor=white"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-x86_64-apple-darwin.dmg"><img alt="下载 macOS Intel (x64)" src="https://img.shields.io/badge/macOS-x64-555555?style=for-the-badge&logo=apple&logoColor=white"></a><br><br>
      <sub>Apple Silicon / Intel 安装镜像（<code>.dmg</code>）</sub>
    </td>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-x86_64-setup.exe"><img alt="下载 Windows x64" src="https://img.shields.io/badge/Windows-x64-0078D4?style=for-the-badge&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0id2hpdGUiPjxwYXRoIGQ9Ik0wIDBoMTEuMzc3djExLjM3Mkgwem0xMi42MjMgMEgyNHYxMS4zNzJIMTIuNjIzek0wIDEyLjYyM2gxMS4zNzdWMjRIMHptMTIuNjIzIDBIMjRWMjRIMTIuNjIzIi8%2BPC9zdmc%2B"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-aarch64-setup.exe"><img alt="下载 Windows ARM64" src="https://img.shields.io/badge/Windows-ARM64-005A9E?style=for-the-badge&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0id2hpdGUiPjxwYXRoIGQ9Ik0wIDBoMTEuMzc3djExLjM3Mkgwem0xMi42MjMgMEgyNHYxMS4zNzJIMTIuNjIzek0wIDEyLjYyM2gxMS4zNzdWMjRIMHptMTIuNjIzIDBIMjRWMjRIMTIuNjIzIi8%2BPC9zdmc%2B"></a><br><br>
      <sub>安装包（<code>.exe</code>）· 便携版：<a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-x86_64.zip">x64</a> / <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-windows-aarch64.zip">ARM64</a></sub>
    </td>
    <td align="center">
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-app-1.0.5-x86_64-unknown-linux-gnu.tar.gz"><img alt="下载 Linux x64 桌面版" src="https://img.shields.io/badge/Linux-x64-E95420?style=for-the-badge&logo=linux&logoColor=white"></a><br><br>
      <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-app-1.0.5-aarch64-unknown-linux-gnu.tar.gz"><img alt="下载 Linux ARM64 桌面版" src="https://img.shields.io/badge/Linux-ARM64-C34113?style=for-the-badge&logo=linux&logoColor=white"></a><br><br>
      <sub>解压运行 <code>./install.sh</code> · DEB：<a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-x86_64-unknown-linux-musl.deb">x64</a> / <a href="https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-1.0.5-aarch64-unknown-linux-musl.deb">ARM64</a></sub>
    </td>
  </tr>
</table>

macOS 也可通过 Homebrew 安装桌面端：

```bash
brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin
brew install --cask edward-lyz/codex-mixin/codex-mixin
```

安装后打开控制台（菜单栏／系统托盘图标 → 打开控制台），三步即可使用：
1. 在 **服务商** 添加供应商并完成 API Key 或 OAuth 授权，勾选要启用的模型（也可在 **插件 → 发现** 安装扩展插件）；
2. 在 **Agent** 一键接入已安装的客户端（Codex 选择「官方账号模式」）；
3. 重启客户端或新建会话，在模型选择器中挑选模型即可（断开即恢复原配置）。

### 命令行与容器（Linux 服务器 / 无桌面环境）

```sh
curl -fsSL https://raw.githubusercontent.com/Edward-lyz/codex-mixin/main/scripts/install.sh | sh
codex-mixin provider add --preset deepseek --key sk-...   # 自动发现模型
codex-mixin connect codex --custom-only                   # 官方账号模式改用 --codex-oauth-proxy
codex-mixin service start
curl http://127.0.0.1:8317/v1/models                      # 返回模型列表即成功
```

- **Homebrew 独立 CLI**（macOS / Linux）：`brew tap edward-lyz/codex-mixin https://github.com/Edward-lyz/codex-mixin && brew install --formula edward-lyz/codex-mixin/codex-mixin`；远程管理可运行 `codex-mixin panel` 打开 Web 面板。
- **Docker**：`docker run -d --name codex-mixin -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v codex-mixin:/data ghcr.io/edward-lyz/codex-mixin`（面板地址和 Token 通过 `docker logs codex-mixin` 查看）。

<details>
<summary>端口、远程访问与访问密钥</summary>

网关默认监听 `127.0.0.1:8317`，Web 面板监听所有网卡 `8318` 端口并要求启动时生成的 Token（端口冲突时自动回退至 `8000–9000`）。

需要跨设备访问网关时，使用 `codex-mixin service start --bind 0.0.0.0:PORT` 启动；首次非本机监听会自动生成 `sk-` 密钥。本机与局域网私网请求无需密钥，其他来源需通过 `Authorization: Bearer <key>` 或 `x-api-key` 认证，可用 `codex-mixin config keys` 或控制面板「访问密钥」页管理。详见 [安装指南](https://github.com/Edward-lyz/codex-mixin/wiki/Installation) 与 [数据与安全](https://github.com/Edward-lyz/codex-mixin/wiki/Data-and-Security)。

</details>

---

## 原生插件

无需等待宿主发版，通过原生插件即可扩展新服务商、流式脱敏与内容守护、模型健康观测、主动指纹探测、自定义 Agent 接入或专属工具。声明式插件在 Rust 进程内直接运行（零子进程、零开销）；Node.js 插件优先复用本机 Node 18+，缺失时首次按需下载经 SHA-256 校验的 Node.js LTS 并空闲回收，安装时按最小权限显式授权。

### 各层能力如何被插件复用

```mermaid
flowchart LR
    P["原生插件 (声明式 / Node.js)"] --> H

    subgraph H["Codex Mixin 分层能力面"]
        L5["L5 桌面与 Web 界面"] --> C5["零前端代码：返回 7 种语义卡片自动渲染页面、表单与额度墙"]
        L4["L4 命令行层"] --> C4["自动融入 plugin 命令与 provider / agent / quota 主命令"]
        L3["L3 应用编排层"] --> C3["模型同步、额度拉取、预算受控探测、浏览器登录与自动续期"]
        L2["L2 网关运行层"] --> C2["Rust 接管 HTTP/SSE 转发与四协议转换；健康观测直接联动故障转移"]
        L1["L1 基础设施层"] --> C1["按插件隔离加密凭据库、包校验、Agent 多格式配置写入与一键回滚"]
        L0["L0 核心规则层"] --> C0["权限校验与纯 Rust 声明式脱敏（不破缓存）、参数覆盖、流过滤"]
    end
```

- **官方插件市场**：在控制台 **插件 → 发现** 或 `codex-mixin plugin install <ID>` 一键安装。[codex-mixin-plugins](https://github.com/Edward-lyz/codex-mixin-plugins) 已提供 4 款插件：`workbuddy-proxy`（WorkBuddy 国内／国际版服务商）、`model-fingerprint`（ModelTrace v6 主动指纹探测）、`stream-redaction`（纯 Rust 可逆流式脱敏）、`model-health-observer`（纯 Rust 延迟／报错观测与故障转移联动）。
- **自带 Skill 简化开发**：安装包随附 [`mixin-plugin-development`](skills/mixin-plugin-development/SKILL.md)（含可运行模板与契约速查）和 [`mixin-troubleshooting`](skills/mixin-troubleshooting/SKILL.md)。把 Skill 交给 Codex、Claude Code 等 Coding Agent，用自然语言描述想要接入的服务商、Agent 或流式规则，Agent 会自动核对本机宿主能力、生成插件并在隔离环境中跑通校验与测试。更多细节见 [插件契约说明](docs/plugin-api.md) 与 [本地开发指南](docs/extension.md#在本地开发和安装原生插件)。

<details>
<summary>查看内置 Skill 存放路径与本地校验命令</summary>

将技能目录复制到 Agent 的技能目录，或直接把 `SKILL.md` 路径交给 Agent：
- **macOS App**：`Codex Mixin.app/Contents/Resources/skills/`
- **Windows / Linux 桌面包与独立 CLI 压缩包**：解压目录下的 `skills/`
- **Debian 包与 Docker 镜像**：`/usr/share/codex-mixin/skills/`
- **Homebrew Formula**：`pkgshare/skills/`

本地开发三步验证：

```sh
codex-mixin plugin validate ./my-plugin --json                              # 静态校验清单，不执行代码
codex-mixin plugin install ./my-plugin --grant ui.view@1 --grant ui.action@1 # 显式授权安装
codex-mixin plugin status --json                                            # 查看生效能力与状态
```

</details>

---

## 界面预览

macOS、Windows 与 Linux 共用原生 GPUI 控制台。点击图片查看大图，或在[官网逐页浏览](https://mixin.edwardlyz.top/#tour)。

<table>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Models.png"><img src="docs/assets/APP-Console-Models.png" alt="服务商页的模型列表、勾选状态、上下文窗口与测速入口"></a><br>
      <sub><b>服务商</b> · 模型选择、上下文窗口、能力探测与一键测速</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Agents.png"><img src="docs/assets/APP-Console-Agents.png" alt="Agent 页的客户端版本检测与一键接入开关"></a><br>
      <sub><b>Agent</b> · 检测已安装的助手，分别指定 Codex 审查和会话命名模型</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Usage.png"><img src="docs/assets/APP-Console-Usage.png" alt="用量页的请求、缓存命中与错误趋势"></a><br>
      <sub><b>用量</b> · 分享屏幕时只看趋势，展开明细查看用量、费用和首字延迟</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Context.png"><img src="docs/assets/APP-Console-Context.png" alt="上下文引擎的压缩层级、触发阈值与最近消息保护设置"></a><br>
      <sub><b>上下文</b> · 调整三级压缩与最近消息保护，按需隐藏会话统计</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Plugins.png"><img src="docs/assets/APP-Console-Plugins.png" alt="插件发现页的模型探测、流式脱敏与健康监测插件"></a><br>
      <sub><b>插件</b> · 发现并安装模型探测、流式脱敏和服务商扩展</sub>
    </td>
    <td width="50%" align="center">
      <a href="docs/assets/APP-Console-Settings.png"><img src="docs/assets/APP-Console-Settings.png" alt="网关运行状态、配置备份和诊断入口"></a><br>
      <sub><b>设置</b> · 管理后台网关、迁移配置与运行诊断</sub>
    </td>
  </tr>
</table>

在 **用量 → 请求记录** 勾选「包含本地会话」，即可读取本机 Codex、Claude Code 和 Antigravity CLI（`agy`）的历史 Token 用量，按 Agent 筛选，不需要接入或启动网关。桌面默认读取最近 7 个 UTC 自然日，点击刷新读取新记录。CLI 示例：`codex-mixin --no-tui usage --turns --include-local --agent agy --json`，可用 `--days` 扩大范围。

这些日志按需只读；请求页标明「本地会话」，可确认重复时保留网关记录。不把本地用量写进网关账本、费用或订阅额度汇总。模型、耗时等以日志记录为准，缺失时显示空值。

---

## 供应商与 Agent

### 内置 13 个供应商预设与插件扩展

| 预设 | 供应商 | 上游协议 | 鉴权方式 |
| --- | --- | --- | --- |
| `openai` | OpenAI 官方 | OpenAI Responses | ChatGPT OAuth |
| `chatgpt-api` | ChatGPT API | OpenAI Responses | OpenAI OAuth |
| `claude-code` | Claude Code | Anthropic Messages | 复用本机登录，经内置 PTY／ConPTY 桥接官方 `claude`（或 `setup-token`） |
| `agy` | Google Antigravity 个人版 | Gemini | 个人 Google OAuth，经官方 `agy --resume` 恢复会话 |
| `gemini-cli` | Gemini CLI (Code Assist) | Gemini | Google OAuth |
| `copilot` | GitHub Copilot | OpenAI Chat Completions | GitHub Device Code OAuth |
| `kiro` | Kiro | Anthropic Messages | 复用本机 Kiro / `kiro-cli` 登录 |
| `opencode-go` | OpenCode Go | OpenAI Responses | API Key（自动附加会话亲和 Header） |
| `baidu-oneapi` | Baidu OneAPI | Anthropic Messages / OpenAI Responses | API Key 或托管 DUCX 登录 |
| `openrouter` | OpenRouter | OpenAI Chat Completions | API Key |
| `deepseek` | DeepSeek | OpenAI Responses | API Key |
| `aws-bedrock` | Amazon Bedrock (Mantle) | Anthropic Messages | Bedrock API Key 或 AWS SigV4 访问密钥 |
| `custom` | 任意兼容端点 | OpenAI Responses（默认，四协议可选） | 自定义 Header 与 Key |

- **多账号**：按名称新增独立账号（如 `codex-mixin --no-tui provider add --preset openai --display-name Work`）。ID 根据名称生成并自动去重，也可用 `--id` 指定；改名不改变已有 ID 或模型后缀。重新登录现有账号用 `provider reauthorize <id>`。
- **插件供应商**：通过 [原生插件](#原生插件) 扩展更多服务商，同步后的模型无缝参与路由、用量统计与所有已接入 Agent。

### 支持 52 款 Coding Agent 与 CrommaCode 编排客户端

其中 **49 款 Coding Agent 与 CrommaCode 编排客户端** 经网关使用自定义模型（断开时恢复托管字段并保留无关配置）；**Cursor CLI、Copilot CLI、Devin** 通过厂商账号管理原生模型。CrommaCode 是选择本地 Agent 的前端与编排客户端，Codex Mixin 在其中作为模型提供商出现。未内置的客户端也可通过原生插件扩展。各客户端前提与隔离细节见 [接入契约](docs/agent-integration-contracts.md)。

<details>
<summary>展开完整接入列表（52 款 Agent + CrommaCode）</summary>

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
      <sub>CrommaCode · 编排客户端</sub>
    </td>
    <td width="20%"></td>
    <td width="20%"></td>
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
- **插件与架构**：[插件契约](docs/plugin-api.md) · [扩展指南](docs/extension.md) · [官方插件市场](https://github.com/Edward-lyz/codex-mixin-plugins) · [架构边界](docs/architecture.md) · [插件开发 Skill](skills/mixin-plugin-development/SKILL.md) · [排障 Skill](skills/mixin-troubleshooting/SKILL.md)
- **特性与协议**：[模型路由](docs/model-routing.md) · [长上下文引擎](docs/context-engine.md) · [Agent 接入契约](docs/agent-integration-contracts.md) · [Google Antigravity](docs/antigravity.md) · [官方 GPT 的 ECH 直连](docs/ech-gpt.md) · [CORS 白名单](docs/cors.md) · [版本变更](RELEASE_NOTES.md)
- **许可证**：本项目以 [CC BY-NC 4.0](LICENSE) 授权（非商业使用，商业授权请联系作者），第三方声明见 [NOTICE](NOTICE)。
- **Links**：[Linux Do](https://linux.do/)
