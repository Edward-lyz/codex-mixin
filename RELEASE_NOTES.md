<!-- codex-mixin:zh-Hans:start -->
## v1.0.11

### 主要更新

- **桌面端新增「网关模型」**。可以跨服务商搜索名称和 ID，查看上下文窗口和模型能力，直接复制客户端需要的完整 ID。CLI 可用 `models` 查看已保存的选择，网关支持按 ID 查询 `GET /v1/models/{id}`。
- **自定义模型支持非流式 Responses**。省略 `stream` 或设为 `false` 即可取得单个 JSON 响应。Messages 客户端可通过 `/v1/messages/count_tokens` 在本地估算输入 Token。Gemini 客户端可以用 JSON Schema 请求结构化输出。
- **Codex 可按需加载 MCP 工具**。支持普通工具的 Messages 模型可通过网关桥接工具发现。命名主备和按时段路由仅在所有成员都支持原生或桥接发现时启用。升级后会自动校正托管目录，原有目录迁移接口的签名和行为保持不变。
- **桌面端和 Web 面板** 支持按名称、ID 或别名查找 Agent。在 Web 面板接入 Codex 前可选择「官方账号 + 自定义模型」或「仅自定义模型」。编辑路由时，去「模型与服务」勾选模型再回来，选项会刷新，未保存的草稿也会保留。
- **用量明细** 展示每次回复的缓存写入和预估费用依据。桌面端可筛选「未计价」记录。中转路由缺少报价时，Mixin 会尝试按上游实际返回的模型估价。桌面端和 Web 面板可查看缓存命中率的计算样本。
- **OpenCode Go** 可直接用已有 API Key 查询 5 小时、周和月的套餐余量及已知重置时间。已配置工作区 ID 和 Cookie 的用户继续使用网页账单。
- **网关失败日志** 会记录实际服务商、模型、错误类别和处理建议，并隐藏上游错误原文。即使备用模型接手成功，也能查到首选模型的失败原因。`doctor` 可分别检查上游 TLS 证书信任问题和生效的代理设置。

### 问题修复

- **Docker 空数据卷首次启动** 时，登录 Web 面板即可添加第一个服务商。保存有效配置后，容器会自动重试启动网关。修复了此前面板返回 502、无法完成配置的问题（#358、#359）。
- **上下文引擎** 在网关重启、变更指令或重复提问后仍能接续上一轮回答。找不到 `previous_response_id` 且只有增量输入时，普通请求和上下文压缩都会保留原归档并返回 HTTP 400。请从最初的提问开始重发完整历史。
- **流式响应** 遇到断流、上游报错或上下文耗尽时，会明确标记失败或截断。跨协议转发会保留本轮允许调用的函数，并将并行工具结果排在截图和缩放提示之前。显式选择 `original` 时保留原图。
- **Claude Code** 接入和断开时遵循 `CLAUDE_CONFIG_DIR`，个人与工作配置可分开管理。修复 DeepSeek Harness 压缩上下文时部分推理模型返回 400 的问题。
- **Fusion 和按时段路由** 支持扁平模型 ID。联网搜索能力随实际选中的服务商和模型切换。Fusion 同一模型在冷却期间收到的并发失败会共用原定恢复时间。
- 修复 **用量统计** 中服务商筛选失效、Codex 本地与网关记录重复及 Gemini 思考 Token 漏计的问题。改善 New API 套餐、Sub2API 钱包、Claude 和 AGY 额度的识别，区分余额、消费和未知读数。
- **配置备份** 在导出前会按导入限制检查文件，避免覆盖上一份可用备份。修复并发启动产生多个网关，以及其他服务占用旧端口后仍显示网关可用的问题。
- **插件市场** 遇到 GitHub Raw 连接故障、超时或 HTTP 408、5xx 时，会通过 GitHub API 重试一次，读取同一仓库、同一引用和路径的内容。升级下载失败时会提示来源和失败阶段，保留原安装和审批记录。同 ID 插件更换来源前需要确认。
- **Linux 通知依赖 `zbus`** 升级至 6.9.0，修复 [RUSTSEC-2026-0724](https://github.com/RustSec/advisory-db/blob/main/crates/zbus/RUSTSEC-2026-0724.md)。将已撤回的 `pin-project-lite` 0.2.17 更新至 0.2.19。

### 升级说明

- 查询最近 30 天的流量趋势请使用 `codex-mixin --no-tui usage --series --window 30d`。`--series` 与 `--days` 互斥，用量接口会明确提示不支持的筛选参数。

感谢 @Allen-Bayern 改进上游 TLS 证书诊断（#354），@BlackSmithM 改善插件市场下载兼容性（#255），@changdazhou 修复 DeepSeek Harness 上下文压缩问题（#258）。

## v1.0.10

### 主要更新

- **AGY 推理档位折叠与缓存增强**：将 AGY 目录中按推理档位拆分的模型折叠为基础模型，请求高档位时自动向下匹配可用档位；缓存预热优先复用常驻 CLI 会话以命中服务端 Prompt Cache；上游发生瞬时错误时等待 CLI 自身重试并保留会话与缓存；对话历史与工具调用结果均支持携带图片。
- **上下文归档自动控容**：活跃上下文归档默认限定在 500 MB 以内并自动回收，精简手动调优配置项。
- **Pi Roam 接入**：新增 Pi Roam 客户端发现与默认服务接入支持。
- **Fusion 审查提效**：Critique 审查前自动预取 `git status` 与 `git diff`，阻塞性结论需锚定实际源码或变更行；全票通过时直接采用初稿跳过多余合成轮次；模型发现刷新期间保留既有修复状态。

### 问题修复

- **Fusion V2 上下文压缩**：修复 Fusion 使用自定义最终模型时 V2 上下文压缩失败的问题，在展开归档前先校验压缩项，避免无效请求改写原会话归档（#254）。
- **AGY 稳定性与兼容性**：修复折叠模型传参、子代理消息与工具结果同轮到达导致重建会话、长位数工具调用 ID 截断、访问令牌提前刷新、模型 ID 被误脱敏及回放文本不一致等问题。
- **Gemini 工具缓存**：避免将 `tool_search` 结果混入缓存的工具列表。
- **用量统计**：修复 `strip_context_suffix` 处理非 ASCII 字符边界时可能触发 panic 的问题。

感谢 @jjacell 修复 Fusion V2 上下文压缩问题。

## v1.0.9

### 主要更新

- **AGY 作为模型提供商优化**：整体优化了 AGY 作为模型提供商时暴露出的风控因素。接入 Mixin 后，使用任意 Agent Harness 均不会暴露原本的指纹。
- **GPT 账号与 Codex App 联动**：在 Mixin 登录 GPT 后，Mixin 会与 Codex App 当前登录的账号联动，并在界面中标识该账号。在 Codex App 内切换账号时，Mixin 也会同步更新，修复切换后账号缺失的问题。
- **插件 API 1.1**：兼容 API 1.0，新增模型映射、故障切换、账号轮换、定时签到、MCP、搜索和插件页面等能力。新增能力按插件声明和授权启用。
- **Fusion 多步任务审查**：Cascade 和 Critique 在给出最终答复前，结合实际代码改动和命令输出进行审查；发现问题时，可继续调用工具修正。

### 问题修复

- **Kiro**：推理请求和能力探测现在都会携带客户端标识，修复推理请求因缺少该标识而被拒绝的问题。
- **WorkBuddy**：修复 Windows 上带版本号的 WorkBuddy 安装项无法被识别的问题。
- **Alma**：应用未运行时，连接提示会明确指引用户打开 Alma 后重试。

感谢 @zpan26 修复 Kiro 接入问题，感谢 @BlackSmithM 修复 Windows 下的 WorkBuddy 安装检测。

## v1.0.8

Windows 与 Linux 桌面端现默认使用 Zed 官方 GPUI 后端，修复 Windows 最小化或隐藏后界面卡死无响应的问题；同时支持在 CLI 与桌面端迁移 Mixin 加密数据目录。

### 特性新增

- **数据目录迁移**：支持通过 CLI 与桌面端将 Mixin 加密状态目录迁移到自定义位置，迁移期间使用写入锁保护并保留恢复副本，支持中断后恢复。
- **Grok Build 识别与集成**：区分 Grok Build CLI、Cursor 与 Private Inference，加固发现流程并统一桌面端产品图标。

### BUG 修复

- **修复 Windows 桌面端 UI 卡死**：Windows 与 Linux 桌面端默认切回 Zed 官方稳定版 GPUI 后端（`gpui 0.3.0`），规避 `gpui-fast-windows 0.1.23` 在窗口隐藏、最小化或遮蔽后丢失 VSync 唤醒导致点击与刷新无响应的问题；macOS 保持 `gpui-fast` 后端以保留 AccessKit KVO 关窗修复，同时保留 `--features gpui-fast` 编译选项。
- **修复 Agent 断开阻塞**：修复目标客户端配置已删除（如卸载 VS Code）或 FreeHand 切换模型后无法断开连接的问题，并细化恢复策略以保留用户自行修改的字段。
- **路由与故障转移**：修复缺失模型槽位未走既有故障转移策略的问题，并保留编码后的故障转移路由与显式官方回退绑定。

## v1.0.7

插件现在可以按授权接入请求处理、用量报表和独立页面。通过 Gemini 或 Antigravity 处理工具结果时，图片也能随工具响应传给模型。

### 特性新增

- **插件 API 1.1**：插件可声明它需要的能力，例如观察流式响应、生成报表或在控制台提供独立页面。改写请求仍需显式授权。现有 API 1.0 保留为兼容基线。详见[插件 API](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-api.md)和[扩展能力指南](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-extensions.md)。
- **插件安装与授权**：安装时按实际安装版本或宿主协商出的候选版本展示。插件所需的服务商和固定周期任务访问范围在确认时列出，身份验证和凭据等额外权限仍可按需授权。
- **新版官网演示**：[官网](https://mixin.edwardlyz.top/)补充了中英文交互演示，可以先体验模型配置、Agent 接入和路由等操作。

### BUG 修复

- 修复 Gemini / Antigravity 请求里工具返回的内嵌图片丢失，并补齐工具结果的引用和显示名称处理。（[#236](https://github.com/Edward-lyz/codex-mixin/pull/236)）
- 修复启用强制请求策略后，Codex 新会话可能无法生成短标题的问题。上游签发的推理密文可随标题生成请求传递，其余无法检查的载荷仍受原策略约束。

### 升级说明

- 旧版模型指纹插件的历史记录只在宿主能核实安装来源一致时自动迁移。无法核实来源时，旧记录保留在原处，新面板不会自动导入。

### 致谢

- 感谢报告 Gemini / Antigravity 工具结果问题并帮助验证的用户。

## v1.0.6

现在可以直接在 Mixin 里看 Codex、Claude Code 和 Antigravity CLI 的历史用量，不用提前接入网关。也可以固定一个额度展示到菜单栏图标旁直接展示。这次还修复了模型长时间思考或输出时，一到 10 分钟就断流的问题。

### 特性新增

- **本地会话用量**：在「用量 → 请求记录」里勾选「包含本地会话」，就可以分 Agent 看最近 7 天各自用了多少 Token。和网关记录能对上的只展示一条，本地记录不计入网关费用和订阅额度。
- **固定展示额度**：选一个想看的额度，在卡片上点「在菜单栏或托盘显示」，不用打开控制台就能看到还剩多少。重启 Mixin 后也不用重新选。
- **自定义 GPT 模型支持 Persistent**：上游模型 ID 和官方目录里支持 Persistent 的型号完全一致时，带服务商后缀的模型也可以直接选 Persistent，单轮时间预算跟官方一致。不用再把对应的官方模型一起勾上。（[#230](https://github.com/Edward-lyz/codex-mixin/pull/230)）

### 体验优化

- **请求记录**：现在滚动列表时只渲染屏幕上能看到的几行。macOS 上用 200 条请求记录实测，单次重绘耗时中位数从 6.63 ms 降到了 0.58 ms。Web 面板和 CLI 查用量时也减少了重复计算和内存占用。（[#225](https://github.com/Edward-lyz/codex-mixin/pull/225)）
- **macOS 控制台**：关掉控制台后，10 秒内再打开可以直接复用刚才的窗口，不用重新创建。10 秒内没再打开就自动释放窗口资源。（[#234](https://github.com/Edward-lyz/codex-mixin/pull/234)）
- **模型融合**：Fusion 现在会看工具执行结果再决定要不要审查。比如只是读个文件，可以跳过审查；如果同一轮里改完代码跑测试报错了，就会优先审查这次改动。
- **模型输出上限**：服务商没提供输出上限，模型目录里也查不到对应配置时，Mixin 会参考其他服务商给同一个模型配的上限，优先用其中最常见的值。（[#232](https://github.com/Edward-lyz/codex-mixin/pull/232)）
- **新版官网**：补了两篇图文教程，[Codex Desktop 怎么接自定义模型](https://mixin.edwardlyz.top/guides/codex-desktop-custom-models/)、[Claude Code 怎么接 OpenAI 兼容 API](https://mixin.edwardlyz.top/guides/claude-code-openai-api/)。

### BUG 修复

- 修复自定义 HTTP Responses 接口还在持续返回数据，网关一到 600 秒就断流的问题。现在收到结束事件就直接结束请求，不用再等上游断开连接。（[#226](https://github.com/Edward-lyz/codex-mixin/issues/226)、[#227](https://github.com/Edward-lyz/codex-mixin/pull/227)、[#228](https://github.com/Edward-lyz/codex-mixin/pull/228)）
- 修复改了默认服务商后 Codex 加载配置报错的问题。迁移旧版配置时会保留自己填的设置，和内置的 `openai` 配置有冲突会直接提示，不会覆盖。（[#231](https://github.com/Edward-lyz/codex-mixin/issues/231)、[#233](https://github.com/Edward-lyz/codex-mixin/pull/233)）
- 修复并行调用多个工具时，图片或文档夹在两条工具结果中间导致 Anthropic 报错的问题。现在会先把工具结果放在一起，再放图片和文档。（[#224](https://github.com/Edward-lyz/codex-mixin/issues/224)、[#223](https://github.com/Edward-lyz/codex-mixin/pull/223)）
- 修复 Responses 流式返回的工具调用在下一轮丢失的问题。现在只要流里返回过这次工具调用，即使结束事件里没再带上，下一轮也能接着用。

### 致谢

- 感谢 @henrymeihao 为自定义 GPT 模型补齐 Persistent 档位和时间预算，@LucasandElliot 报告并修复 Anthropic 并行工具结果顺序问题。
- 感谢 @JaviS-Rei 定位 600 秒断流问题，@NJCR0051 反馈 Codex 默认服务商配置冲突，@longhun12346 提供 MiniMax-M4 输出预算超限的复现信息。

## v1.0.5

刷新模型目录不再打断新连接，也不会在后台发起能力测试。新版还带来按轮选择策略的 Fusion 路由，以及重新设计的路由和插件页面。

### 特性新增

- **模型融合：采用 GitHub Copilot 最新公开的 Fusion 编排思路。** Mixin 按每轮任务选择策略：简单请求由单模型直接处理；需要时先让快模型起草，再决定是否升级，或由主模型起草、其他模型审查。可按路由选择标准、高、最高三档，不用在同一个会话里手动切模型。[GitHub 原博客：Copilot Fusion](https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/) · [Mixin 实现 #212](https://github.com/Edward-lyz/codex-mixin/pull/212)
- **新版路由和插件页面**：桌面端与 Web 面板统一浅色、深色主题；Fusion、故障转移和定时路由可视化，插件管理入口也重新整理。（[#215](https://github.com/Edward-lyz/codex-mixin/pull/215)）
- **更多自定义模型可按需发现 MCP 工具**：支持普通函数但不支持原生工具搜索的兼容路由，可由网关转换请求，仍由 Codex 客户端发现和执行工具。（[#214](https://github.com/Edward-lyz/codex-mixin/pull/214)）

### 体验优化

- **刷新目录不消耗推理额度**：启动、刷新目录和勾选模型只读元数据及已有结果。需要实测时仍可手动发起，界面会提示可能计费。（[#214](https://github.com/Edward-lyz/codex-mixin/pull/214)）
- **关窗仍能回收内存**：macOS 继续在关闭菜单面板和控制台时释放窗口资源，不用把窗口常驻来规避崩溃。（[#218](https://github.com/Edward-lyz/codex-mixin/pull/218)）

### BUG 修复

- 修复热重载期间新请求被拒绝的问题。监听地址不变时，旧流继续返回，新请求立即使用已验证的新配置；无效配置不会替换正在运行的版本。（[#219](https://github.com/Edward-lyz/codex-mixin/pull/219)）
- 升级 macOS 桌面依赖，修复关窗后菜单栏进程可能退出的问题。后台网关仍独立运行。（[#213](https://github.com/Edward-lyz/codex-mixin/issues/213)、[#218](https://github.com/Edward-lyz/codex-mixin/pull/218)）
- 修复上游 WebSocket 无法通过带认证的 HTTPS 代理连接的问题；已支持通过加密代理隧道连接。（[#216](https://github.com/Edward-lyz/codex-mixin/issues/216)、[#217](https://github.com/Edward-lyz/codex-mixin/pull/217)）

### 致谢

- 感谢 @erhuosy-jpg 提供 macOS 菜单栏崩溃栈和复现记录，@Primer-Fan 修复带认证的 HTTPS 代理接入。也感谢帮忙提供日志和验证长流断连的用户。

## v1.0.4

这是 Mixin 的首个稳定插件 API 版本。服务商和 Agent 接入现在可以通过插件分发，无需随宿主一起发版。

### 特性新增

- **原生插件与市场**：插件 API 1.0 在安装时核对能力和授权；旧实验插件仍可使用，升级不会自动扩大授权。可在桌面端、Web 面板或 CLI 管理插件。
- **多账号与新客户端**：OpenAI 和 Claude Code 可分别添加具名账号，通过模型后缀选择，默认登录保持不变。新增 FreeHand 和 CrommaCode 接入。
- **安装包附带两套 Agent 技能**：`mixin-troubleshooting` 帮助沿请求链排障，`mixin-plugin-development` 带有可运行的插件示例。可把对应目录复制给 Agent，或直接指定其中的 `SKILL.md`；它们不会自动启用。

### 体验优化

- **减少闲置内存占用**：模型目录解析少做中间拷贝，为预热请求和多类缓存设置上限；插件子进程空闲后回收，macOS 关闭控制台或面板时会释放窗口资源。
- **网关少做重复工作**：用量记录分批写入 SQLite，流式响应按增量解析 SSE，Web 面板并行读取状态、服务商和用量。
- **回退后有序恢复**：主线路临时失败、备用线路确实完成响应后，同一路由才短暂优先备用。窗口到期后用真实请求重试主线，并发请求不必一起探测（#201）。

### BUG 修复

- 修复 AGY 通过 Gemini 接口调用官方 GPT 时，系统指令引发 HTTP 400 的问题（#195）；修复 Codex Desktop 压缩会话后下一轮无法续接的问题（#171、#179）。
- 修复 OpenCode 2 加载托管上报插件导致会话无法启动（#189），以及 OpenAI Chat 流式用量漏记缓存命中 token 的问题（#199）。
- WorkBuddy 同时配置静态密钥和浏览器登录时，使用静态密钥的请求不再被另一凭据续期失败拦住；选用浏览器凭据时仍按需续期。此项需搭配支持该能力的插件版本（#208）。

### 升级说明

- 旧 Pi 插件桥接已移除，Pi 客户端仍可用 `connect pi` 接入。迁移到配置 v4 会停用引用已移除服务商的路由；首次写入前在配置旁保留 `*.v4-migration.backup`。若退回旧版，请恢复该备份。

### 致谢

- 感谢 @co0l1ce 修复 Gemini 系统指令转发（#195），@Allen-Bayern 修复 OpenCode 2 插件加载（#189），@qcy615 修复 ECH 回退后 WebSocket 不走代理的问题（#181）。
- 感谢 @BlackSmithM 接入 CrommaCode 并修复 DUCX 安装链接（#172、#173），@JaviS-Rei 提出 FreeHand 接入需求（#190），@xujianle 报告 Windows Codex Desktop 压缩后的续接问题（#171）。也感谢提供复现、日志和升级反馈的用户。

## v1.0.3

AGY 请求现在运行在 Antigravity CLI 自带的系统提示词上，转换到 Anthropic 的请求会自动带上缓存断点；同时修复官方模型与 Claude 桌面版截图场景的 400 错误。

### 特性新增

- **AGY 使用 CLI 原生系统提示词**。发给 AGY Provider 的请求会移除客户端的系统提示词，改用打包的 Antigravity CLI 提示词（身份、准则与沟通风格），Mixin 自身的上下文指令通过内部旁路保留，线上提示词不再随客户端框架变化。
- **Anthropic 缓存断点**。经网关转换到 Anthropic 的请求会自动标注 prompt cache 断点（最后一个客户端工具、最后一个系统块与最新消息块，最多 3 个）；客户端已自带断点时保持原样。

### 体验优化

- **前缀缓存更稳**。每轮注入的上下文状态改为追加在用户消息区，系统块逐轮保持一致；Gemini 转换只把开头连续的一段系统消息放进系统块，中途追加的开发者消息降级为用户消息。多轮长会话的上游缓存复用率明显提高。

### BUG 修复

- 修复官方模型（如 `gpt-6.2-sol`）报 `Unsupported parameter: __mixin_internal_instructions` 的问题：官方路径转发前会清理网关内部字段。
- 修复 Claude 桌面版等严格校验的上游拒绝工具结果内嵌图片并返回 `Extra inputs are not permitted` 的问题：工具结果中的图片与文档改为放在同一条用户消息的相邻块中。

## v1.0.2

Codex Mixin 现通过官方 CLI 会话恢复与终端桥接转发个人 Antigravity 与 Claude Code 请求，支持 Pi 运行时及下载源管理，并恢复桌面端自动更新。

### 特性新增

- **Antigravity 个人账号会话恢复**。个人 OAuth 文本请求改为将消息历史、系统指令与工具调用写入临时会话库，再通过官方 `agy --resume` 恢复执行并流式回传；图片、独立联网搜索及显式参数等场景继续走 Gemini HTTP 路径。
- **Pi 运行时升级与下载源配置**。桌面端与 CLI（`codex-mixin plugin upgrade-runtime`、`codex-mixin plugin registry`）支持读取已安装 Pi 版本、检查可用更新、手动或自动升级运行时，并切换 npm 下载源。

### 体验优化

- **桌面端静默自动更新**。后台检测到新版本后自动下载，并在主窗口隐藏且无未保存草稿、网关空闲满 30 分钟时自动重启完成更新。
- **Claude Code 会话桥接**。优化工具桥接与历史会话恢复流程，客户端工具调用往返更稳定。
- **配置兼容迁移与文档精简**。移除已下线的 `agy-business` 预设，加载包含该预设的旧配置时自动跳过并停用关联路由；精简中英文 README，突出官方 CLI 会话桥接与 Pi 插件扩展亮点。

### BUG 修复

- 修复 Homebrew Cask 在 macOS 上因版本限制与独立 CLI 冲突导致无法安装桌面端的问题。
- 修复 Pi 插件状态读取编译期常量而非实际已安装 Pi 版本的问题。

## v1.0.1

Codex Mixin 现可为 Antigravity 桌面应用提供第三方模型，并新增 Pi 插件支持和桌面用量图表。

### 特性新增

- **Antigravity 桌面应用**。在「Agent」中连接 Antigravity，重启应用后即可从模型选择器使用 Mixin 网关的模型和路由。模型目录会提供上下文窗口和最大输出 Token 数。
- **Pi 插件**。桌面控制台和 Web 面板支持搜索、安装和管理 Pi 插件，也可以通过 CLI 操作。插件在独立的 Pi 环境中运行。登录插件提供的服务商账号并同步模型后，即可在网关中使用这些模型。
- **用量图表和额度卡片**。用量页可在同一时间范围内切换查看流量和 Token 用量。额度卡片同时显示剩余额度和距离重置的时间，方便判断当前消耗速度。

### 体验优化

- Pi 插件提供的模型现在会记录 Token 和费用。桌面端可在插件详情中运行命令、填写参数并查看结果。
- 改进 Gemini 模型的工具兼容性，支持可空参数和按需查找工具。请求超过 128 个函数声明时，网关会明确提示。

### BUG 修复

- 修复 Gemini CLI 粘贴图片时网关返回 HTTP 400 的问题。图片可以随工具结果转发给上游（#167）。
- 修复 Antigravity CLI 回放带签名的工具结果时，网关拒绝请求的问题。
- 修复部分 Linux 发布包在已有用量数据库时启动崩溃的问题。打包前会用已有数据库验证网关能否正常启动。
- 修复 Antigravity CLI 重装后，原有启动脚本只剩空的接入配置区块时无法断开接入的问题。
- 修复桌面端 Pi 插件详情无法滚动的问题。额度条统一显示剩余百分比。

### 致谢

- @ZonzeeLi：反馈 Gemini CLI 粘贴图片报错并提供复现（#167）。
- @sunstrikes：修复 Antigravity CLI 带签名的工具结果回放。
- @kevincheng2：排查 Linux 网关启动崩溃并补充发布检查。
- @Zachary-wW：修复 Antigravity CLI 重装后的断开接入问题。

## v1.0.0

Codex Mixin 迎来首个正式版本。macOS、Windows 和 Linux 现在共用一套桌面控制台，可以管理模型、路由、网关和 Agent 接入。

### 特性新增

- **统一桌面控制台**。新版桌面用 GPUI 重写。侧边栏集中显示模型与服务、Agent 接入、用量、上下文和路由。用量页可跟踪请求和工具调用，路由页可查看请求转发路径。
- **Windows ARM64 和 Linux 桌面版**。Windows ARM64 提供安装包和便携 ZIP，Linux 提供 x86_64 与 ARM64 桌面包，解压后运行 `./install.sh` 即可添加到应用启动器。Linux 命令行版和 Web 面板继续可用。
- **桌面应用更新**。新版桌面定期检查更新。确认下载和重启后，应用校验 Ed25519 签名并应用更新。

### 体验优化

- 服务商在后台发现新模型或检测到模型下架后，打开的「模型与服务」页面会自动同步，并通过系统通知显示变化。
- 菜单栏和托盘面板直接显示服务商额度。模型列表可编辑上下文窗口，模型选择和 Agent 升级会显示更明确的状态。
- 官方账号的流式请求可复用上游 Responses WebSocket 连接。

### BUG 修复

- 修复 macOS 登录和重新打开桌面应用时，已配置的网关可能没有启动的问题。
- 改进 Windows 从旧版升级时的网关恢复和登录启动迁移。旧的计划任务受权限保护时，可选择在当前会话启动网关。
- 修复官方账号 WebSocket 续接时丢失协作工具的问题，以及部分 Codex Desktop 分叉会话无法恢复压缩上下文的问题。

### 从 0.8.x 升级

- macOS 可使用旧版应用内更新，也可下载对应架构的 DMG。Windows 请下载对应架构的安装包，或解压新版便携 ZIP 后运行 `Codex Mixin.exe`。新版会继续使用现有服务商和路由配置。

### 致谢

- 感谢 @LianshengLi 修复官方 OAuth WebSocket 续接时丢失协作工具的问题。

## v0.8.7

### 体验优化

- **Codex 默认模型随目录更新**：接入时保留用户指定的模型或仍可用的现有模型。需要为官方账号选择新默认模型时，优先使用官方目录中首个可见模型（#144）。
- **客户端兼容性改进**：Antigravity 个人与企业账号请求使用本机 CLI 版本；Claude Desktop 按模型系列和版本显示对应的推理强度选项，支持 Claude Fable（#144）。

### BUG 修复

- 修复 Codex 多代理会话重放已保存的明文协作调用时，网关误报 `collaboration compatibility namespace is already in use`（HTTP 400）的问题。升级后，受此问题影响的旧会话可以直接继续，无需新建会话或清理历史（#148）。
- 修复上游下架模型后，引用该模型的路由阻断整个服务商模型列表刷新的问题。现在刷新会正常完成，只停用受影响的路由，并在 CLI 中列出缺失模型；恢复或替换模型后可重新启用（#143、#145）。
- 修复 Windows 上 DUCX 会话目录较大时，查询服务商列表或网关状态可能超时的问题。配置读写不再重写共享目录权限，以保留 DUCX 沙箱账号原有的权限；写入时仍保护配置文件和锁文件（#149）。
- 修复 macOS 在网关监听 IPv6 时复制的连接地址不可用，以及 ZCode 接入时未保留模型配置的最大输出 token 数的问题（#144）。

### 致谢

- @Veltharis-x：提供旧协作会话返回 400 的复现和初版修复（#147）。
- @kevincheng2：反馈并修复模型下架阻断目录刷新的问题（#143、#145）。
- @rentuturentutu：排查并修复 Windows 服务商查询超时的问题（#149）。

## v0.8.6

### 特性新增

- **多个 OAuth 账号**：同一服务商可配置多个独立账号，以账号 ID 区分；各账号分别维护凭据、模型标识和用量。

### 体验优化

- **补全官方模型目录**：合并订阅账号目录与 Codex 公共模型模板；模板已收录、账号接口暂未返回的模型也会显示。同名模型的上下文信息优先使用账号返回值。模型目录请求自动读取本机 Codex CLI 版本，不再依赖写死的客户端版本或 GitHub Releases 查询。

### BUG 修复

- 修复跨服务商多代理协作中，官方协作消息未在生成前转换而导致格式错误的问题。
- 修复上下文回放遇到分叉时可能丢失已有摘要的问题。
- 修复 DUCX 会话头重复生成、缓存未共享和失败刷新后退避不足的问题。
- 停止 DUCX carrier 的 app-server 同步精选插件。

## v0.8.5

### 体验优化

- **Windows 支持手动添加模型**：在服务商模型列表中输入模型 ID，即可添加并选中列表中未发现的模型（#136）。

### BUG 修复

- 修复 Codex 多代理协作时，混用不同服务商可能因协作消息被错误标记为加密内容，报错 `Encrypted function output content could not be decrypted or decoded` 的问题。例如主代理使用转发的 OpenAI 模型、子代理使用非 OpenAI 模型时，消息现在可以正常传递。已经保存在旧会话中的异常消息不会自动修复（#135）。

### 致谢

- @JaviS-Rei：贡献跨服务商多代理协作消息的修复（#135）。

## v0.8.4

### 体验优化

- **用量按客户端区分**：用量明细新增「客户端」列和筛选，每条回复记录发起请求的访问密钥名称，可以按密钥查看各自的用量。
- **Windows 控制台界面统一**：控制台排版、深色模式与模型表格宽度自适应做了统一调整，模型路由流程图与 macOS 保持一致，模型测速会显示实时进度。
- **Docker 镜像更稳**：镜像内置 tini，不再需要 `--init` 或 `init: true`。

### BUG 修复

- 修复外部 API 调用（`/v1/chat/completions`、`/v1/responses`、`/v1/messages`）没有带会话头时，用量页不统计、上下文页没有记录的问题。现在网关按首条用户消息并结合调用方密钥推导会话，不同密钥互不混用；无法推导会话的请求归在「API」会话下计数。开启上下文引擎后，这类调用也会参与上下文管理（#131）。
- 修复原生 Anthropic Messages 上游的直连请求不记录用量和失败的问题，包括 413 压缩图片重试后的失败（#131）。
- 修复 Docker 在全新数据卷上首次启动时，因尚未配置服务商而直接退出的问题（`provider configuration is missing`）。现在面板会保持运行，在面板里添加第一个服务商后，网关自动在 8317 端口启动（#132）。
- 修复 Codex 回放历史时因元数据差异导致已有摘要丢失的问题。
- 修复 Windows 开机和升级后网关没有恢复运行的问题。

## v0.8.3

### 体验优化

- **Windows 性能大幅优化**：网关状态、服务商列表、额度刷新与启停减少本地等待，托盘与控制台同步受益。Windows CI 实测，运行状态查询由约 1.1 秒降至 25 毫秒，网关启停由数秒缩短至约 0.4 秒。

### BUG 修复

- 修复 macOS 点击「检查更新」无反应的问题。后台检查或下载期间会明确提示当前状态；已下载、等待安装的更新可直接显示安装提示。
- 修复 Windows 网关已经启动后，调用方仍因输出管道未结束而持续等待的问题。

## v0.8.2

### 体验优化

- **移除「手动触发上报」入口**：macOS 菜单栏、Windows 设置页与 Web 面板不再提供手动上报按钮，用量上报继续自动进行；命令行保留 `report-replay` 供排查使用。
- **macOS「高级」菜单去掉重复的「模型路由」**：模型路由统一从控制台的「模型路由」页进入。

### BUG 修复

- 修复通过 Codex 使用 Claude Code 订阅模型时，模型把工具调用以 `<invoke name="functions.exec">` 文本原样输出、无法真正执行命令的问题。Claude CLI 以安全模式启动时会忽略 MCP 配置，导致工具从未注册给模型；现在不再启用安全模式，隔离仍由严格 MCP 配置与空设置源保证。
- 修复从第三方 Provider 路由切换到官方路由后整轮返回 400 的问题。Provider 路由为自由格式工具调用生成 `fc_` 前缀的 id，而官方接口要求 `ctc_` 前缀；现在新生成的调用直接使用 `ctc_`，历史中已有的 `fc_` 在发往官方时自动改写（#128）。

### 致谢

- @zzknwafu：反馈切到官方路由模型后 custom_tool_call id 前缀导致整轮 400 的问题（#128）。

## v0.8.1

### BUG 修复

- 修复在后台进程组（如远程拉起）中启动控制面板后，面板与其子进程被系统暂停、端口无响应的问题。读取 Claude 登录令牌的 shell 现在独占进程组，不再连带冻结面板。

## v0.8.0

### 特性新增

- **模型路由**：新增 `auto/<名称>` 路由入口，所有客户端共用同一份模型列表。支持三种路由：故障转移（按顺序切换备用模型）、模型融合与按时间段路由。macOS、Windows 与 Web 面板都可以直接在流程图上编辑路由，并提供推荐路由一键启用；命令行使用统一的 `route` 子命令管理。
- **ClaudeCode 订阅接入**：通过官方 Claude CLI 使用 Claude 订阅额度，模型列表从已登录的 CLI 读取，额度页显示套餐剩余用量。
- **轻量模式**：macOS 菜单栏与 Windows 托盘新增「轻量模式」，关闭界面与托盘、只保留后台网关，空闲时网关进程仅占约 5 MiB 内存；重新打开 Codex Mixin 即可恢复界面。
- **多把访问密钥**：控制面板新增「访问密钥」页，可按名称创建、查看和吊销多把网关密钥，新密钥只显示一次；命令行对应 `config keys list / create / revoke`。修改后运行中的网关自动生效，无需重启。
- **英文界面**：Web 面板新增语言切换，默认跟随浏览器语言；Windows 界面跟随系统语言。
- **更多安装方式**：支持 Homebrew（命令行与桌面应用）与 Docker 镜像，镜像同时提供网关（8317）与控制面板（8318）端口。发布文件附带 `SHA256SUMS`，`install.sh` 安装前自动校验。

### 体验优化

- **内存与存储大幅瘦身**：上下文改用无损 SQLite 存储，不再在每轮对话时复制完整历史，已摘要的原文按期清理；含 UI 界面在内，空闲时约占 77 MiB，40 个并发请求时约 114 MiB。
- **用量页可横向对比**：三端用量页统一为可对比的卡片与堆叠图，失败的回复也会记录，可按时间段查询，最多保留 10 万条回复记录。
- **供应商排序更直观**：登录类预设排在最前，API Key 类服务其次，自定义供应商放在最后。
- **断开 Codex 更干净**：断开接入后，Codex 配置恢复为官方 OpenAI 默认配置。
- **Claude Desktop 模型选择更准确**：隐藏无法提供服务的官方模型，并补齐模型元数据。
- **WorkBuddy、CodeBuddy 细节优化**：模型名称更短，推理强度默认值与可选档位与客户端保持一致。
- **DUCX 用量上报更完整**：补齐 Codex、Claude Code、DSH 与 Grok Build 的用量和技能使用上报，Grok Build 会话按实际模型归类。

### BUG 修复

- 修复故障转移路由在原模型已达限额时仍不切换的问题。现在原模型输出前报任何错误（包括在 HTTP 200 流中返回的 429），或 30 秒内没有输出，都会切到下一个模型；最后一个模型不设超时，报错时原样返回。
- 修复 DUCX 在后台自动更新、更新不完整导致登录凭据写错目录、认证失败的问题。Mixin 启动的所有 DUCX 进程都会禁止自动更新，改为登录时由 Mixin 检查并升级，同时清理残留的半完成更新目录（#119）。
- 修复跨上游切换后压缩状态无法回放的问题；关闭上下文管理后，同一会话再次压缩时也能保留已归档的历史（#121）。
- 修复 OneAPI 子 Agent fork 历史后与父会话使用不同上游账号、回放推理内容解密失败的问题（#101）。
- 修复 Grok Build 推理强度档位缺失的问题（#107）。
- 修复 Anthropic 缓存输入未计入、客户端显示的上下文用量偏低的问题。
- 修复健康检查卡住时网关被误判为失效、进而被重启的问题。
- 修复网关上下文提示被 Claude 当作一轮对话的问题。
- 修复 Antigravity 在 `/model` 切换模型后被判定为脱离托管的问题。
- 修复 Windows「文档」文件夹不存在时开机启动失败的问题。
- 升级 rustix 至 1.1.6，修复安全公告 RUSTSEC-2026-0486。

### 致谢

- @LianshengLi：贡献跨上游切换时的压缩状态回放修复（#99，已并入 #121）。
- @Oldknife365：贡献 Grok Build 推理强度档位支持（#107）。
- @lichuang0816：反馈 DUCX 自动更新导致认证失败的问题，并提供了详细的排查信息（#119）。
- @meilingluolingluo：反馈 OneAPI 子 Agent 回放推理内容解密失败的问题（#101）。

## v0.7.7

### 特性新增

- **兼容 Codex 新版请求配置**：支持 Responses 请求中的 `configuration_update`，按协议分别应用推理强度与结构化输出设置；Chat Completions、Anthropic Messages 与 Gemini 上游均可生效。Gemini 侧补齐 `responseJsonSchema` 结构化输出，不支持的格式直接返回明确错误。

### 体验优化

- **OneAPI 模型名称更清楚**：统一模型名称、来源与倍率展示；WorkBuddy、CodeBuddy 使用客户端原生 `credits` 字段，在模型列表右侧展示倍率，名称中不再拼接倍率文本。
- **模型列表更易读**：Web 模型列表优先显示展示名，另起一行显示模型 ID，便于区分同名模型。
- **Web 菜单适配窄屏**：菜单改用浏览器原生弹层，空间不足时自动翻转展开方向，完善点击外部与键盘关闭、焦点恢复。
- **加强 Windows 交互验证**：新增原生界面与真实 CLI 联动检查，覆盖供应商、模型、Codex 接入、上下文、用量、Fusion、设置、备份与托盘等主要流程，打包前必须通过。

### BUG 修复

- 修复 Codex 原配置备份依赖客户端目录的问题。备份改为事务性恢复记录并保存在 Mixin 自有目录，断开接入时可还原配置、模型目录与认证；配置目录被移动或重建后仍可恢复，恢复失败时保留恢复记录，避免留下半完成状态。
- 修复 WorkBuddy 等客户端首次接入时可能缺少网关密钥、导致接入失败的问题。
- 修复首次安装时框架客户端密钥被判定为空配置、进而丢失已接入客户端密钥的问题。
- 修复自定义供应商明确选择协议后，默认请求路径仍沿用 Responses、导致 Chat Completions 等请求返回 404 的问题。
- 修复 Windows 读取未接入 Agent 的可空接入模式时可能报错的问题，并把契约校验收敛到 Codex，不再拒绝原生接入的合法模式。

## v0.7.6

### 特性新增

- **Agent 支持扩展至 50 款**：覆盖 47 款网关接入 Agent，以及 Cursor CLI、Copilot CLI、Devin 三款厂商原生接入。
- **跨平台上下文压缩视图**：Web、macOS、Windows 均可按会话查看压缩记录，通过消息类型、数量与摘要展示压缩关系，并查看压缩前后的归档体积变化。
- **模型排序持久化**：支持调整并保存模型顺序，优化模型选择与排序操作。
- **完善 Kiro 支持**：补齐会话管理与额度信息展示。
- **Web 支持 DUCX 扫码登录**：在页面内展示登录二维码及实时操作输出。

### 体验优化

- **Web 操作状态更明确**：区分进行中、已完成、失败、待确认和已取消，清楚展示各流程的执行结果。
- **完成结果持续可见**：任务结束后，进度窗口保留成功或失败结果，并明确提示无需继续等待；后续结果弹窗在关闭进度窗口后展示。
- **进度窗口更易查看**：完成后自动收起原始日志，保留展开入口；优化窄屏布局与滚动区域，确保状态和关闭按钮可见。
- **模型管理更紧凑**：优化三端模型工具栏、排序入口和列表交互。
- **上下文默认策略更均衡**：调整默认压缩阈值与最近内容的原文保留配置。
- **完善使用说明**：更新中英文安装文档与界面截图，补充模型管理和上下文压缩视图。

### BUG 修复

- 修复 DeepSeek reasoning 内容在历史回放中的兼容性问题。
- 修复 Claude thinking 历史回放及签名思考块的分组问题。
- 修复 Claude Desktop 孤立配置残留与配置清理问题，完善备份和归属判断。
- 修复部分 Agent 生命周期管理与模型选择问题。
- 修复账号模型目录与模板模型列表不一致的问题。
- 统一用量统计与缓存计数口径。
- 修复 Antigravity Business 账号登录问题。

### 致谢

感谢以下贡献者的支持：

- [@Primer-Fan](https://github.com/Primer-Fan)：[#86](https://github.com/Edward-lyz/codex-mixin/pull/86)
- [@LianshengLi](https://github.com/LianshengLi)：[#87](https://github.com/Edward-lyz/codex-mixin/pull/87)
- [@clingfei](https://github.com/clingfei)：[#82](https://github.com/Edward-lyz/codex-mixin/pull/82)

## v0.7.5

### 特性新增

- 内置上下文管理引擎，支持长会话自动分段压缩、原文归档和按需恢复，让 Agent 在同一个会话中持续推进复杂任务，同时尽可能复用缓存。支持的 Codex 和 Claude Code 请求均可使用，开启后可在控制台查看压缩与缓存情况。
- 新增 Kiro 和 Antigravity Business 供应商接入，可以将账号可用的模型加入 Mixin，在支持的 Agent 中使用。
- Codex 的代码审查和会话命名可以分别指定模型。主任务、代码审查和会话命名各用适合的模型，方便按需求和额度安排。

### 体验优化

- 自动发现本机已登录的 Kiro 和个人版 Antigravity 账号，启动网关后即可添加对应供应商并刷新模型列表，减少重复配置和登录。
- 支持读取 macOS 和 Windows 的系统代理。登录、模型发现和额度查询等请求可以沿用已有网络配置，减少需要单独配置代理的情况。
- 同步 Codex 官方账号对应的模型上下文窗口和速度档位，减少接入 Mixin 后模型配置与账号实际权益不一致的情况。
- macOS 支持在网关空闲后自动安装更新；Windows 支持完整应用自动更新，后续升级更省事。
- Windows 托盘和控制台响应更快，打开控制台、切换页面、查看额度和管理大量模型时更加流畅；保存模型配置也减少了不必要的等待。
- 用量明细显示 Codex 会话名称，方便找到消耗对应的任务；Antigravity 请求补充首字延迟、输出速度和思考内容统计，更容易了解模型实际表现。

### BUG 修复

- 修复接入 Mixin 后 Codex Desktop 部分会话建议不可用的问题，官方账号模式下继续使用自定义模型时，也能保留会话建议所需的官方身份。
- 修复 DSH 部分桌面安装和配置档案下无法正确接入、同步模型或恢复配置的问题。
- 改进 Gemini 协议兼容性，修复部分非 Gemini 模型和 Claude 模型请求失败的问题；同时修复部分模型目录解析和 Web 面板密钥配置问题。

## v0.7.4

### 功能

- 新增 Web 控制面板，替代 TUI，支持通过浏览器管理远程及无桌面环境。
- Windows 桌面端改用原生 WinUI 3；macOS、Windows 新增控制台，集中管理模型、Agent 和用量。
- 新增逐次回复与按天汇总的 Token 用量统计，展示缓存命中率、思考 Token、返回模型、首字延迟及输出速度；额度支持圆环和条形显示。
- 新增 Gemini 协议与 Antigravity 支持，覆盖原生 OAuth、模型发现、额度查询及 Gemini Google Search（PR #48）。
- 默认构建支持接入的 Agent 从 30 个增至 38 个；新增手动模型能力探测，Codex 接入不再依赖安装官方 CLI。

### BUG 修复

- 修复 Gemini 指令、工具调用及流式响应兼容问题，以及模型能力探测误判和缓存更新问题。
- 修复 OpenCode Go 会话 Header、OneAPI 模型名称及网关更新后自动端口绑定问题。
- 修复 macOS 再次打开应用不显示窗口、标题模糊及额度裁切问题，以及 Windows 控制台页面切换问题。
- 修复用量时间范围切换后显示旧结果，以及返回模型匹配不准确的问题。

### 使用变化

- 网关与 Web 面板默认监听所有网卡，自动端口范围为 8000–9000；仅本机使用时可绑定 `127.0.0.1`。
- 默认允许浏览器跨域访问，可配置 CORS 白名单；入站鉴权仍需 `client-auth` 构建。
- 移除「退出并恢复原配置」，恢复配置请在 Agent 页面断开接入。

### 致谢

感谢 @clingfei 提交 Gemini 与 Antigravity 支持（PR #48）；感谢 @cuicheng01 修复 macOS 窗口显示问题（PR #50）；感谢所有参与验证和反馈的用户。

## v0.7.3

### 功能

- 新增 macOS、Windows Agent 管理窗口，支持接入、恢复配置、版本检查及单个或批量升级。
- Agent 管理目录扩展至 50 个，其中 30 个支持网关配置接入与恢复（PR #46）。
- 新增 Claude Desktop 接入，支持通过本地网关使用官方 GPT 和自定义模型。
- 新增 `/v1/chat/completions` 入口，支持文本、图片、工具调用、结构化输出和流式响应。
- 官方模型 context window 覆盖值同步应用到其他既有托管客户端。
- macOS、Windows 默认启用登录启动，并尊重系统中的关闭设置；客户端认证改为可选 `client-auth` 编译功能。

### 性能

- 大请求按上游支持情况使用 gzip，网关响应支持协商压缩，减少长上下文传输量。
- 请求序列化与压缩移出异步运行线程，通过临时文件控制额外内存占用。
- 保留模型能力探测缓存，避免刷新目录时重复发送付费请求。

### BUG 修复

- 修复 Chat → Responses 丢弃推理文本及工具参数缺少流式事件的问题；截断或畸形调用不再产生可执行的完成事件（#43、#44）。
- 修复 Anthropic 默认输出预算未正确采用模型声明上限的问题。
- 修复 Claude Desktop 官方 GPT 请求、模型发现及 Claude.ai 登录兼容问题。
- 修复 Windows 权限更新依赖审计权限、托盘详情区域溢出的问题。
- 修复 macOS 从 Finder 启动时无法发现 Agent CLI、空版本字段导致列表加载失败及模型信息列布局问题。
- 修复停止网关时进程已退出仍报告失败的问题。

### 致谢

感谢 @Fakaren 提交推理文本与工具调用流式问题，并提供复现和协议分析；感谢 magpie 与 LobeHub Icons 提供 Agent 图标资源；感谢所有帮助验证跨平台接入与兼容性问题的用户。

## v0.7.2

### 功能

- 新增实验性 ECH 代理功能，支持通过 ECH 代理使用反代 IP 访问官方 GPT（适用于无代理软件场景提升访问稳定程度）
- 官方模型目录直接同步，不依赖 Codex 更新
- 支持停止网关前恢复 Codex、Claude Code、DSH、OpenCode 和 Pi 配置；macOS、Windows 和 TUI 支持「退出并恢复原配置」。

### 性能

- 模型目录使用 `ETag` / `Last-Modified`，减少重复下载。
- 停用的 Provider 和已声明能力的模型不再执行付费探测。
- 模型同步移出网关启动流程；macOS 健康检查不再重复启动 `codex-status`。

### BUG 修复

- DUCX 获取认证信息不再创建可上报的模型回合。
- 修复 Codex 状态异常时网关无法安全启动或停止的问题。
- 修复 Windows 路径、PowerShell hook、私有 ACL 和更新后使用旧 CLI 重启网关的问题。
- 修复 Anthropic 输出上限不兼容及模型级 `api_path` 未生效的问题；支持识别百度 OneAPI 的 `maximum output length` 错误并按真实上限重试。
- 修复百度 OneAPI 的 GLM-5.3 请求因 `metadata.session_id` 导致 400 的问题，改用 `metadata.user_id` 保持 session affinity。

### 致谢

感谢 @DearTransH、@WuHao 参与 Codex 网关保护和 macOS 切换流程的实现；感谢 @Oldknife365 提交百度 OneAPI / GLM-5.3 兼容修复（PR #42）；感谢所有帮助验证 ECH、模型目录、Windows 和 DUCX 问题的用户。

## v0.7.1

### 功能新增

- 新增按模型持久化 context window 覆盖值，macOS、TUI 与 Windows 设置页可查看、编辑、恢复，并在模型移除后清理失效覆盖值
- 改进 ChatGPT 内置 `codex-cli` 的发现与模型目录安装，兼容新版桌面端的 bundled CLI 布局

### 性能优化

- 能力探测请求复用 Provider session affinity，减少探测与实际请求之间的路由差异
- 改进 hosted web search 能力识别，按 Provider 与模型实际能力生成目录信息

### BUG 修复

- 修复 OpenAI Chat Completions 工具参数未验证就转发的问题，提前拒绝无效 JSON Schema
- 修复官方模型 agent message 原生包络被错误改写的问题，并在官方上游拒绝 opaque 内容时按兼容边界重试明文消息
- 修复 Anthropic `anthropic-beta` 请求头未转发的问题
- 修复 custom-only 用户升级后桌面端无法归档本地会话的问题：启动时自动把 Mixin 管理的旧 `bedrockApiKey` 占位认证迁移为桌面端可识别的 `apikey`
- 修复 Anthropic 请求未传 `max_output_tokens` 时默认输出上限过低的问题，默认预算提升到 512K，显式请求上限保持不变

### 致谢

感谢 @Primer-Fan 继续修复官方模型消息包络兼容问题；感谢 @aklgu 与 @mimo-a 提交长输出和桌面端归档问题，并提供可复现的诊断信息。

## v0.7.0

### 功能新增

- 新增 Windows 桌面端：网关与 CLI 原生支持 Windows，桌面壳覆盖托盘、供应商设置、Fusion 与客户端集成，交付标准安装器和便携 zip
- 新增便携配置备份：把供应商设置与凭据导出为仅当前用户可读的 Base64 文件，CLI 与桌面端都能校验并原子导入
- 网关默认端口改为动态分配：首次启动占用回环临时端口，不再假定 8787，并持久化该端点以保证客户端连接稳定
- macOS 供应商设置页显示每个供应商最近一次模型刷新时间
- macOS Dock 图标跟随系统外观切换，无需重启

### 性能优化

- 自定义模型 v2 compaction 触发在本地处理，不再转发上游
- DUCX 上报丢弃过期的代码上传事件，失败记录只重试一次
- Windows 下 workspace grep 跳过构建目录，不再扫描 target / build 树
- macOS 菜单用量面板不再做无变化的重排，几何更新合并到下一轮 run loop

### BUG 修复

- 修复 macOS 菜单栏 App 反复重启：用量面板在菜单绘制周期内同步改尺寸触发 AppKit 重入异常；同时修复面板宽度被系统覆盖
- 修复 macOS 唤醒后配额不刷新，以及手动 DUCX 回放估算失败不提示的问题
- 修复跨供应商协作重放：本地 `agent_message` 先物化再转发官方，官方 WebSocket error 映射为 `response.failed` 以结束回合
- 修复能力探测重复拼接 base path，导致带路径前缀的自定义供应商探测失败
- 修复官方模型目录缓存不同步：成功响应同时写入 Mixin 与安装缓存，刷新失败保留上次缓存并只提示一次
- 修复 Codex 配置残留还原点：当前配置非托管时归档旧还原点，并按当前配置重建
- 修复 Windows 已存在文件无法原子替换，以及 CLI 启动栈不足（PE 默认 1 MiB，改为 8 MiB）
- 修复 Windows 托管 DUCX 安装：大包分块重试下载、下载完整校验、从干净暂存目录激活，并在配置校验需要时按需安装官方 Codex CLI

### 致谢

Windows 桌面端从社区 PR 起步，v0.7.0 有 3 位开发者贡献了代码：

- @yz-30 提交 Windows 支持基线，覆盖网关、CLI、Flutter UI 与打包脚本（PR #27）
- @Corey-Wang 修复 macOS 菜单用量面板在菜单绘制周期内改尺寸引发 AppKit 重入、App 反复重启的问题（PR #25）
- @LianshengLi 修复 macOS 唤醒后配额不刷新（PR #26），并反馈跨供应商协作重放无法结束回合的问题（#24）

同时感谢 @zzknwafu、@tugang-baidu 等提交 issue 的同学，复现步骤和日志是定位问题的依据。

## v0.6.1

### 功能新增

- 自定义模型支持本地确定性 `compact`，保留最近对话文本并生成加密的本地 continuation checkpoint
- 官方模型目录安装与刷新流程同步维护本地缓存，并保留用户的模型选择

### 性能优化

- `models.dev` 目录改为跨 Provider 共享进程内缓存，并使用本地持久化缓存与 `ETag` / `Last-Modified` 条件请求
- 远端目录最多每 3 小时检查一次，未变化时不下载完整目录；刷新失败时复用旧缓存并延迟重试
- 自定义模型 `compact` 不再调用上游模型生成摘要，减少网络请求、等待时间和 token 消耗

### BUG 修复

- 修复上游确定性 4xx 被改写为通用 502 的问题，保留原始 status、`Content-Type` 和错误正文
- 修复 DeepSeek 等 Provider 重放缺少 `call_id` 的 named `function_call_output` 导致请求失败的问题
- 修复 Anthropic 工具 schema 顶层 `oneOf`、`anyOf`、`allOf` 导致请求被拒的问题
- 修复官方模型重放其他 Provider 的 reasoning history 导致请求失败的问题
- 修复超过 16 MiB 的 Responses WebSocket 请求被拒绝的问题
- 修复 DSH 0.1.5+ 凭据格式迁移、运行中密钥刷新，以及 macOS gateway 启动等待过短的问题
- 修复 OpenCode reporting plugin 在新版 Bun 中因 stdin 参数格式错误导致 prompt 提交失败的问题
- 修复 macOS 26 下 Provider picker 宽度、ImageGen 端口和测速完成后进度条显示问题

## v0.6.0

- 新增 Provider 模型自动同步：后台每 30 秒轮询各 Provider 的模型增删、自动探测新增模型能力，并在 macOS 发送带应用图标的变更通知
- 新增 Fusion 时间轮换模式，按时间段把请求路由到不同模型，重叠时间段会被拒绝
- macOS 把「供应商设置」与「模型测速」合并为「模型与服务」工作台，统一选中对象、草稿应用与问题处理入口
- 自定义 Provider 可接管 `codex-auto-review` 辅助上游并按 Provider 指定模型；未配置辅助上游时仍走官方模型与官方额度
- 模型能力改为自动发现：能力来自上游声明、models.dev 或实测探测，不再预置宽松默认值；自定义 Provider 的工具元数据按真实能力生成
- 能力探测只请求配置好的 Provider 端点，且只在能力未知时执行，取消 7 天到期重探，减少冗余上游请求
- 修复自定义 Provider 带候选模型列表时的协议与端点探测错误，以及过期探测结果仍被采用的问题
- 修复 Baidu 预置路由，以及 Anthropic Messages 忽略模型级 `api_path` 的问题
- 修复客户端密钥同步挂在全局命令分发上导致无关命令失败的问题，`doctor` 新增 `codex_client_key` 检查
- 修复 `provider add` / `provider update` 提交后阶段失败的错误提示，改为「配置已保存，但 <阶段> 失败」
- 修复托管 Codex 配置重复写入 header、`base_url` 未更新，以及 custom-only 模式遗留 `forced_login_method` 的问题
- 修复 TUI 自定义 Provider 不显示 API key、macOS 工具窗口透明异常
- 修复测速把 reasoning-only 与截断响应判为失败的问题，并补齐 Responses 工具探测缺失的 `type` 字段
- 自定义模型 compact 改为本地确定性裁剪，保留最近的对话文本并移除工具参数、工具输出、reasoning 与图片，不再依赖上游模型调用摘要工具
- 修复「模型与服务」测速结束后进度条仍停留在界面的问题，只在任务运行期间显示进度

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v1.0.11

### 主要更新

- **桌面版新增「閘道模型」**。可以跨服務商搜尋名稱和 ID，查看上下文視窗與模型能力，直接複製用戶端需要的完整 ID。CLI 可用 `models` 查看已儲存的選擇，閘道支援依 ID 查詢 `GET /v1/models/{id}`。
- **自訂模型支援非串流 Responses**。省略 `stream` 或設為 `false` 即可取得單一 JSON 回應。Messages 用戶端可透過 `/v1/messages/count_tokens` 在本機估算輸入 Token。Gemini 用戶端可以用 JSON Schema 要求結構化輸出。
- **Codex 可依需求載入 MCP 工具**。支援一般工具的 Messages 模型可透過閘道橋接工具探索。具名主備路由和依時段切換的路由，僅在所有成員都支援原生或橋接探索時啟用。升級後會自動校正受管理的目錄，原有目錄遷移介面的簽名和行為維持不變。
- **桌面版與 Web 面板** 支援依名稱、ID 或別名尋找 Agent。在 Web 面板連接 Codex 前可選擇「官方帳號 + 自訂模型」或「僅自訂模型」。編輯路由時，到「模型與服務」勾選模型再回來，選項會重新整理，尚未儲存的草稿也會保留。
- **用量明細** 顯示每次回覆的快取寫入與預估費用依據。桌面版可篩選「未計價」紀錄。中轉路由缺少報價時，Mixin 會嘗試依上游實際回傳的模型估價。桌面版與 Web 面板可查看快取命中率的計算樣本。
- **OpenCode Go** 可直接用現有 API Key 查詢 5 小時、每週和每月的方案餘額及已知重設時間。已設定工作區 ID 與 Cookie 的使用者繼續使用網頁帳單。
- **閘道失敗日誌** 會記錄實際服務商、模型、錯誤類別和處理建議，並隱藏上游錯誤原文。即使備用模型接手成功，也能查到首選模型的失敗原因。`doctor` 可分別檢查上游 TLS 憑證信任問題和生效的代理設定。

### 錯誤修正

- **Docker 使用空白資料卷首次啟動** 時，登入 Web 面板即可新增第一個服務商。儲存有效設定後，容器會自動重試啟動閘道。修正了先前面板回傳 502、無法完成設定的問題（#358、#359）。
- **上下文引擎** 在閘道重新啟動、變更指令或重複提問後仍能接續上一輪回覆。找不到 `previous_response_id` 且只有增量輸入時，一般請求和上下文壓縮都會保留原歸檔並回傳 HTTP 400。請從最初的提問開始重新傳送完整歷史。
- **串流回應** 遇到斷流、上游錯誤或上下文耗盡時，會明確標示失敗或截斷。跨協定轉送會保留本輪允許呼叫的函式，並將平行工具結果排在螢幕截圖和縮放提示之前。明確選擇 `original` 時保留原圖。
- **Claude Code** 連接與中斷連接時遵循 `CLAUDE_CONFIG_DIR`，個人與工作設定可分開管理。修正 DeepSeek Harness 壓縮上下文時部分推理模型回傳 400 的問題。
- **Fusion 與依時段切換的路由** 支援扁平模型 ID。網路搜尋能力隨實際選取的服務商和模型切換。Fusion 同一模型在冷卻期間收到的平行請求失敗會共用原定恢復時間。
- 修正 **用量統計** 中服務商篩選失效、Codex 本機與閘道紀錄重複及 Gemini 思考 Token 漏計的問題。改善 New API 方案、Sub2API 錢包、Claude 和 AGY 額度的辨識，區分餘額、消費和未知讀數。
- **設定備份** 在匯出前會依匯入限制檢查檔案，避免覆蓋上一份可用備份。修正同時啟動產生多個閘道，以及其他服務占用舊連接埠後仍顯示閘道可用的問題。
- **外掛市集** 遇到 GitHub Raw 連線失敗、逾時或 HTTP 408、5xx 時，會透過 GitHub API 重試一次，讀取同一儲存庫、同一引用和路徑的內容。升級下載失敗時會提示來源和失敗階段，保留原安裝和核准紀錄。相同 ID 的外掛更換來源前需要確認。
- **Linux 通知相依套件 `zbus`** 升級至 6.9.0，修正 [RUSTSEC-2026-0724](https://github.com/RustSec/advisory-db/blob/main/crates/zbus/RUSTSEC-2026-0724.md)。將已撤回的 `pin-project-lite` 0.2.17 更新至 0.2.19。

### 升級說明

- 查詢最近 30 天的流量趨勢請使用 `codex-mixin --no-tui usage --series --window 30d`。`--series` 與 `--days` 互斥，用量介面會明確提示不支援的篩選參數。

感謝 @Allen-Bayern 改進上游 TLS 憑證診斷（#354），@BlackSmithM 改善外掛市集下載相容性（#255），@changdazhou 修正 DeepSeek Harness 上下文壓縮問題（#258）。

## v1.0.10

### 主要更新

- **AGY 推理檔位摺疊與快取增強**：將 AGY 目錄中依推理檔位拆分的模型摺疊為基礎模型，請求高檔位時自動向下匹配可用檔位；快取預熱優先複用常駐 CLI 工作階段以命中服務端 Prompt Cache；上游發生瞬時錯誤時等待 CLI 自身重試並保留工作階段與快取；對話歷史與工具呼叫結果皆支援攜帶圖片。
- **上下文歸檔自動控容**：活躍上下文歸檔預設限定在 500 MB 以內並自動回收，精簡手動調校設定項。
- **Pi Roam 接入**：新增 Pi Roam 用戶端偵測與預設服務接入支援。
- **Fusion 審查提效**：Critique 審查前自動預取 `git status` 與 `git diff`，阻塞性結論須錨定實際原始碼或變更行；全票通過時直接採用初稿並略過多餘合成輪次；模型探索重新整理期間保留既有修復狀態。

### 錯誤修正

- **Fusion V2 上下文壓縮**：修正 Fusion 使用自訂最終模型時 V2 上下文壓縮失敗的問題，在展開歸檔前先校驗壓縮項，避免無效請求改寫原工作階段歸檔（#254）。
- **AGY 穩定性與相容性**：修正摺疊模型傳參、子代理訊息與工具結果同輪到達導致重建工作階段、長位數工具呼叫 ID 截斷、存取權杖提前重新整理、模型 ID 被誤脫敏及回放文字不一致等問題。
- **Gemini 工具快取**：避免將 `tool_search` 結果混入快取的工具清單。
- **用量統計**：修正 `strip_context_suffix` 處理非 ASCII 字元邊界時可能觸發 panic 的問題。

感謝 @jjacell 修正 Fusion V2 上下文壓縮問題。

## v1.0.9

本次更新擴充外掛 API 1.1、改善 AGY 模型接入與 Fusion 多步驟任務，並強化 Mixin 與 Codex App 的帳號連動。

### 主要更新

- **外掛 API 1.1**：相容 API 1.0，新增模型對應、容錯移轉、帳號輪替、定時簽到、MCP、搜尋與外掛頁面等功能。新功能依外掛宣告與授權啟用。
- **AGY 模型供應商接入改善**：整體改善 AGY 作為模型供應商時涉及的風險控管因素。接入 Mixin 後，使用任何 Agent Harness 都不會暴露原有指紋。
- **Fusion 多步驟任務**：Cascade 和 Critique 在產生最終回覆前，依實際修改與指令輸出進行審查；發現問題後可繼續呼叫工具修正。
- **GPT 帳號與 Codex App 連動**：GPT 登入 Mixin 後，會與 Codex App 目前的帳號連動並顯示標記；在 Codex App 切換帳號後，Mixin 會同步更新，修正切換後帳號缺失的問題。由 Mixin 自行管理的 OpenAI 帳號保留原有憑證。

### 錯誤修正

- 修正 Kiro 請求和能力探測因缺少用戶端識別資訊而遭拒絕的問題。
- 修正 Windows 無法辨識含版本號碼的 WorkBuddy 安裝項目。
- Alma 未執行時，提示開啟應用程式後再試一次。

感謝 @zpan26 修正 Kiro 請求問題，以及 @BlackSmithM 修正 WorkBuddy 安裝偵測。

## v1.0.8

Windows 與 Linux 桌面端現預設使用 Zed 官方 GPUI 後端，修正 Windows 最小化或隱藏後介面卡死無回應的問題；同時支援透過 CLI 與桌面端移轉 Mixin 加密資料目錄。

### 新增功能

- **資料目錄移轉**：支援透過 CLI 與桌面端將 Mixin 加密狀態目錄移轉至自訂位置，移轉期間以寫入鎖保護並保留復原副本，支援中斷後復原。
- **Grok Build 辨識與整合**：區分 Grok Build CLI、Cursor 與 Private Inference，強化探索流程並統一桌面端產品圖示。

### 錯誤修正

- **修正 Windows 桌面端介面卡死**：Windows 與 Linux 桌面端預設切回 Zed 官方穩定版 GPUI 後端（`gpui 0.3.0`），避開 `gpui-fast-windows 0.1.23` 在視窗隱藏、最小化或遮蔽後遺失 VSync 喚醒導致點擊與重繪無回應的問題；macOS 維持 `gpui-fast` 後端以保留 AccessKit KVO 關窗修正，同時保留 `--features gpui-fast` 編譯選項。
- **修正 Agent 中斷連線受阻**：修正目標用戶端設定檔已刪除（如解除安裝 VS Code）或 FreeHand 切換模型後無法中斷連線的問題，並細化還原策略以保留使用者自行修改的欄位。
- **路由與容錯移轉**：修正缺少模型槽位未走既有容錯移轉策略的問題，並保留編碼後的容錯移轉路由與明確的官方回退繫結。

## v1.0.7

外掛現在可以依授權接入請求處理、用量報表和獨立頁面。透過 Gemini 或 Antigravity 處理工具結果時，圖片也能隨工具回應傳給模型。

### 新增功能

- **外掛 API 1.1**：外掛可宣告所需能力，例如觀察串流回應、產生報表或在控制台提供獨立頁面。改寫請求仍需明確授權。現有 API 1.0 保留為相容基準。詳見[外掛 API](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-api.md)和[擴充能力指南](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-extensions.md)。
- **安裝與授權**：安裝時顯示實際安裝版本或由主程式協商出的候選版本。確認畫面會列出所需的服務商與排程任務存取範圍；身分驗證和憑證等額外權限可按需授權。
- **新版官網示範**：[官網](https://mixin.edwardlyz.top/)新增中英文互動示範，可先試用模型設定、Agent 串接和路由等操作。

### 錯誤修正

- 修正 Gemini / Antigravity 請求中工具回傳的內嵌圖片遺失，並補齊工具結果的參照與顯示名稱處理。（[#236](https://github.com/Edward-lyz/codex-mixin/pull/236)）
- 修正啟用強制請求政策後，Codex 新對話可能無法產生短標題的問題。上游簽發的推理密文可隨標題請求傳遞，其他無法檢查的內容仍受原政策約束。

### 升級說明

- 舊版模型指紋外掛的記錄只在主程式能確認安裝來源一致時自動移轉。無法確認來源時，舊記錄保留在原處，新面板不會自動匯入。

### 致謝

- 感謝回報 Gemini / Antigravity 工具結果問題並協助驗證的使用者。

## v1.0.6

現在可以直接在 Mixin 裡查看 Codex、Claude Code 和 Antigravity CLI 的歷史用量，不用事先接入閘道。也可以選一個額度，固定顯示在選單列圖示旁。這次還修好了模型長時間思考或輸出時，一到 10 分鐘就中斷串流的問題。

### 特性新增

- **本機工作階段用量**：在「用量 → 請求記錄」勾選「包含本機工作階段」，就可以查看最近 7 天各個 Agent 用了多少 Token。能和閘道記錄配對的只顯示一筆，本機記錄不計入閘道費用和訂閱額度。
- **固定顯示額度**：在想看的額度卡片上點選「在選單列或系統匣顯示」，不用開啟控制台就能看到還剩多少。重新啟動 Mixin 後也不用再選一次。
- **自訂 GPT 模型支援 Persistent**：上游模型 ID 和官方目錄裡支援 Persistent 的型號完全相符時，帶有服務商後綴的模型也可以直接選 Persistent，單輪時間預算和官方一致。不用再一起勾選對應的官方模型。（[#230](https://github.com/Edward-lyz/codex-mixin/pull/230)）

### 體驗最佳化

- **請求記錄**：捲動清單時只繪製畫面上看得到的幾列。macOS 上用 200 筆請求記錄實測，單次重繪耗時中位數從 6.63 ms 降到 0.58 ms。Web 面板和 CLI 查詢用量時也減少了重複計算和記憶體用量。（[#225](https://github.com/Edward-lyz/codex-mixin/pull/225)）
- **macOS 控制台**：關閉控制台後，10 秒內再開啟可以直接沿用原本的視窗。10 秒內沒再開啟就自動釋放視窗資源。（[#234](https://github.com/Edward-lyz/codex-mixin/pull/234)）
- **模型融合**：Fusion 會看工具執行結果再決定要不要審查。只是讀取檔案時可以跳過審查；如果同一輪裡改完程式碼後測試失敗，就會優先審查這次修改。
- **模型輸出上限**：服務商沒提供輸出上限，模型目錄裡也查不到對應設定時，Mixin 會參考其他服務商為同一個模型設定的上限，優先採用最常見的值。（[#232](https://github.com/Edward-lyz/codex-mixin/pull/232)）
- **新版官網**：新增兩篇圖文教學，[如何在 Codex Desktop 接入自訂模型](https://mixin.edwardlyz.top/guides/codex-desktop-custom-models/)、[如何在 Claude Code 接入 OpenAI 相容 API](https://mixin.edwardlyz.top/guides/claude-code-openai-api/)。

### BUG 修復

- 修復自訂 HTTP Responses 介面還在持續傳回資料，閘道一到 600 秒就中斷串流的問題。現在收到結束事件就直接結束請求，不必等上游中斷連線。（[#226](https://github.com/Edward-lyz/codex-mixin/issues/226)、[#227](https://github.com/Edward-lyz/codex-mixin/pull/227)、[#228](https://github.com/Edward-lyz/codex-mixin/pull/228)）
- 修復更改預設服務商後 Codex 載入設定失敗的問題。移轉舊版設定時會保留自己填的內容，和內建的 `openai` 設定有衝突時會直接提示，不會覆寫。（[#231](https://github.com/Edward-lyz/codex-mixin/issues/231)、[#233](https://github.com/Edward-lyz/codex-mixin/pull/233)）
- 修復平行呼叫多個工具時，圖片或文件夾在兩筆工具結果之間導致 Anthropic 回報錯誤的問題。現在會先列出所有工具結果，再附上圖片和文件。（[#224](https://github.com/Edward-lyz/codex-mixin/issues/224)、[#223](https://github.com/Edward-lyz/codex-mixin/pull/223)）
- 修復 Responses 串流傳回的工具呼叫在下一輪遺失的問題。即使結束事件沒再附上，下一輪也能接著使用。

### 致謝

- 感謝 @henrymeihao 為自訂 GPT 模型補齊 Persistent 選項和時間預算，@LucasandElliot 回報並修復 Anthropic 平行工具結果順序問題。
- 感謝 @JaviS-Rei 找出 600 秒串流中斷的原因，@NJCR0051 回報 Codex 預設服務商設定衝突，@longhun12346 提供 MiniMax-M4 輸出預算超限的重現資訊。

## v1.0.5

重新整理模型目錄不再打斷新連線，也不會在背景執行能力測試。新版還帶來可逐輪選擇策略的 Fusion 路由，以及重新設計的路由和外掛頁面。

### 特性新增

- **模型融合：採用 GitHub Copilot 最新公開的 Fusion 編排思路。** Mixin 依每輪任務選擇策略：簡單請求由單一模型直接處理；需要時先讓快模型起草，再決定是否升級，或由主模型起草、其他模型審查。可為每條路由選擇標準、高、最高三檔，不必在同一個工作階段手動切換模型。[GitHub 原文：Copilot Fusion](https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/) · [Mixin 實作 #212](https://github.com/Edward-lyz/codex-mixin/pull/212)
- **新版路由和外掛頁面**：桌面端與 Web 面板統一淺色、深色主題；可從圖中查看 Fusion、故障轉移和定時路由，外掛管理入口也重新整理。（[#215](https://github.com/Edward-lyz/codex-mixin/pull/215)）
- **更多自訂模型可按需探索 MCP 工具**：支援一般函式呼叫但不支援原生工具搜尋的相容路由，可由閘道轉換請求，工具仍由 Codex 用戶端探索並執行。（[#214](https://github.com/Edward-lyz/codex-mixin/pull/214)）

### 體驗最佳化

- **重新整理目錄不消耗推論額度**：啟動、重新整理目錄與勾選模型只讀取中繼資料和既有結果。需要實測時仍可手動執行，介面會提示可能計費。（[#214](https://github.com/Edward-lyz/codex-mixin/pull/214)）
- **關閉視窗仍能回收記憶體**：macOS 會在關閉選單面板和控制台時釋放視窗資源，不必讓視窗常駐來避開當機。（[#218](https://github.com/Edward-lyz/codex-mixin/pull/218)）

### BUG 修復

- 修復熱重載期間新請求遭到拒絕的問題。監聽位址不變時，既有串流繼續傳送，新請求立即使用已驗證的新設定；無效設定不會取代運作中的版本。（[#219](https://github.com/Edward-lyz/codex-mixin/pull/219)）
- 升級 macOS 桌面相依套件，修復關閉視窗後選單列行程可能退出的問題。背景閘道仍獨立運作。（[#213](https://github.com/Edward-lyz/codex-mixin/issues/213)、[#218](https://github.com/Edward-lyz/codex-mixin/pull/218)）
- 修復上游 WebSocket 無法透過需要驗證的 HTTPS 代理伺服器連線的問題；現可透過加密代理通道連線。（[#216](https://github.com/Edward-lyz/codex-mixin/issues/216)、[#217](https://github.com/Edward-lyz/codex-mixin/pull/217)）

### 致謝

- 感謝 @erhuosy-jpg 提供 macOS 選單列當機堆疊與重現紀錄，@Primer-Fan 修好需要驗證的 HTTPS 代理連線。也感謝提供日誌並協助驗證長串流斷線問題的使用者。

## v1.0.4

這是 Mixin 首個穩定的外掛 API 版本。服務商與 Agent 的串接現在可透過外掛分發，不必和宿主一起發版。

### 特性新增

- **原生外掛與市集**：外掛 API 1.0 會在安裝時核對能力與授權；舊實驗外掛仍可使用，升級不會自動擴大授權。可從桌面端、Web 面板或 CLI 管理外掛。
- **多帳號與新用戶端**：OpenAI 與 Claude Code 可分別新增具名帳號，透過模型名稱後綴選用，預設登入不變。新增 FreeHand 與 CrommaCode 串接。
- **安裝包附帶兩套 Agent 技能**：`mixin-troubleshooting` 協助沿請求路徑排錯，`mixin-plugin-development` 附有可執行的外掛範例。可將對應目錄複製給 Agent，或直接指定其中的 `SKILL.md`；兩者都不會自動啟用。

### 體驗最佳化

- **減少閒置記憶體用量**：解析模型目錄時減少中間複製，並為預熱請求及多種快取設上限；外掛子行程閒置後會回收，macOS 關閉控制台或面板時會釋放視窗資源。
- **閘道減少重複工作**：用量紀錄分批寫入 SQLite，串流回應以增量方式解析 SSE，Web 面板並行讀取狀態、服務商和用量。
- **切換後有序恢復**：主線暫時失敗且備援線路確實完成回應後，同一路由才會短暫優先使用備援。期限過後以實際請求重試主線，並行請求不必同時探測（#201）。

### BUG 修正

- 修正 AGY 透過 Gemini 介面呼叫官方 GPT 時，系統指令引發 HTTP 400 的問題（#195）；修正 Codex Desktop 壓縮工作階段後無法繼續下一輪的問題（#171、#179）。
- 修正 OpenCode 2 載入託管回報外掛導致工作階段無法啟動（#189），以及 OpenAI Chat 串流用量漏計快取命中 token 的問題（#199）。
- WorkBuddy 同時設定靜態金鑰和瀏覽器登入時，選用靜態金鑰的請求不再被另一憑證的更新失敗攔下；選用瀏覽器憑證時仍會按需更新。此項須搭配支援該能力的外掛版本（#208）。

### 升級說明

- 舊 Pi 外掛橋接已移除，Pi 用戶端仍可透過 `connect pi` 串接。升級至設定 v4 會停用引用已移除服務商的路由；首次寫入前會在設定旁保留 `*.v4-migration.backup`。若要退回舊版，請還原該備份。

### 致謝

- 感謝 @co0l1ce 修正 Gemini 系統指令轉送（#195）、@Allen-Bayern 修正 OpenCode 2 外掛載入（#189），以及 @qcy615 修正 ECH 回退後 WebSocket 未使用代理的問題（#181）。
- 感謝 @BlackSmithM 串接 CrommaCode 並修正 DUCX 安裝連結（#172、#173）、@JaviS-Rei 提出 FreeHand 串接需求（#190）、@xujianle 回報 Windows Codex Desktop 壓縮後無法繼續工作階段的問題（#171）。也謝謝提供重現步驟、紀錄及升級回饋的使用者。

## v1.0.3

AGY 請求現在執行在 Antigravity CLI 內建的系統提示詞上，轉換到 Anthropic 的請求會自動帶上快取斷點；同時修正官方模型與 Claude 桌面版截圖情境的 400 錯誤。

### 特性新增

- **AGY 使用 CLI 原生系統提示詞**。送往 AGY Provider 的請求會移除客戶端的系統提示詞，改用打包的 Antigravity CLI 提示詞（身分、準則與溝通風格），Mixin 自身的上下文指令透過內部旁路保留，線上提示詞不再隨客戶端框架變動。
- **Anthropic 快取斷點**。經閘道轉換到 Anthropic 的請求會自動標註 prompt cache 斷點（最後一個客戶端工具、最後一個系統區塊與最新訊息區塊，最多 3 個）；客戶端自帶斷點時維持原樣。

### 體驗最佳化

- **前綴快取更穩定**。每輪注入的上下文狀態改為附加在使用者訊息區，系統區塊逐輪保持一致；Gemini 轉換只把開頭連續的一段系統訊息放進系統區塊，中途附加的開發者訊息降級為使用者訊息。多輪長工作階段的上游快取重用率明顯提高。

### BUG 修正

- 修正官方模型（如 `gpt-6.2-sol`）回報 `Unsupported parameter: __mixin_internal_instructions` 的問題：官方路徑轉送前會清理閘道內部欄位。
- 修正 Claude 桌面版等嚴格校驗的上游拒絕工具結果內嵌圖片並回傳 `Extra inputs are not permitted` 的問題：工具結果中的圖片與文件改為放在同一則使用者訊息的相鄰區塊中。

## v1.0.2

Codex Mixin 現透過官方 CLI 工作階段恢復與終端橋接轉送個人 Antigravity 與 Claude Code 請求，支援 Pi 執行環境與下載源管理，並恢復桌面端自動更新。

### 新增功能

- **Antigravity 個人帳號工作階段恢復**。個人 OAuth 純文字請求改為將訊息歷史、系統指令與工具呼叫寫入暫存工作階段庫，再透過官方 `agy --resume` 恢復執行並串流回傳；圖片、獨立聯網搜尋及明確參數等情境繼續使用 Gemini HTTP 路徑。
- **Pi 執行環境升級與下載源設定**。桌面端與 CLI（`codex-mixin plugin upgrade-runtime`、`codex-mixin plugin registry`）支援讀取已安裝的 Pi 版本、檢查可用更新、手動或自動升級執行環境，並切換 npm 下載源。

### 體驗最佳化

- **桌面端靜默自動更新**。背景偵測到新版本後自動下載，並在主視窗隱藏且無未儲存草稿、閘道閒置滿 30 分鐘時自動重新啟動完成更新。
- **Claude Code 工作階段橋接**。最佳化工具橋接與歷史工作階段恢復流程，用戶端工具呼叫往返更穩定。
- **設定相容遷移與文件精簡**。移除已下線的 `agy-business` 預設，載入包含該預設的舊設定時自動略過並停用關聯路由；精簡中英文 README，突顯官方 CLI 工作階段橋接與 Pi 外掛擴充亮點。

### 問題修正

- 修正 Homebrew Cask 在 macOS 上因版本限制與獨立 CLI 衝突導致無法安裝桌面端的問題。
- 修正 Pi 外掛狀態讀取編譯期常數而非實際已安裝 Pi 版本的問題。

## v1.0.1

Codex Mixin 現可為 Antigravity 桌面應用程式提供第三方模型，並新增 Pi 外掛支援和桌面用量圖表。

### 新增功能

- **Antigravity 桌面應用程式**。在「Agent」中連接 Antigravity，重新啟動應用程式後，即可從模型選擇器使用 Mixin 閘道的模型和路由。模型目錄會提供上下文視窗和最大輸出 Token 數。
- **Pi 外掛**。桌面控制台和 Web 面板支援搜尋、安裝和管理 Pi 外掛，也可透過 CLI 操作。外掛在獨立的 Pi 環境中執行。登入外掛提供的服務商帳號並同步模型後，即可在閘道中使用這些模型。
- **用量圖表和額度卡片**。用量頁可在同一時間範圍內切換檢視流量和 Token 用量。額度卡片同時顯示剩餘額度和距離重設的時間，方便判斷目前的消耗速度。

### 體驗最佳化

- Pi 外掛提供的模型現在會記錄 Token 和費用。桌面端可在外掛詳情中執行命令、填寫參數並檢視結果。
- 改善 Gemini 模型的工具相容性，支援可為空的參數和按需搜尋工具。請求超過 128 個函式宣告時，閘道會明確提示。

### 問題修正

- 修正 Gemini CLI 貼上圖片時閘道回傳 HTTP 400 的問題。圖片可隨工具結果轉送給上游（#167）。
- 修正 Antigravity CLI 重播帶簽章的工具結果時，閘道拒絕請求的問題。
- 修正部分 Linux 發行套件在已有用量資料庫時啟動當機的問題。打包前會用現有資料庫驗證閘道能否正常啟動。
- 修正 Antigravity CLI 重新安裝後，原有啟動指令碼只剩空的接入設定區塊時無法中斷連線的問題。
- 修正桌面端 Pi 外掛詳情無法捲動的問題。額度條統一顯示剩餘百分比。

### 致謝

- @ZonzeeLi：回報 Gemini CLI 貼上圖片出錯並提供重現步驟（#167）。
- @sunstrikes：修正 Antigravity CLI 帶簽章的工具結果重播。
- @kevincheng2：排查 Linux 閘道啟動當機並補上發布檢查。
- @Zachary-wW：修正 Antigravity CLI 重新安裝後的中斷連線問題。

## v1.0.0

Codex Mixin 迎來首個正式版本。macOS、Windows 和 Linux 現在共用一套桌面控制台，可以管理模型、路由、閘道和 Agent 接入。

### 新增功能

- **統一的桌面控制台**。新版桌面以 GPUI 重寫。側邊欄集中顯示模型與服務、Agent 接入、用量、上下文和路由。用量頁可追蹤請求和工具呼叫，路由頁可查看請求轉發路徑。
- **Windows ARM64 和 Linux 桌面版**。Windows ARM64 提供安裝包和可攜式 ZIP，Linux 提供 x86_64 與 ARM64 桌面包，解壓縮後執行 `./install.sh` 即可加入應用程式啟動器。Linux 命令列版和 Web 控制台繼續可用。
- **桌面應用程式更新**。新版桌面定期檢查更新。確認下載和重新啟動後，應用程式驗證 Ed25519 簽章並套用更新。

### 體驗改善

- 服務供應商在背景發現新模型或偵測到模型下架後，開啟的「模型與服務」頁面會自動同步，並透過系統通知顯示變更。
- 選單列和系統匣面板直接顯示服務供應商配額。模型清單可編輯上下文視窗，模型選擇和 Agent 升級會顯示更明確的狀態。
- 官方帳號的串流請求可重複使用上游 Responses WebSocket 連線。

### 問題修正

- 修正 macOS 登入和重新開啟桌面應用程式時，已設定的閘道可能未啟動的問題。
- 改善 Windows 從舊版升級時的閘道恢復與登入啟動移轉。舊的排程工作受權限保護時，可選擇在目前工作階段啟動閘道。
- 修正官方帳號 WebSocket 續接時遺失協作工具的問題，以及部分 Codex Desktop 分支工作階段無法恢復壓縮上下文的問題。

### 從 0.8.x 升級

- macOS 可使用舊版應用程式內更新，也可下載相應架構的 DMG。Windows 請下載相應架構的安裝包，或解壓縮新版可攜式 ZIP 後執行 `Codex Mixin.exe`。新版會繼續使用現有的服務供應商和路由設定。

### 致謝

- 感謝 @LianshengLi 修正官方 OAuth WebSocket 續接時遺失協作工具的問題。

## v0.8.7

### 體驗最佳化

- **Codex 預設模型隨清單更新**：接入時保留使用者指定的模型或仍可用的現有模型。需要為官方帳號選擇新的預設模型時，優先使用官方清單中的第一個可見模型（#144）。
- **用戶端相容性改進**：Antigravity 個人與企業帳號請求使用本機 CLI 版本；Claude Desktop 依模型系列與版本顯示對應的推理強度選項，支援 Claude Fable（#144）。

### BUG 修復

- 修正 Codex 多代理會話重播已儲存的明文協作呼叫時，閘道誤報 `collaboration compatibility namespace is already in use`（HTTP 400）的問題。升級後，受此問題影響的舊會話可直接繼續，無需建立新會話或清除歷史記錄（#148）。
- 修正上游下架模型後，引用該模型的路由阻礙整個服務商模型清單更新的問題。現在更新可正常完成，只停用受影響的路由，並在 CLI 中列出缺少的模型；恢復或替換模型後可重新啟用（#143、#145）。
- 修正 Windows 上 DUCX 會話目錄較大時，查詢服務商清單或閘道狀態可能逾時的問題。讀寫設定不再改寫共用目錄的權限，以保留 DUCX 沙箱帳號原有的權限；寫入時仍保護設定檔和鎖定檔（#149）。
- 修正 macOS 上閘道監聽 IPv6 時複製的連線位址無法使用，以及 ZCode 接入時沒有保留模型設定的最大輸出 token 數的問題（#144）。

### 致謝

- @Veltharis-x：提供舊協作會話回傳 400 的重現方式與初版修正（#147）。
- @kevincheng2：回報並修正模型下架阻礙清單更新的問題（#143、#145）。
- @rentuturentutu：排查並修正 Windows 服務商查詢逾時的問題（#149）。

## v0.8.6

### 特性新增

- **多個 OAuth 帳號**：同一服務商可設定多個獨立帳號，以帳號 ID 區分；各帳號分別維護憑證、模型識別與用量。

### 體驗最佳化

- **補全官方模型清單**：合併訂閱帳號清單與 Codex 公開模型範本；範本已有、帳號介面暫未回傳的模型也會顯示。同名模型的上下文資訊優先使用帳號回傳值。模型清單請求會自動讀取本機 Codex CLI 版本，不再依賴寫死的用戶端版本或 GitHub Releases 查詢。

### BUG 修復

- 修正跨服務商多代理協作時，官方協作訊息未在生成前轉換而導致格式錯誤的問題。
- 修正上下文回放遇到分歧時可能遺失既有摘要的問題。
- 修正 DUCX 會話標頭重複產生、快取未共用，以及刷新失敗後退避不足的問題。
- 停止 DUCX carrier 的 app-server 同步精選外掛。

## v0.8.5

### 體驗優化

- **Windows 支援手動新增模型**：在服務商模型清單中輸入模型 ID，即可新增並選取清單中未發現的模型（#136）。

### BUG 修正

- 修正 Codex 多代理協作時，混用不同服務商可能因協作訊息被錯誤標記為加密內容，出現 `Encrypted function output content could not be decrypted or decoded` 錯誤的問題。例如主代理使用轉發的 OpenAI 模型、子代理使用非 OpenAI 模型時，訊息現在可以正常傳遞。已儲存在舊對話中的異常訊息不會自動修復（#135）。

### 致謝

- @JaviS-Rei：貢獻跨服務商多代理協作訊息的修正（#135）。

## v0.8.4

### 體驗最佳化

- **用量按用戶端區分**：用量明細新增「用戶端」欄和篩選，每筆回覆記錄發起請求的存取金鑰名稱，可以按金鑰查看各自的用量。
- **Windows 控制台介面統一**：控制台排版、深色模式與模型表格寬度自適應做了統一調整，模型路由流程圖與 macOS 保持一致，模型測速會顯示即時進度。
- **Docker 映像更穩**：映像內建 tini，不再需要 `--init` 或 `init: true`。

### BUG 修復

- 修復外部 API 呼叫（`/v1/chat/completions`、`/v1/responses`、`/v1/messages`）沒有帶會話標頭時，用量頁不統計、上下文頁沒有記錄的問題。現在閘道按首則使用者訊息並結合呼叫端金鑰推導會話，不同金鑰互不混用；無法推導會話的請求歸在「API」會話下計數。開啟上下文引擎後，這類呼叫也會參與上下文管理（#131）。
- 修復原生 Anthropic Messages 上游的直連請求不記錄用量和失敗的問題，包括 413 壓縮圖片重試後的失敗（#131）。
- 修復 Docker 在全新資料卷上首次啟動時，因尚未設定服務商而直接結束的問題（`provider configuration is missing`）。現在面板會保持執行，在面板裡新增第一個服務商後，閘道自動在 8317 連接埠啟動（#132）。
- 修復 Codex 回放歷史時因中繼資料差異導致既有摘要遺失的問題。
- 修復 Windows 開機和升級後閘道沒有恢復執行的問題。

## v0.8.3

### 體驗最佳化

- **Windows 效能大幅最佳化**：閘道狀態、服務商清單、額度重新整理與啟停減少本機等待，系統匣與控制台同步受益。Windows CI 實測，執行狀態查詢由約 1.1 秒降至 25 毫秒，閘道啟停由數秒縮短至約 0.4 秒。

### BUG 修復

- 修復 macOS 點擊「檢查更新」無反應的問題。背景檢查或下載期間會明確提示目前狀態；已下載、等待安裝的更新可直接顯示安裝提示。
- 修復 Windows 閘道已經啟動後，呼叫端仍因輸出管道未結束而持續等待的問題。

## v0.8.2

### 體驗優化

- **移除「手動觸發上報」入口**：macOS 選單列、Windows 設定頁與 Web 面板不再提供手動上報按鈕，用量上報持續自動進行；命令列保留 `report-replay` 供排查使用。
- **macOS「進階」選單移除重複的「模型路由」**：模型路由統一從控制台的「模型路由」頁進入。

### 問題修正

- 修正透過 Codex 使用 Claude Code 訂閱模型時，模型把工具呼叫以 `<invoke name="functions.exec">` 文字原樣輸出、無法真正執行指令的問題。Claude CLI 以安全模式啟動時會忽略 MCP 設定，導致工具從未註冊給模型；現在不再啟用安全模式，隔離仍由嚴格 MCP 設定與空設定來源確保。
- 修正從第三方 Provider 路由切換到官方路由後整輪回傳 400 的問題。Provider 路由為自由格式工具呼叫產生 `fc_` 前綴的 id，而官方介面要求 `ctc_` 前綴；現在新產生的呼叫直接使用 `ctc_`，歷史中既有的 `fc_` 在送往官方時自動改寫（#128）。

### 致謝

- @zzknwafu：回報切到官方路由模型後 custom_tool_call id 前綴導致整輪 400 的問題（#128）。

## v0.8.1

### BUG 修復

- 修復在背景行程群組（如遠端拉起）中啟動控制面板後，面板與其子行程被系統暫停、連接埠無回應的問題。讀取 Claude 登入權杖的 shell 現在獨佔行程群組，不再連帶凍結面板。

## v0.8.0

### 新增功能

- **模型路由**：新增 `auto/<名稱>` 路由入口，所有客戶端共用同一份模型清單。支援三種路由：故障轉移（依序切換備用模型）、模型融合與依時段路由。macOS、Windows 與 Web 面板都可以直接在流程圖上編輯路由，並提供推薦路由一鍵啟用；命令列使用統一的 `route` 子命令管理。
- **ClaudeCode 訂閱接入**：透過官方 Claude CLI 使用 Claude 訂閱額度，模型清單從已登入的 CLI 讀取，額度頁顯示方案剩餘用量。
- **輕量模式**：macOS 選單列與 Windows 系統匣新增「輕量模式」，關閉介面與系統匣、只保留背景閘道，閒置時閘道程序僅佔約 5 MiB 記憶體；重新開啟 Codex Mixin 即可恢復介面。
- **多把存取金鑰**：控制面板新增「存取金鑰」頁，可依名稱建立、檢視和撤銷多把閘道金鑰，新金鑰只顯示一次；命令列對應 `config keys list / create / revoke`。修改後執行中的閘道自動生效，無需重新啟動。
- **英文介面**：Web 面板新增語言切換，預設跟隨瀏覽器語言；Windows 介面跟隨系統語言。
- **更多安裝方式**：支援 Homebrew（命令列與桌面應用程式）與 Docker 映像檔，映像檔同時提供閘道（8317）與控制面板（8318）連接埠。發布檔案附帶 `SHA256SUMS`，`install.sh` 安裝前自動校驗。

### 體驗優化

- **記憶體與儲存大幅瘦身**：上下文改用無損 SQLite 儲存，不再在每輪對話時複製完整歷史，已摘要的原文定期清理；含 UI 介面在內，閒置時約佔 77 MiB，40 個並行請求時約 114 MiB。
- **用量頁可橫向比較**：三端用量頁統一為可比較的卡片與堆疊圖，失敗的回覆也會記錄，可依時段查詢，最多保留 10 萬筆回覆紀錄。
- **供應商排序更直觀**：登入類預設排在最前，API Key 類服務其次，自訂供應商放在最後。
- **中斷 Codex 更乾淨**：中斷接入後，Codex 設定恢復為官方 OpenAI 預設設定。
- **Claude Desktop 模型選擇更準確**：隱藏無法提供服務的官方模型，並補齊模型中繼資料。
- **WorkBuddy、CodeBuddy 細節優化**：模型名稱更短，推理強度預設值與可選檔位與客戶端保持一致。
- **DUCX 用量回報更完整**：補齊 Codex、Claude Code、DSH 與 Grok Build 的用量和技能使用回報，Grok Build 會話依實際模型歸類。

### 問題修正

- 修正故障轉移路由在原模型已達限額時仍不切換的問題。現在原模型輸出前回報任何錯誤（包括在 HTTP 200 串流中回傳的 429），或 30 秒內沒有輸出，都會切到下一個模型；最後一個模型不設逾時，出錯時原樣回傳。
- 修正 DUCX 在背景自動更新、更新不完整導致登入憑證寫錯目錄、認證失敗的問題。Mixin 啟動的所有 DUCX 程序都會禁止自動更新，改為登入時由 Mixin 檢查並升級，同時清理殘留的半完成更新目錄（#119）。
- 修正跨上游切換後壓縮狀態無法回放的問題；關閉上下文管理後，同一會話再次壓縮時也能保留已封存的歷史（#121）。
- 修正 OneAPI 子 Agent fork 歷史後與父會話使用不同上游帳號、回放推理內容解密失敗的問題（#101）。
- 修正 Grok Build 推理強度檔位缺失的問題（#107）。
- 修正 Anthropic 快取輸入未計入、客戶端顯示的上下文用量偏低的問題。
- 修正健康檢查卡住時閘道被誤判為失效、進而被重新啟動的問題。
- 修正閘道上下文提示被 Claude 當作一輪對話的問題。
- 修正 Antigravity 在 `/model` 切換模型後被判定為脫離託管的問題。
- 修正 Windows「文件」資料夾不存在時開機啟動失敗的問題。
- 升級 rustix 至 1.1.6，修正安全公告 RUSTSEC-2026-0486。

### 致謝

- @LianshengLi：貢獻跨上游切換時的壓縮狀態回放修正（#99，已併入 #121）。
- @Oldknife365：貢獻 Grok Build 推理強度檔位支援（#107）。
- @lichuang0816：回報 DUCX 自動更新導致認證失敗的問題，並提供了詳細的排查資訊（#119）。
- @meilingluolingluo：回報 OneAPI 子 Agent 回放推理內容解密失敗的問題（#101）。

## v0.7.7

### 新增功能

- **相容 Codex 新版請求設定**：支援 Responses 請求中的 `configuration_update`，依協定分別套用推理強度與結構化輸出設定；Chat Completions、Anthropic Messages 與 Gemini 上游均可生效。Gemini 端補齊 `responseJsonSchema` 結構化輸出，不支援的格式直接回傳明確錯誤。

### 體驗優化

- **OneAPI 模型名稱更清楚**：統一模型名稱、來源與倍率呈現；WorkBuddy、CodeBuddy 改用客戶端原生 `credits` 欄位，在模型清單右側顯示倍率，名稱中不再拼接倍率文字。
- **模型清單更易讀**：Web 模型清單優先顯示顯示名稱，另起一行顯示模型 ID，便於區分同名模型。
- **Web 選單適應窄螢幕**：選單改用瀏覽器原生彈出層，空間不足時自動翻轉展開方向，完善點擊外部與鍵盤關閉、焦點還原。
- **強化 Windows 互動驗證**：新增原生介面與真實 CLI 聯動檢查，涵蓋供應商、模型、Codex 接入、上下文、用量、Fusion、設定、備份與系統匣等主要流程，打包前必須通過。

### 問題修正

- 修正 Codex 原始設定備份依賴客戶端目錄的問題。備份改為交易式還原紀錄並保存在 Mixin 自有目錄，中斷接入時可還原設定、模型目錄與認證；設定目錄被移動或重建後仍可還原，還原失敗時保留紀錄，避免留下半完成狀態。
- 修正 WorkBuddy 等客戶端首次接入時可能缺少閘道金鑰、導致接入失敗的問題。
- 修正首次安裝時框架客戶端金鑰被判定為空設定、進而遺失已接入客戶端金鑰的問題。
- 修正自訂供應商明確選擇協定後，預設請求路徑仍沿用 Responses、導致 Chat Completions 等請求回傳 404 的問題。
- 修正 Windows 讀取未接入 Agent 的可空接入模式時可能出錯的問題，並將契約驗證收斂到 Codex，不再拒絕原生接入的合法模式。

## v0.7.6

### 新增功能

- **Agent 支援擴展至 50 款**：涵蓋 47 款閘道接入 Agent，以及 Cursor CLI、Copilot CLI、Devin 三款廠商原生接入。
- **跨平台上下文壓縮檢視**：Web、macOS、Windows 均可依對話查看壓縮紀錄，透過訊息類型、數量與摘要呈現壓縮關係，並查看壓縮前後的封存體積變化。
- **持續儲存模型排序**：支援調整並儲存模型順序，改善模型選擇與排序操作。
- **完善 Kiro 支援**：補齊對話管理與額度資訊顯示。
- **Web 支援 DUCX 掃碼登入**：在頁面內顯示登入 QR Code 與即時操作輸出。

### 體驗優化

- **Web 操作狀態更明確**：區分進行中、已完成、失敗、待確認與已取消，清楚呈現各流程的執行結果。
- **完成結果持續可見**：任務結束後，進度視窗保留成功或失敗結果，並明確提示無須繼續等待；後續結果視窗會在關閉進度視窗後顯示。
- **進度視窗更易查看**：完成後自動收合原始日誌，保留展開入口；改善窄螢幕版面與捲動區域，確保狀態與關閉按鈕可見。
- **模型管理更緊湊**：改善三端模型工具列、排序入口和清單互動。
- **上下文預設策略更均衡**：調整預設壓縮門檻與近期內容的原文保留設定。
- **完善使用說明**：更新中英文安裝文件與介面截圖，補充模型管理和上下文壓縮檢視。

### 問題修正

- 修正 DeepSeek reasoning 內容在歷史重播中的相容性問題。
- 修正 Claude thinking 歷史重播與帶簽章思考區塊的分組問題。
- 修正 Claude Desktop 孤立設定殘留與設定清理問題，完善備份及歸屬判斷。
- 修正部分 Agent 生命週期管理與模型選擇問題。
- 修正帳號模型目錄與範本模型清單不一致的問題。
- 統一用量統計與快取計數口徑。
- 修正 Antigravity Business 帳號登入問題。

### 致謝

感謝以下貢獻者的支持：

- [@Primer-Fan](https://github.com/Primer-Fan)：[#86](https://github.com/Edward-lyz/codex-mixin/pull/86)
- [@LianshengLi](https://github.com/LianshengLi)：[#87](https://github.com/Edward-lyz/codex-mixin/pull/87)
- [@clingfei](https://github.com/clingfei)：[#82](https://github.com/Edward-lyz/codex-mixin/pull/82)

## v0.7.5

### 新增功能

- 內建上下文管理引擎，支援長對話自動分段壓縮、原文封存和按需還原，讓 Agent 在同一個對話中持續推進複雜任務，同時盡可能重用快取。支援符合條件的 Codex 和 Claude Code 請求，啟用後可在控制台查看壓縮與快取狀況。
- 新增 Kiro 和 Antigravity Business 供應商接入，可將帳號可用的模型加入 Mixin，在支援的 Agent 中使用。
- Codex 的程式碼審查和對話命名可分別指定模型，依需求與額度為不同任務選擇適合的模型。

### 體驗優化

- 自動發現本機已登入的 Kiro 和個人版 Antigravity 帳號，啟動閘道後即可新增供應商並更新模型清單，減少重複設定和登入。
- 支援讀取 macOS 和 Windows 系統代理，登入、模型探索及額度查詢等請求可沿用現有網路設定。
- 同步 Codex 官方帳號的模型上下文視窗和速度等級，減少模型設定與帳號權益不一致的情況。
- macOS 可在閘道閒置後自動安裝更新；Windows 支援完整應用程式自動更新。
- 改善 Windows 系統匣與控制台的回應速度，開啟視窗、切換頁面、查看額度及管理大量模型更加流暢，儲存模型設定也減少等待。
- 用量明細顯示 Codex 對話名稱；Antigravity 請求新增首字延遲、輸出速度和思考內容統計。

### 問題修正

- 修正接入 Mixin 後 Codex Desktop 部分對話建議無法使用的問題，官方帳號模式下保留建議功能所需的官方身分。
- 修正 DSH 部分桌面安裝和設定檔無法正確接入、同步模型或還原設定的問題。
- 改善 Gemini 協定相容性，修正部分非 Gemini 和 Claude 模型請求失敗，以及部分模型目錄解析和 Web 面板金鑰設定問題。

## v0.7.4

### 功能

- 新增 Web 控制面板，取代 TUI，支援透過瀏覽器管理遠端及無桌面環境。
- Windows 桌面端改用原生 WinUI 3；macOS、Windows 新增控制台，集中管理模型、Agent 和用量。
- 新增逐次回覆與按天彙總的 Token 用量統計，顯示快取命中率、思考 Token、回傳模型、首字延遲及輸出速度；額度支援圓環和條形顯示。
- 新增 Gemini 協定與 Antigravity 支援，涵蓋原生 OAuth、模型探索、額度查詢及 Gemini Google Search（PR #48）。
- 預設建置支援接入的 Agent 從 30 個增至 38 個；新增手動模型能力探測，Codex 接入不再依賴安裝官方 CLI。

### BUG 修復

- 修復 Gemini 指令、工具呼叫及串流回應相容問題，以及模型能力探測誤判和快取更新問題。
- 修復 OpenCode Go 工作階段 Header、OneAPI 模型名稱及閘道更新後自動連接埠綁定問題。
- 修復 macOS 再次開啟應用程式不顯示視窗、標題模糊及額度裁切問題，以及 Windows 控制台頁面切換問題。
- 修復用量時間範圍切換後顯示舊結果，以及回傳模型比對不準確的問題。

### 使用變化

- 閘道與 Web 面板預設監聽所有網路介面，自動連接埠範圍為 8000–9000；僅本機使用時可綁定 `127.0.0.1`。
- 預設允許瀏覽器跨來源存取，可設定 CORS 白名單；入站驗證仍需 `client-auth` 建置。
- 移除「退出並還原原設定」，還原設定請在 Agent 頁面中斷接入。

### 致謝

感謝 @clingfei 提交 Gemini 與 Antigravity 支援（PR #48）；感謝 @cuicheng01 修復 macOS 視窗顯示問題（PR #50）；感謝所有參與驗證和回饋的使用者。

## v0.7.3

### 功能

- 新增 macOS、Windows Agent 管理視窗，支援接入、還原設定、版本檢查及單個或批次升級。
- Agent 管理目錄擴展至 50 個，其中 30 個支援閘道設定接入與還原（PR #46）。
- 新增 Claude Desktop 接入，支援透過本機閘道使用官方 GPT 和自訂模型。
- 新增 `/v1/chat/completions` 入口，支援文字、圖片、工具呼叫、結構化輸出和串流回應。
- 官方模型 context window 覆寫值同步套用到其他既有受管用戶端。
- macOS、Windows 預設啟用登入啟動，並尊重系統中的關閉設定；用戶端認證改為可選 `client-auth` 編譯功能。

### 效能

- 大請求依上游支援情況使用 gzip，閘道回應支援協商壓縮，減少長上下文傳輸量。
- 請求序列化與壓縮移出非同步執行緒，透過暫存檔控制額外記憶體占用。
- 保留模型能力探測快取，避免重新整理目錄時重複發送付費請求。

### BUG 修復

- 修復 Chat → Responses 遺失推理文字及工具參數缺少串流事件的問題；截斷或格式錯誤的呼叫不再產生可執行的完成事件（#43、#44）。
- 修復 Anthropic 預設輸出預算未正確採用模型宣告上限的問題。
- 修復 Claude Desktop 官方 GPT 請求、模型探索及 Claude.ai 登入相容問題。
- 修復 Windows 權限更新依賴稽核權限、系統匣詳細資訊區域溢位的問題。
- 修復 macOS 從 Finder 啟動時無法找到 Agent CLI、空版本欄位導致清單載入失敗及模型資訊欄位版面問題。
- 修復停止閘道時程序已結束仍回報失敗的問題。

### 致謝

感謝 @Fakaren 提交推理文字與工具呼叫串流問題，並提供重現方式和協定分析；感謝 magpie 與 LobeHub Icons 提供 Agent 圖示資源；感謝所有協助驗證跨平台接入與相容性問題的使用者。

## v0.7.2

### 功能

- 新增實驗性 ECH 代理功能，支援透過 ECH 代理使用反代 IP 存取官方 GPT（適用於無代理軟體場景提升存取穩定程度）
- 官方模型目錄直接同步，不依賴 Codex 更新
- 支援停止閘道前恢復 Codex、Claude Code、DSH、OpenCode 和 Pi 設定；macOS、Windows 和 TUI 支援「退出並恢復原配置」。

### 效能

- 模型目錄使用 `ETag` / `Last-Modified`，減少重複下載。
- 停用的 Provider 和已宣告能力的模型不再執行付費探測。
- 模型同步移出閘道啟動流程；macOS 健康檢查不再重複啟動 `codex-status`。

### BUG 修正

- DUCX 取得驗證資訊不再建立可上報的模型回合。
- 修正 Codex 狀態異常時閘道無法安全啟動或停止的問題。
- 修正 Windows 路徑、PowerShell hook、私有 ACL，以及更新後使用舊 CLI 重啟閘道的問題。
- 修正 Anthropic 輸出上限不相容及模型級 `api_path` 未生效的問題；支援識別百度 OneAPI 的 `maximum output length` 錯誤並按實際上限重試。
- 修正百度 OneAPI 的 GLM-5.3 請求因 `metadata.session_id` 導致 400 的問題，改用 `metadata.user_id` 維持 session affinity。

### 致謝

感謝 @DearTransH、@WuHao 參與 Codex 閘道保護和 macOS 切換流程的實作；感謝 @Oldknife365 提交百度 OneAPI / GLM-5.3 相容修正（PR #42）；感謝所有協助驗證 ECH、模型目錄、Windows 和 DUCX 問題的使用者。

## v0.7.1

### 功能新增

- 新增按模型持久化 context window 覆蓋值，macOS、TUI 與 Windows 設定頁可查看、編輯、恢復，並在模型移除後清理失效覆蓋值
- 改進 ChatGPT 內建 `codex-cli` 的尋找與模型目錄安裝，兼容新版桌面端的 bundled CLI 佈局

### 效能優化

- 能力探測請求重用 Provider session affinity，減少探測與實際請求之間的路由差異
- 改進 hosted web search 能力識別，按 Provider 與模型實際能力生成目錄資訊

### BUG 修正

- 修正 OpenAI Chat Completions 工具參數未驗證就轉發的問題，提前拒絕無效 JSON Schema
- 修正官方模型 agent message 原生封套被錯誤改寫的問題，並在官方上游拒絕 opaque 內容時按相容邊界重試明文訊息
- 修正 Anthropic `anthropic-beta` 請求標頭未轉發的問題
- 修正 custom-only 使用者升級後桌面端無法封存本機工作階段的問題：啟動時自動將 Mixin 管理的舊 `bedrockApiKey` 佔位驗證遷移為桌面端可識別的 `apikey`
- 修正 Anthropic 請求未傳 `max_output_tokens` 時預設輸出上限過低的問題，預設預算提升至 512K，明確請求上限維持不變

### 致謝

感謝 @Primer-Fan 持續修正官方模型訊息封套相容問題；感謝 @aklgu 與 @mimo-a 提交長輸出及桌面端封存問題，並提供可重現的診斷資訊。

## v0.7.0

### 功能新增

- 新增 Windows 桌面端：閘道與 CLI 原生支援 Windows，桌面殼涵蓋系統匣、供應商設定、Fusion 與客戶端整合，交付標準安裝程式與可攜 zip
- 新增可攜設定備份：把供應商設定與憑證匯出成僅目前使用者可讀的 Base64 檔案，CLI 與桌面端都能驗證並原子匯入
- 閘道預設連接埠改為動態分配：首次啟動佔用回環臨時連接埠，不再假設 8787，並持久化該端點以維持客戶端連線穩定
- macOS 供應商設定頁顯示每個供應商最近一次模型重新整理時間
- macOS Dock 圖示跟隨系統外觀切換，不需重新啟動

### 效能最佳化

- 自訂模型 v2 compaction 觸發在本機處理，不再轉發上游
- DUCX 上報丟棄過期的程式碼上傳事件，失敗記錄只重試一次
- Windows 下的 workspace grep 跳過建置目錄，不再掃描 target / build 樹
- macOS 選單用量面板不再做沒有變化的重排，幾何更新合併到下一輪 run loop

### BUG 修正

- 修正 macOS 選單列 App 反覆重啟：用量面板在選單繪製週期內同步改尺寸觸發 AppKit 重入例外；同時修正面板寬度被系統覆蓋
- 修正 macOS 喚醒後額度不重新整理，以及手動 DUCX 回放估算失敗沒有提示的問題
- 修正跨供應商協作重放：本機 `agent_message` 先具體化再轉發官方，官方 WebSocket error 映射為 `response.failed` 以結束回合
- 修正能力探測重複串接 base path，導致帶路徑前綴的自訂供應商探測失敗
- 修正官方模型目錄快取不同步：成功回應同時寫入 Mixin 與安裝快取，重新整理失敗保留上次快取並只提示一次
- 修正 Codex 設定殘留還原點：目前設定非受管理時封存舊還原點，並依目前設定重建
- 修正 Windows 既有檔案無法原子替換，以及 CLI 啟動堆疊不足（PE 預設 1 MiB，改為 8 MiB）
- 修正 Windows 受管理 DUCX 安裝：大檔分塊重試下載、下載完整驗證、從乾淨暫存目錄啟用，並在設定驗證需要時按需安裝官方 Codex CLI

### 致謝

Windows 桌面端從社群 PR 起步，v0.7.0 有 3 位開發者貢獻了程式碼：

- @yz-30 提交 Windows 支援基線，涵蓋閘道、CLI、Flutter UI 與打包腳本（PR #27）
- @Corey-Wang 修正 macOS 選單用量面板在選單繪製週期內改尺寸引發 AppKit 重入、App 反覆重啟的問題（PR #25）
- @LianshengLi 修正 macOS 喚醒後額度不重新整理（PR #26），並回報跨供應商協作重放無法結束回合的問題（#24）

同時感謝 @zzknwafu、@tugang-baidu 等提交 issue 的同學，重現步驟與日誌是定位問題的依據。

## v0.6.1

### 功能新增

- 自訂模型支援本機確定性 `compact`，保留最近對話文字並產生加密的本機 continuation checkpoint
- 官方模型目錄安裝與重新整理流程同步維護本機快取，並保留使用者的模型選擇

### 效能優化

- `models.dev` 目錄改為跨 Provider 共用程序內快取，並使用本機持久化快取與 `ETag` / `Last-Modified` 條件請求
- 遠端目錄最多每 3 小時檢查一次，未變更時不下載完整目錄；重新整理失敗時重用舊快取並延遲重試
- 自訂模型 `compact` 不再呼叫上游模型產生摘要，減少網路請求、等待時間和 token 消耗

### BUG 修正

- 修正上游確定性 4xx 被改寫為通用 502 的問題，保留原始 status、`Content-Type` 和錯誤正文
- 修正 DeepSeek 等 Provider 重播缺少 `call_id` 的 named `function_call_output` 導致請求失敗的問題
- 修正 Anthropic 工具 schema 頂層 `oneOf`、`anyOf`、`allOf` 導致請求被拒的問題
- 修正官方模型重播其他 Provider 的 reasoning history 導致請求失敗的問題
- 修正超過 16 MiB 的 Responses WebSocket 請求被拒絕的問題
- 修正 DSH 0.1.5+ 憑據格式遷移、執行中金鑰重新整理，以及 macOS gateway 啟動等待過短的問題
- 修正 OpenCode reporting plugin 在新版 Bun 中因 stdin 參數格式錯誤導致 prompt 提交失敗的問題
- 修正 macOS 26 下 Provider picker 寬度、ImageGen 連接埠和測速完成後進度列顯示問題

## v0.6.0

- 新增 Provider 模型自動同步：背景每 30 秒輪詢各 Provider 的模型增刪、自動探測新增模型能力，並在 macOS 發送帶應用程式圖示的變更通知
- 新增 Fusion 時間輪換模式，依時間區段把請求路由到不同模型，重疊時段會被拒絕
- macOS 將「供應商設定」與「模型測速」合併為「模型與服務」工作台，統一選取對象、草稿套用與問題處理入口
- 自訂 Provider 可接管 `codex-auto-review` 輔助上游並依 Provider 指定模型；未設定輔助上游時仍走官方模型與官方額度
- 模型能力改為自動探索：能力來自上游宣告、models.dev 或實測探測，不再預設寬鬆值；自訂 Provider 的工具中繼資料依實際能力產生
- 能力探測只請求已設定的 Provider 端點，且只在能力未知時執行，取消 7 天到期重探，減少多餘上游請求
- 修正自訂 Provider 帶候選模型清單時的協定與端點探測錯誤，以及過期探測結果仍被採用的問題
- 修正 Baidu 預設路由，以及 Anthropic Messages 忽略模型層級 `api_path` 的問題
- 修正客戶端金鑰同步掛在全域命令分派上導致無關命令失敗的問題，`doctor` 新增 `codex_client_key` 檢查
- 修正 `provider add` / `provider update` 提交後階段失敗的錯誤提示，改為「設定已儲存，但 <階段> 失敗」
- 修正受管理的 Codex 設定重複寫入 header、`base_url` 未更新，以及 custom-only 模式殘留 `forced_login_method` 的問題
- 修正 TUI 自訂 Provider 不顯示 API Key、macOS 工具視窗透明異常
- 修正測速將 reasoning-only 與截斷回應判為失敗的問題，並補齊 Responses 工具探測缺少的 `type` 欄位
- 自訂模型 compact 改為本機確定性裁剪，保留最近的對話文字並移除工具參數、工具輸出、reasoning 與圖片，不再依賴上游模型呼叫摘要工具
- 修正「模型與服務」測速結束後進度列仍停留在介面的問題，只在任務執行期間顯示進度

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v1.0.11

### Highlights

- **Gateway Models** on desktop lets you search across providers by name or ID, check context windows and capabilities, and copy the exact model ID your client needs. Use `models` in the CLI to inspect saved selections or `GET /v1/models/{id}` to look up one visible model.
- **Custom models support non-streaming Responses.** Omit `stream` or set it to `false` to receive a single JSON response. Messages clients can estimate input tokens locally with `/v1/messages/count_tokens`. Gemini clients can request structured output using JSON Schema.
- **Codex can discover MCP tools on demand.** The gateway can bridge tool discovery for Messages models with verified function support. Named failover and scheduled routes advertise discovery only when every member supports it natively or through the bridge. Upgrades correct managed catalogs automatically and preserve the existing catalog migration API and its behavior.
- **Desktop and Web** let you find agents by name, ID, or alias. In the Web panel, choose whether to keep your OpenAI account alongside custom models or use custom models only before connecting Codex. When you return from Models & Services, the route editor refreshes the model picker and keeps your unsaved draft.
- **Usage details** show cache writes and explain each reply’s estimated cost. On desktop, filter by **Unpriced** to find metered replies with no estimate. For an unpriced relay route, Mixin tries the price of the model the upstream actually reported. Desktop and Web show the sample behind the cache hit rate.
- **OpenCode Go** can use your existing API key to show remaining allowances and available reset times for the five-hour, weekly, and monthly windows. Setups with a workspace ID and cookie continue to use dashboard billing.
- **Gateway diagnostics** identify the provider, model, error category, and next step for a failed attempt, even when a fallback succeeds. These entries omit the raw upstream error. `doctor` reports upstream TLS trust failures and active proxy settings separately.

### Fixes

- **First-run Docker setup** now lets you authenticate in the Web panel and add your first provider on an empty data volume. Once you save a valid configuration, the container retries gateway startup automatically. This fixes the HTTP 502 that blocked setup (#358, #359).
- **Conversation history** survives gateway restarts, instruction changes, and repeated questions. If `previous_response_id` is unknown and the client sends only a delta, both regular and compact requests preserve the archive and return HTTP 400. Resend the full history starting with the original question.
- **Streaming clients** receive a failure or truncation signal when a stream breaks, an upstream reports an error, or a Claude context window fills up. Protocol translation respects the functions allowed for the current turn and keeps parallel tool results together before screenshots and resize notices. Explicit `original` image requests preserve the source image.
- **Claude Code** connections and disconnects respect `CLAUDE_CONFIG_DIR`, keeping personal and work settings separate. Fixed HTTP 400 errors during DeepSeek Harness compaction with some reasoning models.
- **Fusion and scheduled routes** accept flat model IDs. Hosted web search follows the provider and model selected for each attempt. Concurrent failures during one Fusion model’s cooldown preserve the original recovery time.
- **Usage reports** apply provider filters correctly, deduplicate matching local and gateway Codex replies, and include Gemini thought tokens even when candidate counts are missing. Improved New API plan, Sub2API wallet, Claude, and AGY readings distinguish remaining funds, spending, and missing data.
- **Configuration exports** check import limits before replacing a usable backup. Fixed simultaneous starts leaving multiple gateways running and an unrelated service on a reused port appearing as a healthy gateway.
- **Plugin marketplace downloads** retry once through the GitHub API for the same repository, ref, and path when GitHub Raw encounters connection failures, timeouts, HTTP 408, or 5xx responses. Failed update downloads identify the source and stage while preserving the existing installation and approval. Changing the source of a plugin with the same ID requires confirmation.
- **Linux notifications** now use `zbus` 6.9.0 to address [RUSTSEC-2026-0724](https://github.com/RustSec/advisory-db/blob/main/crates/zbus/RUSTSEC-2026-0724.md). Updated `pin-project-lite` from the yanked 0.2.17 release to 0.2.19.

### Upgrade notes

- For a 30-day traffic series, use `codex-mixin --no-tui usage --series --window 30d`. The CLI treats `--series` and `--days` as mutually exclusive, and usage endpoints report unsupported filters.

Thanks to @Allen-Bayern for upstream TLS diagnostics (#354), @BlackSmithM for plugin marketplace download improvements (#255), and @changdazhou for the DeepSeek Harness compaction fix (#258).

## v1.0.10

### Highlights

- **AGY effort folding and prompt cache improvements**: Folds effort-suffixed AGY directory entries into base models and clamps requested effort to the nearest supported level; warms prompt caches through the resident CLI session when available; waits for the CLI's own retry on transient upstream errors to preserve sessions and caches; supports inline images in both user messages and tool results.
- **Bounded context archive**: Caps the active context archive at 500 MB with automatic reclamation and retires manual tuning controls.
- **Pi Roam support**: Adds Pi Roam client discovery and default server integration.
- **Faster Fusion reviews**: Prefetches `git status` and `git diff` before Critique reviews, requires blocking findings to anchor in observed source or diff lines, short-circuits unanimous approvals directly to the root draft, and preserves repair state across unrelated model discovery reloads.

### Fixes

- **Fusion V2 compaction**: Keeps Fusion V2 compaction local when using a native-capable final model and validates compaction items before expanding archived checkpoints so invalid requests do not mutate the session archive (#254).
- **AGY stability and compatibility**: Fixes folded model variant flags, session resets when subagent messages arrive alongside tool results, variable-width call ID preservation, proactive access token refresh, model ID preservation during framework scrubbing, and replay text matching.
- **Gemini tool cache**: Keeps `tool_search` results out of the cached tool declaration list.
- **Usage reporting**: Prevents a non-ASCII char-boundary panic in `strip_context_suffix`.

Thanks to @jjacell for fixing Fusion V2 compaction.

## v1.0.9

This release expands Plugin API 1.1, improves AGY integration and multi-step Fusion tasks, and keeps Mixin in sync with the active Codex App account.

### Highlights

- **Plugin API 1.1**: Adds model mapping, failover, account rotation, scheduled check-ins, MCP, search, and plugin pages while retaining API 1.0 compatibility. New capabilities require the corresponding plugin declarations and grants.
- **AGY provider improvements**: Improves how Mixin handles risk-control factors when AGY is used as a model provider. With AGY connected through Mixin, any agent harness can use it without exposing its original fingerprint.
- **Multi-step Fusion tasks**: Cascade and Critique review actual edits and command output before the final answer. They can call tools again to fix problems found during review.
- **Codex App account sync**: Mixin tracks and labels the active Codex App account. Switching accounts in the Codex App now updates Mixin and fixes an issue where accounts could disappear after a switch. OpenAI accounts managed by Mixin retain their own credentials.

### Fixes

- Fixed Kiro inference and capability probes being rejected when client identification was missing.
- Fixed detection of versioned WorkBuddy installations on Windows.
- When Alma is not running, Mixin now asks you to open it and try again.

Thanks to @zpan26 for the Kiro fix and @BlackSmithM for fixing WorkBuddy detection.

## v1.0.8

Windows and Linux desktop builds now default to Zed's upstream GPUI backend to fix Windows UI freezes after minimizing or hiding the window, and Mixin now supports relocating its encrypted state directory from both the CLI and desktop console.

### New features

- **Encrypted state relocation**: Relocate Mixin's encrypted state directory from the CLI or desktop console with writer-lock serialization, recovery copies, and interrupted-switch recovery.
- **Grok Build support**: Distinguish Grok Build CLI from Cursor and Private Inference, harden discovery, and unify desktop product icons.

### Fixes

- **Windows desktop UI freeze**: Default Windows and Linux desktop builds to Zed's upstream GPUI backend (`gpui 0.3.0`), avoiding the `gpui-fast-windows 0.1.23` lost VSync frame-wakeup regression when a window is hidden, minimized, or cloaked. macOS remains on `gpui-fast` to retain the AccessKit KVO teardown fix, and `--features gpui-fast` remains available as an opt-in build feature.
- **Agent disconnect reliability**: Allow disconnecting agents when target config files have been removed (such as an uninstalled VS Code) or after FreeHand switches models, while preserving user-edited fields on restore.
- **Routing and failover**: Route missing model slots through the existing failover policy and preserve encoded failover routes and explicit official fallback bindings.

## v1.0.7

Plugins can now request access to request processing, usage reports, and dedicated console pages. Gemini and Antigravity requests also preserve images returned by tools.

### New features

- **Plugin API 1.1**: Plugins can declare capabilities such as observing streamed responses, producing reports, and opening dedicated console pages. Rewriting requests requires explicit permission. API 1.0 remains the compatibility baseline. See the [plugin API](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-api.md) and [extensions guide](https://github.com/Edward-lyz/codex-mixin/blob/v1.0.7/docs/plugin-extensions.md).
- **Plugin installation and permissions**: The console shows the installed version or the version selected by the host. Confirmation shows required provider and scheduled-task network access; extra access, such as authentication or credentials, remains opt-in.
- **Interactive website demos**: The [project site](https://mixin.edwardlyz.top/) now lets you preview model setup, agent connections, and routing in English and Chinese.

### Fixes

- Fixed missing inline tool-result images in Gemini and Antigravity requests and improved handling of tool-result references and display names. ([#236](https://github.com/Edward-lyz/codex-mixin/pull/236))
- Fixed Codex chat title generation when a required request policy is active. The title request can carry upstream-issued encrypted reasoning without relaxing checks on other uninspectable payloads.

### Upgrade notes

- The model-fingerprint plugin history migrates automatically only when Mixin verifies that the old and new installations come from the same source. If the source cannot be verified, the old history stays in place and the new panel does not import it automatically.

### Thanks

- Thanks to everyone who reported and helped verify the Gemini and Antigravity tool-result fixes.

## v1.0.6

You can now check past usage for Codex, Claude Code, and Antigravity CLI in Mixin even if you never connected them to the gateway. You can also pin one quota next to the menu bar icon. Long reasoning and output streams no longer cut out at the ten-minute mark.

### New features

- **Local session usage.** Enable “Include local sessions” under Usage → Requests to see how many tokens each Agent used over the last seven days. When Mixin can match a local entry to a gateway request, it shows only the gateway record. Local entries don’t count toward gateway costs or subscription quotas.
- **Pin a quota.** Choose “Show in menu bar or tray” on a quota card to see how much you have left without opening the console. Mixin remembers your choice across restarts.
- **Persistent for custom GPT models.** If the upstream model ID exactly matches an official catalog entry with Persistent support, you can select Persistent on the provider-suffixed model with the same per-turn time budget. You don’t need to select the official model as well. ([#230](https://github.com/Edward-lyz/codex-mixin/pull/230))

### Improvements

- **Request history.** The desktop app now renders only the rows you can see as you scroll. In a macOS benchmark with 200 requests, median repaint time fell from 6.63 ms to 0.58 ms. Usage queries in the Web panel and CLI also do less duplicate work and use less memory. ([#225](https://github.com/Edward-lyz/codex-mixin/pull/225))
- **macOS console.** Reopen the console within 10 seconds to reuse the same window. Otherwise, Mixin releases the window’s resources after 10 seconds. ([#234](https://github.com/Edward-lyz/codex-mixin/pull/234))
- **Model fusion.** Fusion now uses tool results to decide when to review a change. It can skip a simple file read and prioritize review when a test fails after an edit in the same turn.
- **Model output limits.** If neither the provider nor an exact catalog match supplies a limit, Mixin uses the most common limit other providers set for the same model. ([#232](https://github.com/Edward-lyz/codex-mixin/pull/232))
- **New website.** Two illustrated guides cover [using custom models in Codex Desktop](https://mixin.edwardlyz.top/guides/codex-desktop-custom-models/) and [connecting Claude Code to an OpenAI-compatible API](https://mixin.edwardlyz.top/guides/claude-code-openai-api/).

### Bug fixes

- Fixed a 600-second cutoff for custom HTTP Responses streams that were still receiving data. Requests now finish at the terminal event without waiting for the upstream connection to close. ([#226](https://github.com/Edward-lyz/codex-mixin/issues/226), [#227](https://github.com/Edward-lyz/codex-mixin/pull/227), [#228](https://github.com/Edward-lyz/codex-mixin/pull/228))
- Fixed a configuration error in Codex after changing the default provider. Mixin preserves your settings during migration and reports conflicts with the built-in `openai` provider instead of overwriting them. ([#231](https://github.com/Edward-lyz/codex-mixin/issues/231), [#233](https://github.com/Edward-lyz/codex-mixin/pull/233))
- Fixed Anthropic rejecting parallel tool results when images or documents appeared between them. Mixin now sends all results together, followed by the images and documents. ([#224](https://github.com/Edward-lyz/codex-mixin/issues/224), [#223](https://github.com/Edward-lyz/codex-mixin/pull/223))
- Tool calls received in a Responses stream now carry over to the next turn even when the final event omits them.

### Thanks

- Thanks to @henrymeihao for bringing Persistent and its time budget to custom GPT models, and to @LucasandElliot for reporting and fixing the ordering of parallel tool results for Anthropic.
- Thanks to @JaviS-Rei for tracking down the 600-second cutoff, @NJCR0051 for reporting the Codex default provider conflict, and @longhun12346 for sharing reproduction steps for the MiniMax-M4 output budget issue.

## v1.0.5

Refreshing the model catalog no longer interrupts new connections or starts capability tests in the background. This version also adds per-turn Fusion routing and redesigned Routing and Plugins pages.

### New features

- **Model fusion: Mixin adopts the orchestration approach recently published for GitHub Copilot Fusion.** Mixin chooses a strategy for each turn. A single model can handle a simple request directly. When needed, a fast model drafts a response before Mixin decides whether to escalate, or the main model drafts and other models review. Choose Standard, High, or Max per route without switching models manually in the same session. [GitHub’s Copilot Fusion post](https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/) · [Mixin implementation #212](https://github.com/Edward-lyz/codex-mixin/pull/212)
- **Redesigned Routing and Plugins pages.** Desktop and the Web panel share light and dark themes. You can see how Fusion, failover, and scheduled routes work, and plugin management is easier to find. ([#215](https://github.com/Edward-lyz/codex-mixin/pull/215))
- **On-demand MCP tool discovery for more custom models.** On compatible routes that support function calling but not native tool search, the gateway translates the request. The Codex client still discovers and runs the tools. ([#214](https://github.com/Edward-lyz/codex-mixin/pull/214))

### Improvements

- **Refreshing the catalog uses no inference quota.** Startup, catalog refreshes, and model selection read only metadata and existing results. You can still run a capability test explicitly; the interface warns that it may incur charges. ([#214](https://github.com/Edward-lyz/codex-mixin/pull/214))
- **Closing a macOS window still frees its resources.** The menu panel and console do not need to stay in memory to avoid the crash. ([#218](https://github.com/Edward-lyz/codex-mixin/pull/218))

### Bug fixes

- New connections are no longer refused during a hot reload. When the listen address is unchanged, existing streams continue and new requests immediately use the validated configuration. An invalid configuration leaves the last good one in place. ([#219](https://github.com/Edward-lyz/codex-mixin/pull/219))
- Updated the macOS desktop dependencies to fix a crash that could make the menu bar process quit after closing a window. The background gateway still runs independently. ([#213](https://github.com/Edward-lyz/codex-mixin/issues/213), [#218](https://github.com/Edward-lyz/codex-mixin/pull/218))
- Upstream WebSocket connections now work through authenticated HTTPS proxies over an encrypted proxy tunnel. ([#216](https://github.com/Edward-lyz/codex-mixin/issues/216), [#217](https://github.com/Edward-lyz/codex-mixin/pull/217))

### Thanks

- Thanks to @erhuosy-jpg for the macOS menu bar crash stack and reproduction steps, to @Primer-Fan for fixing authenticated HTTPS proxy support, and to everyone who shared logs or helped verify long-stream disconnects.

## v1.0.4

Mixin now has its first stable plugin API. Providers and agent integrations can ship as plugins without waiting for a new host release.

### New features

- **Native plugins and marketplace.** Plugin API 1.0 checks required capabilities and grants at install time. Experimental plugins still work, and upgrades do not grant new permissions automatically. Manage plugins in Desktop, the Web panel, or the CLI.
- **Named accounts and new clients.** Add separate named OpenAI and Claude Code accounts and select one by its model suffix without changing the default login. FreeHand and CrommaCode are now supported.
- **Two bundled agent skills.** `mixin-troubleshooting` traces a failed request through the gateway; `mixin-plugin-development` includes a runnable plugin example. Copy the relevant directory into your agent's skills folder or point it to the packaged `SKILL.md`. Neither skill is enabled automatically.

### Improvements

- **Lower idle memory use.** Loading the model catalog takes fewer copies, and warmup requests and several caches now have size limits. Idle plugin processes are reclaimed. On macOS, closing the console or panel releases its window resources.
- **Less work on the gateway path.** Usage records are written to SQLite in batches, streamed SSE responses are parsed incrementally, and the Web panel reads status, providers, and usage in parallel.
- **Fallback recovery.** A route briefly prefers its fallback only after the primary has a temporary failure and the fallback completes a response. When the hold expires, one real request retries the primary; other concurrent requests need not probe it too (#201).

### Bug fixes

- Fix system instructions causing HTTP 400 when AGY calls an official GPT model through the Gemini endpoint (#195), and fix the next turn failing to resume after Codex Desktop compacts a session (#171, #179).
- Fix the managed reporting plugin preventing OpenCode 2 sessions from starting (#189), and missing cached-token counts in streamed OpenAI Chat usage (#199).
- When WorkBuddy has both a static key and a browser login, a failed renewal no longer blocks a request signed with the static key. Requests using browser credentials still refresh as needed. This requires a plugin version that supports credential selection (#208).

### Upgrade notes

- The old Pi plugin bridge has been removed; the Pi client still works with `connect pi`. Migration to config v4 disables routes that reference removed providers. The first write saves a `*.v4-migration.backup` beside the config. Restore it if you return to an older host.

### Thanks

- Thanks to @co0l1ce for fixing Gemini system instruction forwarding (#195), @Allen-Bayern for fixing OpenCode 2 plugin loading (#189), and @qcy615 for restoring the WebSocket proxy after ECH fallback (#181).
- Thanks to @BlackSmithM for the CrommaCode integration and DUCX install-link repair (#172, #173), @JaviS-Rei for requesting FreeHand support (#190), and @xujianle for reporting the Windows Codex Desktop compaction issue (#171). Thanks also to everyone who shared reproductions, logs, or upgrade feedback.

## v1.0.3

AGY requests now run on the Antigravity CLI system prompt, Anthropic-bound requests carry prompt-cache breakpoints, and two 400 errors are fixed for official models and Claude Desktop screenshots.

### New features

- **AGY runs on the CLI system prompt.** Requests to the AGY provider drop the client system prompt and use the bundled Antigravity CLI prompt (identity, guidelines, and communication style) instead. Mixin's own context instructions stay on an internal side channel, so the wire prompt no longer follows whichever framework the client uses.
- **Anthropic prompt-cache breakpoints.** Requests converted to Anthropic now carry explicit prompt-cache breakpoints (the last client tool, the last system block, and the newest message block, at most three). Client-provided breakpoints are left untouched.

### Improvements

- **Steadier prefix caches.** The per-round context note now appends in the user region so the system block stays byte-identical across rounds, and the Gemini conversion keeps only the leading run of system messages in the system block while later developer messages become user messages. Multi-round sessions reuse far more of the upstream prefix.

### Bug fixes

- Fix official models such as `gpt-6.2-sol` failing with `Unsupported parameter: __mixin_internal_instructions` by stripping gateway bookkeeping before the official path forwards a request.
- Fix strict upstreams, including Claude Desktop, rejecting images nested in tool results with `Extra inputs are not permitted`: tool-result media now travels as sibling blocks in the same user message.

## v1.0.2

Codex Mixin now forwards personal Antigravity and Claude Code requests via official CLI session resume and terminal bridging, adds Pi runtime upgrade and npm registry management, and restores automatic desktop updates.

### New features

- **Personal Antigravity session resume.** Personal OAuth text requests now write prior messages, system instructions, and tool round trips to a temporary session store and resume via the official `agy --resume` CLI; image inputs, standalone Google Search, and explicit generation parameters continue via Gemini HTTP.
- **Pi runtime upgrades and npm registry configuration.** The desktop console and CLI (`codex-mixin plugin upgrade-runtime`, `codex-mixin plugin registry`) now read the installed Pi version, check for updates, support manual and automatic runtime upgrades, and configure the npm download registry.

### Improvements

- **Automatic desktop updates.** Background update checks download new releases automatically and restart to apply them once windows are hidden with no unsaved drafts and the gateway has been idle for 30 minutes.
- **Claude Code session bridge.** Refined tool registration and conversation history resumption for steadier client tool round trips.
- **Legacy config migration and streamlined README.** Retired the `agy-business` preset—existing configs skip it and disable affected routes cleanly—and streamlined the READMEs around CLI resume bridging and Pi plugin marketplace providers.

### Bug fixes

- Fixed Homebrew Cask installation failures on macOS caused by macOS version constraints and formula conflict declarations.
- Fixed Pi status reporting a compile-time constant instead of the actual installed Pi runtime version.

## v1.0.1

Codex Mixin now connects third-party models to the Antigravity desktop app and adds Pi plugin support and desktop usage charts.

### New features

- **Antigravity desktop app.** Connect Antigravity in Agents and restart the app to use Mixin gateway models and routes from its model picker. The catalog reports context windows and output token limits.
- **Pi plugins.** Search for, install, and manage Pi plugins from the desktop console, Web panel, or CLI. Plugins run in an isolated Pi profile. Sign in to a provider and sync its models to use them through the gateway.
- **Usage charts and quota cards.** Switch between traffic and token charts on the same time range. Quota cards show the remaining allowance and time to reset so you can see how quickly you are using it.

### Improvements

- Pi-backed models now report token usage and costs. The desktop console lets you run commands, enter arguments, and see results in plugin details.
- Gemini models support nullable tool parameters and on-demand tool discovery. The gateway reports when a request exceeds 128 function declarations.

### Bug fixes

- Fixed HTTP 400 when pasting images into Gemini CLI. The gateway now forwards the image alongside tool results (#167).
- Fixed Antigravity CLI replay of signed tool results.
- Fixed startup crashes in some Linux packages with an existing usage database. Release builds now check gateway startup with an existing database before packaging.
- Fixed disconnecting Antigravity CLI after a reinstall leaves an empty managed block in the shell startup file.
- Restored scrolling in desktop Pi plugin details. Quota bars now consistently show the percentage remaining.

### Thanks

- @ZonzeeLi for reporting and reproducing the Gemini CLI image error (#167).
- @sunstrikes for fixing signed tool result replay in Antigravity CLI.
- @kevincheng2 for investigating the Linux startup crash and adding the release check.
- @Zachary-wW for fixing Antigravity CLI disconnect after reinstalling.

## v1.0.0

Codex Mixin reaches its first stable release. The same desktop console now manages models, routing, the gateway, and agent integrations across macOS, Windows, and Linux.

### New features

- **Unified desktop console.** The GPUI redesign puts Models & Services, agent integrations, usage, context, and routing in one sidebar. Follow requests and tool calls on the usage page, or trace forwarding on the routing page.
- **Windows ARM64 and Linux desktop builds.** Windows ARM64 gets a setup program and a portable ZIP. Linux gets desktop archives for x86_64 and ARM64. Run `./install.sh` after extracting the archive to add Codex Mixin to your app launcher. The Linux CLI and web panel are still available.
- **Desktop app updates.** The new desktop app checks for updates periodically. When you confirm the download and restart, it verifies the Ed25519 signature and applies the update.

### Improvements

- When a provider's background discovery adds or removes models, the open Models & Services page refreshes automatically and a system notification reports the changes.
- Provider quotas appear in the menu bar and tray panel. You can edit context windows in the model list, and model selection and agent upgrades show clearer status.
- Streaming requests from official accounts can reuse upstream Responses WebSocket connections.

### Fixes

- Fixed a macOS startup issue that could leave a configured gateway stopped after signing in or reopening the desktop app.
- Improved gateway recovery and login startup migration on Windows upgrades. If permissions protect a legacy scheduled task, you can start the gateway for the current session.
- Fixed missing collaboration tools on official-account WebSocket continuations and missing compacted context in some forked Codex Desktop sessions.

### Upgrading from 0.8.x

- On macOS, use the old app's updater or download the DMG for your architecture. On Windows, download the appropriate setup program or extract the new portable ZIP and run `Codex Mixin.exe`. The new app continues to use your existing provider and routing settings.

### Thanks

- Thanks to @LianshengLi for restoring collaboration tools on official OAuth WebSocket continuations.

## v0.8.7

### Improvements

- **Default Codex model follows the catalog**: Setup keeps an explicitly selected model or an existing model that is still available. When an official account needs a new default, Mixin prefers the first visible model in the official catalog (#144).
- **Better client compatibility**: Requests for Antigravity personal and business accounts use the locally installed CLI version. Claude Desktop shows reasoning effort options based on model family and version, including Claude Fable (#144).

### Bug fixes

- Fix the gateway incorrectly returning `collaboration compatibility namespace is already in use` (HTTP 400) when a Codex multi-agent session replays previously saved plaintext collaboration calls. After upgrading, affected sessions can continue without starting a new session or clearing history (#148).
- Fix provider catalog refreshes failing when a model route references a model that the upstream provider has removed. Refreshes now complete, only affected routes are disabled, and the CLI lists the missing models. You can re-enable a route after restoring or replacing those models (#143, #145).
- Fix possible timeouts when querying the provider list or gateway status on Windows with a large DUCX session directory. Config reads and writes leave permissions on the shared directory alone, preserving existing DUCX sandbox access. Writes still protect the config files and lock file (#149).
- Fix macOS copying an unusable connection address when the gateway listens on IPv6, and fix ZCode setup not preserving a model's configured maximum output tokens (#144).

### Thanks

- @Veltharis-x for reproducing the HTTP 400 in older collaboration sessions and contributing the initial fix (#147).
- @kevincheng2 for reporting and fixing catalog refresh failures after models are removed (#143, #145).
- @rentuturentutu for investigating and fixing provider query timeouts on Windows (#149).

## v0.8.6

### New features

- **Multiple OAuth accounts**: Configure separate accounts for the same provider and distinguish each by ID. Credentials, model slugs, and usage remain scoped to each account.

### Improvements

- **A fuller official model catalog**: Merge the subscription account catalog with the public Codex model template, so template models appear even before the account endpoint returns them. For models in both sources, account context metadata takes precedence. Model catalog requests detect the locally installed Codex CLI version, without a pinned client version or a GitHub Releases lookup.

### Bug fixes

- Fix malformed native collaboration messages when agents use models from different providers by adapting the official payload before generation.
- Fix existing context summaries being lost when replay encounters a divergent history.
- Fix duplicate DUCX session-header minting, share the header cache, and back off failed refreshes.
- Stop the DUCX carrier app-server from syncing curated plugins.

## v0.8.5

### Improvements

- **Manually add models on Windows**: Enter a model ID in a provider's model list to add and select a model that was not discovered (#136).

### Bug fixes

- Fix Codex multi-agent collaboration across providers failing with `Encrypted function output content could not be decrypted or decoded` when collaboration messages are incorrectly marked as encrypted. For example, messages can now be delivered when the main agent uses a forwarded OpenAI model and a sub-agent uses a non-OpenAI model. Invalid messages already saved in older sessions are not repaired automatically (#135).

### Thanks

- @JaviS-Rei for contributing the cross-provider multi-agent collaboration fix (#135).

## v0.8.4

### Improvements

- **Usage by client**: the usage details gain a Client column and filter. Each reply records the name of the access key that sent the request, so usage can be read per key.
- **Consistent Windows console UI**: console typography, dark mode and model table width now adapt consistently, the model routing diagrams match macOS, and model benchmarks show live progress.
- **A steadier Docker image**: the image bundles tini, so `--init` or `init: true` is no longer needed.

### Bug fixes

- Fixed external API calls (`/v1/chat/completions`, `/v1/responses`, `/v1/messages`) without a session header being missing from the usage page and the context page. The gateway now derives a session from the first user message combined with the caller's key, so different keys never share one; requests that cannot yield a session are counted under an "API" session. With the context engine enabled, these calls also take part in context management (#131).
- Fixed direct requests to native Anthropic Messages upstreams not recording usage or failures, including failures after the 413 compressed-image retry (#131).
- Fixed Docker exiting on first start with a fresh data volume because no provider was configured yet (`provider configuration is missing`). The panel now keeps running, and the gateway starts on port 8317 once you add the first provider in the panel (#132).
- Fixed Codex history replay losing existing summaries because of metadata differences.
- Fixed the Windows gateway not coming back after startup or upgrade.

## v0.8.3

### Improvements

- **Much faster Windows operations**: reduce local waits for gateway status, provider lists, quota refreshes, and gateway start/stop, benefiting both the tray and console. In Windows CI measurements, running-status queries dropped from about 1.1 seconds to 25 milliseconds, and gateway start/stop dropped from several seconds to about 0.4 seconds.

### Bug fixes

- Fix macOS “Check for Updates” doing nothing. Manual checks now show a status message during background checks or downloads, and an installation prompt when a downloaded update is waiting to install.
- Fix callers continuing to wait for output pipes to close after the Windows gateway has already started.

## v0.8.2

### Improvements

- **Removed the "manual report" entry**: the macOS menu bar, Windows settings page and Web panel no longer offer a manual report button. Usage reporting keeps running automatically, and the `report-replay` command stays available for troubleshooting.
- **No duplicate "Model Routing" in the macOS "Advanced" menu**: model routing is opened from the Model Routing page of the console only.

### Bug fixes

- Fixed Claude Code subscription models used through Codex printing tool calls as `<invoke name="functions.exec">` text instead of running them. The Claude CLI ignores MCP configuration in safe mode, so the tools were never registered with the model. Safe mode is no longer enabled; isolation still comes from strict MCP configuration and empty setting sources.
- Fixed a whole turn failing with HTTP 400 after switching from a third-party provider route to the official route. Provider routes created `fc_` ids for freeform tool calls while the official API requires `ctc_`. New calls now use `ctc_`, and existing `fc_` ids in history are rewritten when sent to the official route (#128).

### Thanks

- @zzknwafu: reported the 400 caused by custom_tool_call id prefixes after switching to an official route model (#128).

## v0.8.1

### Bug fixes

- Fixed the control panel freezing, with its port unresponsive, when started in a background process group (for example launched remotely). The shell that reads the Claude login token now runs in its own process group, so it can no longer stop the panel.

## v0.8.0

### New features

- **Model routing**: new `auto/<name>` route entries, with one model list shared by every client. Three route types are supported: failover (switch to backup models in order), model fusion, and time-based routing. Routes can be edited directly on their flow diagram in macOS, Windows, and the Web panel, and recommended routes can be enabled in one click. The CLI manages them with the unified `route` subcommand.
- **ClaudeCode subscription**: use your Claude subscription through the official Claude CLI. Models are listed from the signed-in CLI, and the quota page shows the plan's remaining allowance.
- **Lightweight mode**: a new "Lightweight mode" entry in the macOS menu bar and Windows tray closes the UI and tray and keeps only the background gateway, which uses about 5 MiB of memory when idle. Reopen Codex Mixin to bring the UI back.
- **Multiple access keys**: a new "Access keys" page in the control panel creates, lists, and revokes named gateway keys; a new key is shown only once. The CLI equivalent is `config keys list / create / revoke`. Changes apply to the running gateway without a restart.
- **English interface**: the Web panel has a language switch and follows the browser language by default; the Windows UI follows the system language.
- **More ways to install**: Homebrew (CLI and desktop app) and a Docker image that exposes both the gateway (8317) and control panel (8318) ports. Release files ship with `SHA256SUMS`, which `install.sh` verifies before installing.

### Improvements

- **Much lower memory and storage use**: context now uses lossless SQLite storage, no longer copies the whole history on every turn, and expires summarized originals. Including the UI, Mixin uses about 77 MiB when idle and about 114 MiB with 40 concurrent requests.
- **Comparable usage pages**: usage pages on all three surfaces share comparable cards and a stacked chart, record failed replies, support time-window queries, and keep up to 100,000 reply records.
- **Clearer provider order**: sign-in presets come first, API-key services next, and custom providers last.
- **Cleaner Codex disconnect**: disconnecting resets Codex to the official OpenAI configuration.
- **More accurate Claude Desktop model picker**: unservable official models are hidden and model metadata is complete.
- **WorkBuddy and CodeBuddy polish**: shorter model names, and reasoning effort defaults and choices that match the clients.
- **More complete DUCX usage reporting**: usage and skill reports now cover Codex, Claude Code, DSH, and Grok Build, and Grok Build sessions are attributed to their actual models.

### Bug fixes

- Fix failover routes staying on the source model after it hit its usage limit. Any error before output (including a 429 reported inside an HTTP 200 stream), or no output within 30 seconds, now switches to the next model. The last model has no timeout, and its errors are returned as-is.
- Fix DUCX updating itself in the background, where an incomplete update wrote login credentials into the wrong directory and authentication failed. Every DUCX process started by Mixin now has self-update disabled; Mixin checks and upgrades DUCX at login and removes leftover half-finished updates (#119).
- Fix compaction state not replaying after switching upstreams; with context management off, re-compacting the same session now keeps the archived history (#121).
- Fix OneAPI subagents using a different upstream account from the parent after forking history, which made reasoning content fail to decrypt on replay (#101).
- Fix missing Grok Build reasoning effort choices (#107).
- Fix cached Anthropic input not being counted, which made clients show lower context usage.
- Fix a stalled health check marking the gateway as failed and restarting it.
- Fix the gateway context note being treated as a Claude turn.
- Fix Antigravity being considered unmanaged after switching models with `/model`.
- Fix Windows startup failing when the Documents folder does not exist.
- Bump rustix to 1.1.6 for security advisory RUSTSEC-2026-0486.

### Thanks

- @LianshengLi: contributed the compaction replay fix for upstream switches (#99, carried into #121).
- @Oldknife365: contributed Grok Build reasoning effort support (#107).
- @lichuang0816: reported the DUCX self-update authentication failure with detailed diagnostics (#119).
- @meilingluolingluo: reported the OneAPI subagent reasoning decryption failure (#101).

## v0.7.7

### New features

- **Support newer Codex request configuration**: handle `configuration_update` entries in Responses requests and apply reasoning effort and structured output per protocol, so Chat Completions, Anthropic Messages, and Gemini upstreams all honor them. Gemini now forwards `responseJsonSchema` for structured output and rejects unsupported formats with an explicit error.

### Improvements

- **Clearer OneAPI model names**: share model names, sources, and rates across surfaces. WorkBuddy and CodeBuddy now write the native `credits` field so the client's own rate column shows the value instead of embedding the rate in model names.
- **More readable model lists**: the Web model list shows the display name first and the model ID on its own line, so models with similar names stay distinguishable.
- **Web menus on narrow screens**: menus use native browser popovers with automatic flip when space runs out, plus outside-click and keyboard dismissal with focus restoration.
- **Stronger Windows interaction checks**: a native UI and real CLI job covers providers, models, Codex integration, context, usage, Fusion, settings, backup, and tray workflows, and packaging cannot proceed unless it passes.

### Bug fixes

- Fix Codex backup depending on the client directory. Backups are now transactional restore records kept in Mixin's own directory, so disconnecting restores configuration, model catalog, and authentication. Recovery still works after the Codex directory is moved or recreated, and a failed restore keeps its record instead of leaving a half-finished state.
- Fix missing gateway keys on the first WorkBuddy and similar client integrations, which could make the integration fail.
- Fix first-time installation treating framework client keys as an empty configuration and dropping keys of already-connected clients.
- Fix custom providers keeping the inferred Responses endpoint after an explicit protocol was chosen, which returned 404 for Chat Completions requests.
- Fix Windows failing on nullable integration modes for unmanaged agents, and scope that contract assertion to Codex instead of rejecting valid native modes.

## v0.7.6

### New features

- **Expand support to 50 agents**: cover 47 gateway-integrated agents and three vendor-native integrations: Cursor CLI, Copilot CLI, and Devin.
- **Cross-platform context compression views**: inspect compression records by conversation on Web, macOS, and Windows. Message types, counts, and summaries show how content was compressed, alongside changes in archive size before and after compression.
- **Persist model ordering**: adjust and save model order with improved model selection and sorting controls.
- **Improve Kiro support**: complete conversation management and quota information display.
- **DUCX QR login on Web**: display the login QR code and live operation output directly in the panel.

### Improvements

- **Clearer Web operation states**: distinguish running, completed, failed, unconfirmed, and cancelled work so each workflow's result is visible.
- **Keep completion results visible**: the progress dialog retains success or failure results and explicitly says when no further waiting is needed. Follow-up result dialogs appear after the progress dialog is closed.
- **More readable progress dialogs**: collapse raw logs on completion while keeping them available to expand. Improve narrow-screen layouts and scrolling so status and close controls remain visible.
- **More compact model management**: improve model toolbars, sorting controls, and list interactions across all three interfaces.
- **More balanced context defaults**: adjust the default compression threshold and verbatim retention of recent content.
- **Improve documentation**: update Chinese and English installation guides and screenshots, including model management and context compression views.

### Bug fixes

- Fix compatibility issues when replaying DeepSeek reasoning content.
- Fix Claude thinking history replay and grouping of signed thinking blocks.
- Fix orphaned Claude Desktop profiles and configuration cleanup, with improved backup and ownership checks.
- Fix agent lifecycle management and model selection issues.
- Fix inconsistencies between account model catalogs and template model lists.
- Align usage statistics and cache counters.
- Fix Antigravity Business account login.

### Thanks

Thanks to the following contributors for their support:

- [@Primer-Fan](https://github.com/Primer-Fan): [#86](https://github.com/Edward-lyz/codex-mixin/pull/86)
- [@LianshengLi](https://github.com/LianshengLi): [#87](https://github.com/Edward-lyz/codex-mixin/pull/87)
- [@clingfei](https://github.com/clingfei): [#82](https://github.com/Edward-lyz/codex-mixin/pull/82)

## v0.7.5

### New features

- Introduce a context engine that automatically compresses long conversations in segments, archives original content, and restores it on demand. Agents can continue complex work in one conversation while preserving cache reuse where possible. Supported Codex and Claude Code requests can use the engine; compression and cache statistics are available in the console after enabling it.
- Add Kiro and Antigravity Business providers, making models available to your account usable through Mixin with supported agents.
- Select independent models for Codex code reviews and conversation titles, so each task can use a model suited to its needs and quota.

### Improvements

- Discover existing local Kiro and personal Antigravity logins automatically, then add the provider and refresh its models when the gateway starts.
- Read macOS and Windows system proxy settings for login, model discovery, quota queries, and other requests.
- Synchronize model context windows and speed tiers for the official Codex account.
- Automatically install macOS updates when the gateway is idle, and automatically update the complete Windows application.
- Improve Windows tray and console responsiveness when opening the console, navigating, checking quota, managing large model lists, and saving model settings.
- Show Codex conversation titles in usage details, and record first-token latency, output speed, and reasoning information for Antigravity requests.

### Bug fixes

- Fix unavailable Codex Desktop conversation suggestions after connecting Mixin by retaining the official provider identity in official-account mode.
- Fix DSH connection, model synchronization, and configuration restoration for certain desktop installations and profiles.
- Improve Gemini protocol compatibility for non-Gemini and Claude models, and fix some model catalog parsing and Web panel credential configuration issues.

## v0.7.4

### Features

- Add a Web control panel to replace the TUI, with browser access for remote and headless environments.
- Replace the Windows frontend with native WinUI 3; add macOS and Windows consoles for models, Agents, and usage.
- Add per-reply and daily Token usage reports with cache hit ratio, reasoning Tokens, returned model, time to first token, and output speed; support quota rings and bars.
- Add Gemini protocol and Antigravity support, including native OAuth, model discovery, quota queries, and Gemini Google Search (PR #48).
- Increase supported Agent integrations from 30 to 38 in the default build; add manual model capability probes and remove the official CLI installation requirement for Codex integration.

### Bug fixes

- Fix Gemini instruction, tool call, and streaming compatibility, along with incorrect capability probe results and cache updates.
- Fix OpenCode Go session headers, OneAPI model names, and automatic port binding after gateway updates.
- Fix missing windows when reopening the macOS app, blurred headers, clipped quota displays, and Windows console page switching.
- Fix stale results after changing the usage date range and incorrect returned-model matching.

### Behavior changes

- The gateway and Web panel listen on all network interfaces by default, with automatic ports in the 8000–9000 range; bind to `127.0.0.1` for local-only access.
- Browser cross-origin access is allowed by default, with configurable CORS allowlists; inbound authentication still requires a `client-auth` build.
- Remove Quit and Restore Original Config; disconnect the integration on the Agent page to restore configuration.

### Acknowledgements

Thanks to @clingfei for Gemini and Antigravity support (PR #48), @cuicheng01 for the macOS window fix (PR #50), and everyone who tested and reported issues.

## v0.7.3

### Features

- Add Agent management windows on macOS and Windows for connection, configuration restoration, version checks, and individual or batch upgrades.
- Expand the catalog to 50 Agents, with gateway configuration integration and restoration for 30 of them (PR #46).
- Add Claude Desktop integration for official GPT and custom models through the local gateway.
- Add `/v1/chat/completions` with text, images, tool calls, structured output, and streaming responses.
- Apply official model context window overrides to other existing managed clients.
- Enable launch at login by default on macOS and Windows while respecting system disablement; make client authentication an optional `client-auth` build feature.

### Performance

- Use gzip for large requests when supported by the upstream and negotiate gateway response compression to reduce long-context traffic.
- Move request serialization and compression off async runtime threads and use temporary files to control additional memory use.
- Preserve capability probe caches to avoid repeated paid requests during catalog refreshes.

### Bug fixes

- Preserve reasoning text and streamed tool argument events in Chat-to-Responses conversion; truncated or malformed calls no longer produce executable completion events (#43, #44).
- Resolve Anthropic default output budgets from declared model limits.
- Fix Claude Desktop official GPT requests, model discovery, and Claude.ai sign-in compatibility.
- Fix Windows permission updates requiring audit privileges and overflowing tray details.
- Fix Agent CLI discovery when the macOS app starts from Finder, list loading with null version fields, and model metadata column layout.
- Fix gateway shutdown reporting failure when the process has already exited.

### Thanks

Thanks to @Fakaren for reporting reasoning text and streamed tool call issues with reproductions and protocol analysis; to magpie and LobeHub Icons for Agent logo assets; and to everyone who helped validate cross-platform integration and compatibility.

## v0.7.2

### Features

- Add experimental ECH proxy access for official GPT through a relay IP, improving access stability where proxy software is unavailable
- Sync the official model catalog directly without relying on Codex updates
- Restore Codex, Claude Code, DSH, OpenCode, and Pi configuration before stopping the gateway; macOS, Windows, and the TUI support “Quit and restore original configuration”

### Performance

- Use `ETag` / `Last-Modified` for model catalogs to reduce repeated downloads
- Skip paid probes for disabled Providers and models with declared capabilities
- Move model synchronization off the gateway startup path; macOS health checks no longer start `codex-status` repeatedly

### Bug fixes

- Prevent DUCX authentication capture from creating a reportable model turn
- Fix unsafe gateway start and stop behavior when Codex status is unavailable or inconsistent
- Fix Windows paths, PowerShell hooks, private ACLs, and gateway restarts that continued using the old CLI after an update
- Fix Anthropic output-limit incompatibility and model-level `api_path` handling; recognize Baidu OneAPI's `maximum output length` errors and retry with the actual limit
- Fix GLM-5.3 requests through Baidu OneAPI returning 400 because of `metadata.session_id`; use `metadata.user_id` while preserving session affinity

### Thanks

Thanks to @DearTransH and @WuHao for contributing to Codex gateway protection and macOS switching; thanks to @Oldknife365 for the Baidu OneAPI / GLM-5.3 compatibility fix in PR #42; and thanks to everyone who helped validate ECH, model catalog, Windows, and DUCX issues.

## v0.7.1

### Features

- Add persistent per-model context-window overrides with view, edit, and restore controls in the macOS, TUI, and Windows settings surfaces; prune overrides when models are removed
- Improve discovery of the ChatGPT bundled `codex-cli` and model-catalog installation for newer desktop layouts

### Performance

- Reuse Provider session affinity for capability probes so probe routing matches normal requests
- Improve hosted web-search capability detection and expose catalog data from actual Provider and model capabilities

### Bug fixes

- Validate OpenAI Chat Completions tool parameters before forwarding and reject invalid JSON Schema early
- Preserve native agent-message envelopes on the official route, with a compatibility retry using plaintext messages when the official upstream rejects opaque content
- Forward the client `anthropic-beta` header to Anthropic Providers
- Automatically migrate Mixin-managed legacy `bedrockApiKey` placeholders to desktop-compatible `apikey` credentials at startup, so custom-only users can archive local sessions after upgrading
- Raise the default Anthropic output budget to 512K when `max_output_tokens` is omitted, while preserving explicit request limits

### Thanks

Thanks to @Primer-Fan for continuing to fix official-model message-envelope compatibility, and to @aklgu and @mimo-a for reporting the long-output and desktop-archive issues with reproducible diagnostics.

## v0.7.0

### Features

- Add the Windows desktop app: the gateway and CLI now support Windows natively, and the desktop shell covers tray, Provider settings, Fusion, and client integrations, shipping a standard installer and a portable zip
- Add portable configuration backups: export Provider settings and credentials as owner-only Base64 files that the CLI and both desktop apps validate and import atomically
- Allocate the default gateway port dynamically: the first start uses a loopback ephemeral port instead of assuming 8787, and the selected endpoint is persisted so connected clients stay stable
- Show the last successful model refresh time for every Provider in the macOS settings header
- Follow the system appearance in the macOS Dock icon without relaunching

### Performance

- Handle v2 compaction triggers for custom models locally instead of forwarding them upstream
- Drop obsolete code upload events from DUCX reporting and retry failed records only once
- Skip build trees in the Windows workspace grep instead of scanning target and build directories
- Stop no-op relayouts in the macOS menu usage panel and coalesce geometry updates onto the next run-loop turn

### Bug fixes

- Fix repeated restarts of the macOS menu bar app: resizing the usage panel inside the menu display cycle raised an AppKit re-entrancy exception; also fix the panel width being overwritten by the system
- Fix stale quota after macOS wake and the missing error dialog when a manual DUCX replay estimate fails
- Fix cross-provider collaboration replay by materializing local `agent_message` payloads before official forwarding and mapping official WebSocket error events to `response.failed`
- Fix duplicated base paths in capability probes that broke custom Providers with a path prefix
- Fix official model caches going out of sync: write every successful response to both the Mixin and installation caches, and keep the last cache with a single alert when refresh fails
- Fix stale Codex config restore points by archiving leftover points when the current config is unmanaged and rebuilding from the current config
- Fix Windows atomic replacement of existing files and the undersized CLI startup stack (raise the PE default from 1 MiB to 8 MiB)
- Fix the managed DUCX setup on Windows: stream and retry the large archive, verify the completed download, activate from a clean staging directory, and install the official Codex CLI on demand when config validation needs it

### Thanks

The Windows desktop app started from a community PR, and v0.7.0 carries code from three developers:

- @yz-30 contributed the Windows baseline: gateway, CLI, Flutter UI, and packaging scripts (PR #27)
- @Corey-Wang fixed the AppKit re-entrancy crash that restarted the macOS menu bar app when the usage panel resized inside the menu display cycle (PR #25)
- @LianshengLi fixed stale quota after macOS wake (PR #26) and reported the cross-provider collaboration replay issue that could not finish a turn (#24)

Thanks also to @zzknwafu, @tugang-baidu, and everyone else who filed issues. Your reproduction steps and logs are what let us locate these problems.

## v0.6.1

### Features

- Add deterministic local compaction for custom models, retaining recent conversation text in an encrypted local continuation checkpoint
- Keep the local official-model cache synchronized during installation and refresh while preserving the user's model selection

### Performance

- Share the `models.dev` catalog across Providers in-process and use a persistent local cache with `ETag` / `Last-Modified` conditional requests
- Check the remote catalog at most every three hours, avoid downloading unchanged content, and reuse stale data with delayed retry after refresh failures
- Stop calling an upstream model to summarize custom-model compaction, reducing network requests, latency, and token usage

### Bug fixes

- Preserve the original status, `Content-Type`, and body for deterministic upstream 4xx responses instead of rewriting them as a generic 502
- Fix DeepSeek and other Provider requests that replay named `function_call_output` items without a `call_id`
- Fix Anthropic requests rejected when tool schemas use root-level `oneOf`, `anyOf`, or `allOf`
- Fix official-model replay of reasoning history generated by another Provider
- Accept Responses WebSocket requests larger than 16 MiB
- Fix DSH 0.1.5+ credential migration and live key refresh, and extend the macOS gateway startup wait
- Fix OpenCode prompt submission failures on newer Bun versions by piping reporting-plugin stdin correctly
- Fix macOS 26 Provider picker sizing, ImageGen port selection, and benchmark progress remaining visible after completion

## v0.6.0

- Add automatic provider model sync: poll every provider every 30 seconds for added and removed models, probe new models, and post a model change notification with the app icon on macOS
- Add Fusion time rotation, routing requests to different models by time range and rejecting overlapping ranges
- Merge Provider Settings and model benchmarking into one Models and Services workspace on macOS, with unified selection, draft apply, and issue handling
- Let a custom provider own the `codex-auto-review` auxiliary upstream with a per-provider model, keeping the official model and quota when no auxiliary upstream is configured
- Discover model capabilities automatically: flags now come from upstream declarations, models.dev, or live probes instead of permissive defaults, and custom-provider tool metadata follows the real capabilities
- Probe only the configured provider endpoint and only models with unknown capabilities, removing the 7-day re-probe and cutting redundant upstream requests
- Fix protocol and endpoint discovery for custom providers that list candidate models, and reject stale probe results
- Fix Baidu preset routing and the Anthropic Messages path ignoring a model-level `api_path`
- Fix client key sync running on global command dispatch, which made unrelated commands fail; add a `codex_client_key` check to `doctor`
- Fix `provider add` / `provider update` error reporting to say "configuration was saved, but <stage> failed" for post-commit failures
- Fix duplicate managed config headers, a stale `base_url`, and the leftover `forced_login_method` that made custom-only mode ignore its auth document
- Fix the TUI hiding the API key for custom providers and transparent utility windows on macOS
- Fix benchmarking counting reasoning-only and truncated responses as failures, and declare the tool type in the Responses function-tool probe
- Make custom-model compaction deterministic and local: retain recent conversation text, remove tool arguments, tool outputs, reasoning, and images, and stop depending on an upstream summary tool call
- Hide the Models and Services benchmark progress bar when its run finishes instead of leaving a completed bar on screen

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.6

- 完善 Amazon Bedrock 接入：通过 SigV4 发现 Bedrock profile 与 foundation models，AK/SK 请求指向 Bedrock Runtime Anthropic 端点，并加密本地配置；兼容旧 API key 配置
- 修复经 aws-bedrock 走 Codex 时工具转换携带 `strict` 字段导致请求被拒的问题；Claude 模型按声明上下文窗口生效
- 模型刷新时同步重绘已安装的 Claude Code、DSH、OpenCode 与 Pi 托管模型目录，无需重新执行连接
- 所有 Provider 统一元数据补全：发现流程拉取完整 models.dev 目录，为自定义网关、Baidu OneAPI 与手动添加的模型模糊匹配上下文窗口和能力标志；本地元数据缓存作为离线兜底
- 修复生成模型目录时透传 models.dev 的 `video`/`pdf` 等模态、导致 Codex 拒绝加载整个目录的问题

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.6

- 完善 Amazon Bedrock 整合：透過 SigV4 探索 Bedrock profile 與 foundation models，AK/SK 請求指向 Bedrock Runtime Anthropic 端點，並加密本機設定；相容舊 API key 設定
- 修正經 aws-bedrock 走 Codex 時工具轉換帶有 `strict` 欄位導致請求被拒的問題；Claude 模型依宣告的上下文視窗生效
- 模型重新整理時同步重繪已安裝的 Claude Code、DSH、OpenCode 與 Pi 受管模型目錄，無需重新執行連線
- 所有 Provider 的統一中繼資料補全：探索流程拉取完整 models.dev 目錄，為自訂閘道、Baidu OneAPI 與手動新增模型模糊比對上下文視窗與能力旗標；本地中繼資料快取作為離線備援
- 修正產生模型目錄時透傳 models.dev 的 `video`/`pdf` 等模態、導致 Codex 拒絕載入整個目錄的問題

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.6

- Expand Amazon Bedrock support: discover Bedrock profiles and foundation models via SigV4, route AK/SK requests to the Bedrock Runtime Anthropic endpoint, and encrypt local configuration while keeping existing API-key configs compatible
- Fix Codex-through-aws-bedrock failures caused by a `strict` field carried onto Anthropic tool objects, and honor declared Claude model context windows
- Resync the managed model catalogs of installed Claude Code, DSH, OpenCode, and Pi on every model refresh without rerunning connect
- Backfill model metadata for every provider: discovery fetches the full models.dev catalog and fuzzy-fills context windows and capability flags for custom gateways, Baidu OneAPI, and manually added models, with the local metadata cache as the offline fallback
- Fix generated model catalogs leaking models.dev modalities such as `video` and `pdf`, which made Codex reject the whole catalog

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.5

- 完善 Provider 模型管理与测速，支持手动添加模型、设置上下文窗口、搜索筛选和刷新模型列表
- 新增 Amazon Bedrock AK/SK 与可选 Session Token 认证，使用 SigV4 签名；兼容旧 API key 配置
- 支持通过自定义模型选择器把已选 Provider 模型直接安装到 Claude Code
- 优化 DUCX 启动预热、并发控制和进程回收；修复 Baidu 辅助流量中隐藏 `codex-auto-review` 模型的路由

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.5

- 完善 Provider 模型管理與測速，支援手動新增模型、設定上下文視窗、搜尋篩選和重新整理模型清單
- 新增 Amazon Bedrock AK/SK 與可選 Session Token 驗證，使用 SigV4 簽名；相容舊 API key 設定
- 支援透過自訂模型選擇器把已選 Provider 模型直接安裝到 Claude Code
- 優化 DUCX 啟動預熱、並發控制和程序回收；修正 Baidu 輔助流量中隱藏 `codex-auto-review` 模型的路由

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.5

- Improve Provider model management and benchmarking with manual models, context-window editing, search, filtering, and refresh
- Add Amazon Bedrock AK/SK and optional Session Token authentication with SigV4 signing while keeping existing API-key configurations compatible
- Install selected Provider models directly into Claude Code through its custom model picker
- Improve DUCX startup warmup, concurrency control, and process cleanup; fix routing of the hidden `codex-auto-review` model for Baidu auxiliary traffic

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.4

- 新增 Pi 集成，支持模型配置、thinking 和 DUCX 用量上报
- 修复自定义模型错误继承官方生命周期元数据的问题
- DUCX 认证过期时自动刷新并重试请求

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.4

- 新增 Pi 整合，支援模型設定、thinking 和 DUCX 用量上報
- 修正自訂模型錯誤繼承官方生命週期中繼資料的問題
- DUCX 驗證過期時自動更新並重試請求

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.4

- Add Pi integration with model configuration, thinking, and DUCX usage reporting
- Fix custom models inheriting official model lifecycle metadata
- Refresh expired DUCX authentication and retry the request

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.3

本版本扩展 Claude Code 和 OpenCode 集成，补充 Amazon Bedrock 与 Anthropic 协议兼容，并加强百度 Provider 的访问控制、模型能力探测和 macOS 更新稳定性。

### 应用集成

- Claude Code 支持分别映射 Opus、Sonnet 和 Haiku 模型，可从 macOS、TUI 或 CLI 安装和恢复配置
- 新增 OpenCode 集成，在保留现有配置的同时接入已选模型、Fusion 模型和 reasoning variants
- OpenCode 支持安装 Mixin 管理的 prompt、代码编辑和 transcript 上报 hooks
- Codex、Claude Code、DSH 和 OpenCode 使用相互独立的 gateway client key；已有托管安装会自动迁移，卸载时撤销对应 key

### Provider 与模型

- gateway 可将 Anthropic Messages 请求、工具、图片、usage 和流式事件转换到 OpenAI 兼容 Provider
- 新增 Amazon Bedrock Mantle preset，支持使用 Bedrock API key 访问内置 Claude 模型
- ImageGen 可通过辅助 Provider 使用本地 gateway，并为已有百度配置补齐图片路由
- 模型能力探测新增 thinking 检测，保留 Provider 已声明但本次无法确定的能力状态
- 探测完成后自动刷新 Codex 模型目录；macOS 同时重载 gateway，使能力变化立即生效

### 官方模型与 macOS

- OpenAI 官方 Provider 支持刷新和排序模型；新发现的模型默认不选中，已被上游移除的模型会从选择中清理
- 官方模型选择会同步应用到 Codex、Claude Code 和 DSH，模型列表刷新最长等待 10 秒
- macOS 改用 Sparkle 检查和安装签名更新；自动安装停滞时可打开已验证的 DMG
- 修复 LaunchAgent 停止后立即重启时的 `launchctl bootstrap` 竞态

### 安全与稳定性

- 仅允许 Mixin 托管客户端使用 DUCX 提供的百度原生认证，复制 gateway 地址或通用凭据不能绕过客户端身份校验
- gateway client key 使用独立安全随机值，配置更新和安装失败时保持原子性并回滚未完成的凭据变更
- 修复 DUCX 启动前临时文件未关闭，以及认证管道提前关闭时的处理
- 增加协议转换、应用配置、能力探测、访问控制、macOS 更新和 gateway 重启相关回归测试

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.3

本版本擴充 Claude Code 和 OpenCode 整合，補充 Amazon Bedrock 與 Anthropic 協定相容性，並加強百度 Provider 的存取控制、模型能力探測和 macOS 更新穩定性。

### 應用程式整合

- Claude Code 支援分別映射 Opus、Sonnet 和 Haiku 模型，可從 macOS、TUI 或 CLI 安裝和還原設定
- 新增 OpenCode 整合，在保留現有設定的同時接入已選模型、Fusion 模型和 reasoning variants
- OpenCode 支援安裝 Mixin 管理的 prompt、程式碼編輯和 transcript 上報 hooks
- Codex、Claude Code、DSH 和 OpenCode 使用彼此獨立的 gateway client key；既有託管安裝會自動遷移，解除安裝時撤銷對應 key

### Provider 與模型

- gateway 可將 Anthropic Messages 請求、工具、圖片、usage 和串流事件轉換到 OpenAI 相容 Provider
- 新增 Amazon Bedrock Mantle preset，支援使用 Bedrock API key 存取內建 Claude 模型
- ImageGen 可透過輔助 Provider 使用本機 gateway，並為既有百度設定補齊圖片路由
- 模型能力探測新增 thinking 檢測，保留 Provider 已宣告但本次無法確定的能力狀態
- 探測完成後自動更新 Codex 模型目錄；macOS 同時重新載入 gateway，使能力變更立即生效

### 官方模型與 macOS

- OpenAI 官方 Provider 支援更新和排序模型；新探索到的模型預設不選取，已被上游移除的模型會從選擇中清理
- 官方模型選擇會同步套用到 Codex、Claude Code 和 DSH，模型清單更新最長等待 10 秒
- macOS 改用 Sparkle 檢查和安裝簽名更新；自動安裝停滯時可開啟已驗證的 DMG
- 修正 LaunchAgent 停止後立即重新啟動時的 `launchctl bootstrap` 競態

### 安全與穩定性

- 僅允許 Mixin 託管客戶端使用 DUCX 提供的百度原生驗證，複製 gateway 位址或通用憑證無法繞過客戶端身分驗證
- gateway client key 使用獨立安全隨機值，設定更新和安裝失敗時保持原子性並回復未完成的憑證變更
- 修正 DUCX 啟動前暫存檔未關閉，以及驗證管道提前關閉時的處理
- 增加協定轉換、應用程式設定、能力探測、存取控制、macOS 更新和 gateway 重新啟動相關回歸測試

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.3

This release expands Claude Code and OpenCode integration, adds Amazon Bedrock and Anthropic protocol compatibility, and strengthens Baidu provider access control, model capability probing, and macOS update reliability.

### Application integration

- Map Claude Code Opus, Sonnet, and Haiku model families independently, with installation and restoration through macOS, the TUI, or the CLI
- Add OpenCode integration while preserving existing configuration and exposing selected models, Fusion models, and reasoning variants
- Install Mixin-managed OpenCode hooks for prompt, code-edit, and transcript reporting
- Give Codex, Claude Code, DSH, and OpenCode independent gateway client keys, migrate existing managed installations automatically, and revoke each key on uninstall

### Providers and models

- Translate Anthropic Messages requests, tools, images, usage, and streaming events for OpenAI-compatible providers
- Add an Amazon Bedrock Mantle preset for accessing built-in Claude models with a Bedrock API key
- Route ImageGen through auxiliary providers over the local gateway and backfill image routes for existing Baidu configurations
- Probe thinking support and preserve provider-advertised capabilities when a probe is indeterminate
- Refresh the Codex model catalog after capability probing and reload the gateway on macOS so capability changes take effect immediately

### Official models and macOS

- Refresh and sort OpenAI official models, leave newly discovered models unselected, and prune models removed upstream
- Apply official model choices across Codex, Claude Code, and DSH, with a 10-second upper bound on model catalog refreshes
- Use Sparkle to check and install signed macOS updates, with a verified DMG fallback when automatic installation stalls
- Recover from the `launchctl bootstrap` race caused by restarting a LaunchAgent immediately after teardown

### Security and reliability

- Allow only Mixin-managed clients to use DUCX-backed native Baidu authentication, preventing copied gateway endpoints or generic credentials from bypassing client identity checks
- Generate independent cryptographically secure gateway client keys and roll back incomplete credential changes when configuration updates or installation fail
- Close the temporary file before starting DUCX and handle early authentication pipe closure
- Add regression coverage for protocol translation, application configuration, capability probing, access control, macOS updates, and gateway restarts

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.2

本版本重点改进 DUCX 数据上报可靠性、macOS 操作窗口体验和用量展示，并提升自定义模型 compaction 稳定性。

### DUCX 数据上报

- 持久化保存失败的上报事件，网络或服务异常后可重试，避免事件丢失
- 支持扫描并重放本地历史 Session
- 即使部分事件上传失败，也保留已成功上传的结果，不重复处理
- 失败的 Session 会继续保留在队列中，并显示具体的服务端错误
- macOS 手动上报窗口展示加入队列、上传成功和保留重试的完整结果
- 兼容新版 DUCX 清理 proxy 环境变量后的认证 token 获取流程
- 仅对实际的 `apply_patch` 操作上报代码变更事件
- `report-replay --all-sessions --json` 支持结构化输出

### macOS

- 设置、安装、测速等窗口在切换焦点后继续保持显示，并可以通过 Command-Tab 切换
- 操作完成或失败后的结果保持显示，直到用户主动关闭
- 修复 Provider 设置、更新窗口和操作进度窗口的状态保持问题
- 限制用量面板最多显示三行 quota，更多 quota 通过滚动查看
- 修复多行 quota 与 token 范围选择器之间的布局间距

### 稳定性

- 忽略没有 provider 可见内容的 Codex compaction 边界标记
- 自定义模型遗漏 `submit_compaction` 时，自动重试同一个严格 compaction 请求
- 增加 DUCX 重放、macOS 窗口策略、安装进度和用量布局相关回归测试

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.2

本版本重點改進 DUCX 資料上報可靠性、macOS 操作視窗體驗和用量顯示，並提升自訂模型 compaction 穩定性。

### DUCX 資料上報

- 持久化保存失敗的上報事件，網路或服務異常後可重試，避免事件遺失
- 支援掃描並重放本機歷史 Session
- 即使部分事件上傳失敗，也保留已成功上傳的結果，不重複處理
- 失敗的 Session 會繼續保留在佇列中，並顯示具體的伺服器錯誤
- macOS 手動上報視窗展示加入佇列、上傳成功和保留重試的完整結果
- 相容新版 DUCX 清理 proxy 環境變數後的驗證 token 取得流程
- 僅對實際的 `apply_patch` 操作上報程式碼變更事件
- `report-replay --all-sessions --json` 支援結構化輸出

### macOS

- 設定、安裝、測速等視窗在切換焦點後繼續保持顯示，並可以透過 Command-Tab 切換
- 操作完成或失敗後的結果保持顯示，直到使用者主動關閉
- 修正 Provider 設定、更新視窗和操作進度視窗的狀態保持問題
- 限制用量面板最多顯示三行 quota，更多 quota 透過捲動查看
- 修正多行 quota 與 token 範圍選擇器之間的版面間距

### 穩定性

- 忽略沒有 provider 可見內容的 Codex compaction 邊界標記
- 自訂模型遺漏 `submit_compaction` 時，自動重試同一個嚴格 compaction 請求
- 增加 DUCX 重放、macOS 視窗策略、安裝進度和用量版面相關回歸測試

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.2

This release improves DUCX reporting reliability, macOS operation windows and quota display, and custom-model compaction stability.

### DUCX reporting

- Persist failed report events for retry after network or service failures
- Scan and replay local historical Sessions
- Preserve successful uploads when only part of a replay fails, without reprocessing them
- Keep failed Sessions queued and show the server error that caused the failure
- Show queued, delivered, and retained retry results in the macOS manual reporting window
- Support authentication token capture from DUCX builds that clear proxy environment variables
- Report code-change events only for actual `apply_patch` operations
- Add structured output to `report-replay --all-sessions --json`

### macOS

- Keep settings, installation, and benchmark windows visible when focus changes, and expose them through Command-Tab
- Keep completed and failed operation results visible until the user closes them
- Fix state preservation for provider settings, updater, and operation progress windows
- Show at most three quota rows in the usage panel and scroll additional rows
- Fix spacing between multiple quota rows and the token range picker

### Reliability

- Ignore Codex compaction boundary markers with no provider-visible content
- Retry the same strict compaction request when a custom model omits `submit_compaction`
- Add regression coverage for DUCX replay, macOS window policy, installation progress, and quota layout

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.1

这是针对新版 DUCX 的紧急兼容修复。

- 改用显式 loopback endpoint 捕获 DUCX 原生认证 header，不再依赖新版 DUCX 已绕过的 HTTP proxy 环境变量
- 恢复百度 OneAPI 模型发现和推理请求
- 保留旧认证载体的 forward proxy 兼容能力

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.1

這是針對新版 DUCX 的緊急相容性修正。

- 改用明確的 loopback endpoint 擷取 DUCX 原生驗證 header，不再依賴新版 DUCX 已略過的 HTTP proxy 環境變數
- 恢復百度 OneAPI 模型探索和推理請求
- 保留舊驗證載體的 forward proxy 相容能力

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.1

This is an emergency compatibility fix for the latest DUCX release.

- Capture native DUCX authentication headers through an explicit loopback endpoint instead of HTTP proxy environment variables that the latest DUCX bypasses
- Restore Baidu OneAPI model discovery and inference requests
- Preserve forward proxy compatibility for legacy authentication carriers

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.5.0

这是 Codex Mixin 的界面与使用体验大版本。macOS 控制中心完成 SwiftUI 重构，Linux、SSH 和远端开发机获得可用鼠标与键盘操作的全屏 TUI；两套界面现在共享同一套 Provider、模型、应用和系统管理能力。

### 全屏 TUI

- 无参数运行 `codex-mixin` 即进入主界面；首次启动自动安装到 `~/.local/bin/codex-mixin` 并打开 Setup
- 提供 Home、Setup、Providers、Models、Speed、Fusion、Apps、System 和 Logs 完整页面
- 支持新增、编辑、删除 Provider，配置 API Key、DUCX 扫码认证、辅助模型和百度数据上报
- 支持模型发现、多选、保存和测速，并展示 TTFT、吞吐、Token、额度及健康状态
- 可安装或恢复 Codex、Claude Code 和 DSH，管理 gateway、升级、修复及诊断日志
- 支持鼠标点击、键盘导航和全屏二级工作区；原有 subcommand、`--json` 与 `--no-tui` 继续用于脚本和 macOS App

### macOS 控制中心

- Provider 设置、模型测速、Fusion、安装进度、Codex 安装、About、用量和诊断界面迁移到 SwiftUI
- 重新设计 Provider 设置和模型选择体验，增加响应性能、平均 TTFT 与输出吞吐展示
- 使用 macOS 26 Liquid Glass，同时为 macOS 13.1–15 提供原生材质兼容界面
- 最低系统版本保持 macOS 13.1 Ventura，不要求升级到 macOS 26

### 稳定性

- 修复官方 WebSocket 与 CLI JSON 转发中的 timing 数据采集和展示
- 修复 TUI 操作结果丢失、长任务阻塞、Tab 导航、鼠标命中和 DUCX 二维码显示
- 改进 Provider throughput 聚合并排除异常 timing 样本

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.5.0

這是 Codex Mixin 的介面與使用體驗大版本。macOS 控制中心完成 SwiftUI 重構，Linux、SSH 和遠端開發機獲得可用滑鼠與鍵盤操作的全螢幕 TUI；兩套介面現在共享同一套 Provider、模型、應用程式和系統管理能力。

### 全螢幕 TUI

- 不帶參數執行 `codex-mixin` 即進入主介面；首次啟動自動安裝到 `~/.local/bin/codex-mixin` 並開啟 Setup
- 提供 Home、Setup、Providers、Models、Speed、Fusion、Apps、System 和 Logs 完整頁面
- 支援新增、編輯、刪除 Provider，設定 API Key、DUCX 掃碼認證、輔助模型和百度資料上報
- 支援模型探索、多選、儲存和測速，並顯示 TTFT、吞吐、Token、額度及健康狀態
- 可安裝或還原 Codex、Claude Code 和 DSH，管理 gateway、升級、修復及診斷日誌
- 支援滑鼠點選、鍵盤導覽和全螢幕次級工作區；原有 subcommand、`--json` 與 `--no-tui` 繼續用於腳本和 macOS App

### macOS 控制中心

- Provider 設定、模型測速、Fusion、安裝進度、Codex 安裝、About、用量和診斷介面遷移到 SwiftUI
- 重新設計 Provider 設定和模型選擇體驗，增加回應效能、平均 TTFT 與輸出吞吐顯示
- 使用 macOS 26 Liquid Glass，同時為 macOS 13.1–15 提供原生材質相容介面
- 最低系統版本保持 macOS 13.1 Ventura，不要求升級到 macOS 26

### 穩定性

- 修正官方 WebSocket 與 CLI JSON 轉送中的 timing 資料收集和顯示
- 修正 TUI 操作結果遺失、長任務阻塞、Tab 導覽、滑鼠命中和 DUCX QR code 顯示
- 改善 Provider throughput 彙總並排除異常 timing 樣本

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.5.0

This is a major interface and usability release. The macOS control center has moved to SwiftUI, while Linux, SSH, and remote development environments now have a full-screen TUI with mouse and keyboard control. Both interfaces manage the same providers, models, applications, and system services.

### Full-screen TUI

- Run `codex-mixin` without arguments to open the control center; the first launch installs it to `~/.local/bin/codex-mixin` and opens Setup
- Use complete Home, Setup, Providers, Models, Speed, Fusion, Apps, System, and Logs pages
- Add, edit, and remove providers, including API keys, DUCX QR authentication, auxiliary models, and Baidu reporting settings
- Discover, select, save, and benchmark models with TTFT, throughput, token, quota, and health data
- Install or restore Codex, Claude Code, and DSH, and manage the gateway, updates, repairs, and diagnostics
- Use mouse input, keyboard navigation, and full-screen secondary workspaces; existing subcommands, `--json`, and `--no-tui` remain available for automation and the macOS app

### macOS control center

- Move provider settings, model benchmarks, Fusion, installation progress, Codex installation, About, usage, and diagnostics to SwiftUI
- Redesign provider settings and model selection, including response performance, average TTFT, and output throughput
- Use Liquid Glass on macOS 26 with a native material interface on macOS 13.1–15
- Keep macOS 13.1 Ventura as the minimum supported version; macOS 26 is not required

### Reliability

- Fix timing collection and display for official WebSocket traffic and CLI JSON forwarding
- Fix lost TUI operation results, blocking tasks, Tab navigation, mouse hit testing, and DUCX QR rendering
- Improve provider throughput aggregation and reject anomalous timing samples

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.4.4

本版本改进了 Provider、gateway 和 macOS 设置体验，并修复了百度代码使用上报。

### Provider 与 gateway

- 修复自定义 Provider 的 compact 输出，补齐百度 Responses compact 路径验证
- 明确 Provider capability probe 的触发和结果，模型刷新不再混入过期能力状态
- gateway 优雅停止超时后会结束残留 daemon，避免服务进程卡住

### macOS

- 修复模型选择器中的 token 使用量滚动位置
- 分离模型保存和 benchmark 操作，并在新 benchmark 开始前清理旧结果

### 百度上报可靠性

- 修复 transcript 在 `SessionStart` 时上传的问题；上游 session 尚未建立时不再触发 `Session meta not found`
- 只有 `upload/query` 成功后，才上报该 session 的代码生成、代码接受和 transcript
- 缺少成功 query 的历史 session 会记录明确的 skip 原因，不再发送无效的 code 或 transcript 请求
- Mixin 直接维护上报生命周期；DUCX 只用于获取短期 report client token
- 上报响应日志会脱敏签名文件 URL，避免短期授权参数写入本机日志

### 验证

- `cargo fmt --all -- --check`
- `cargo test --locked --all-targets`
- `cargo clippy --all-targets -- -D clippy::cognitive_complexity -D clippy::redundant_closure_for_method_calls -D clippy::redundant_pattern_matching -D warnings`

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.4.4

本版本改善 Provider、gateway 和 macOS 設定體驗，並修正百度程式碼使用上報。

### Provider 與 gateway

- 修正自訂 Provider 的 compact 輸出，補齊百度 Responses compact 路徑驗證
- 明確 Provider capability probe 的觸發和結果，模型更新不再混入過期能力狀態
- gateway 優雅停止逾時後會結束殘留 daemon，避免服務程序卡住

### macOS

- 修正模型選擇器中的 token 使用量捲動位置
- 分離模型儲存和 benchmark 操作，並在新 benchmark 開始前清除舊結果

### 百度上報可靠性

- 修正 transcript 在 `SessionStart` 時上傳的問題；上游 session 尚未建立時不再觸發 `Session meta not found`
- 只有 `upload/query` 成功後，才上報該 session 的程式碼生成、程式碼接受和 transcript
- 缺少成功 query 的歷史 session 會記錄明確的 skip 原因，不再發送無效的 code 或 transcript 請求
- Mixin 直接維護上報生命週期；DUCX 只用於取得短期 report client token
- 上報回應日誌會遮蔽簽名檔案 URL，避免短期授權參數寫入本機日誌

### 驗證

- `cargo fmt --all -- --check`
- `cargo test --locked --all-targets`
- `cargo clippy --all-targets -- -D clippy::cognitive_complexity -D clippy::redundant_closure_for_method_calls -D clippy::redundant_pattern_matching -D warnings`

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.4.4

This release improves provider, gateway, and macOS settings behavior, and fixes Baidu code-usage reporting.

### Provider and gateway

- Fix compact output for custom providers and validate the Baidu Responses compact path
- Make provider capability probes and their results explicit so model refresh does not mix in stale capability state
- Terminate a remaining daemon when graceful gateway shutdown times out

### macOS

- Fix the token-usage scroll position in the model selector
- Separate model saving from benchmark actions and clear old results before a new benchmark

### Baidu reporting reliability

- Stop uploading transcripts at `SessionStart`, which could send them before the upstream session exists and trigger `Session meta not found`
- Upload code generation, code acceptance, and transcripts only after `upload/query` succeeds for the session
- Log a clear skip reason for historical sessions without a successful query instead of sending invalid code or transcript requests
- Keep the reporting lifecycle in Mixin; use DUCX only to obtain a short-lived report client token
- Redact signed file URLs in report responses before writing them to local logs

### Validation

- `cargo fmt --all -- --check`
- `cargo test --locked --all-targets`
- `cargo clippy --all-targets -- -D clippy::cognitive_complexity -D clippy::redundant_closure_for_method_calls -D clippy::redundant_pattern_matching -D warnings`

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.4.3

- 新增官方 Provider 默认展示，开箱即可选择
- 优化 Provider 探测逻辑，支持手动调整 Provider 顺序
- 支持 DSH 模型安装和思考强度选择
- 优化模型刷新、额度与用量状态显示
- 改进 Gateway 稳定性和 macOS App 更新流程

<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.4.3

- 新增官方 Provider 預設顯示，開箱即可選擇
- 優化 Provider 探測邏輯，支援手動調整 Provider 順序
- 支援 DSH 模型安裝和思考強度選擇
- 優化模型更新、額度與用量狀態顯示
- 改進 Gateway 穩定性和 macOS App 更新流程

<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.4.3

- Show official providers by default for quick setup
- Improve provider discovery and allow manual provider ordering
- Support DSH model installation and reasoning intensity selection
- Improve model refresh, quota, and usage status display
- Improve gateway stability and macOS app update flow

<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.4.2

本版本聚焦于更新体验、跨客户端安装和数据上报 hook。

### 更新与安装

- macOS App 更新现在会自动下载、挂载 DMG，并替换当前 App，不再要求用户手动拖入 Applications
- 替换前会优雅停止本地网关，替换完成后自动重新启动 App 和网关
- 使用 staging bundle 完成替换，避免旧版本残留文件混入新版本
- 安装到 Claude Code 或 DSH 时，如果启用了百度代码使用上报，会自动安装对应客户端的全局 reporting hook
- 卸载 Claude Code 或 DSH 时会清理 Codex Mixin 管理的 hook，同时保留用户自己的配置

### 平台与能力

- 增加 DSH（DeepSeek Harness）provider 集成
- 增加 Fusion provider 的禁用和删除命令
- 修复 DSH Responses SSE relay 的 malformed event 处理
- 改进 gateway 配置更新、provider readiness 和 native reporting 生命周期

### 验证

- `cargo fmt --all -- --check`
- `cargo check --locked`
- report hook 单元测试
- macOS App 构建、签名和 bundle 校验
<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.4.2

本版本聚焦於更新體驗、跨客戶端安裝和資料上報 hook。

### 更新與安裝

- macOS App 更新現在會自動下載、掛載 DMG 並替換目前 App，不再要求使用者手動拖入 Applications
- 替換前會優雅停止本機閘道，替換完成後自動重新啟動 App 和閘道
- 使用 staging bundle 完成替換，避免舊版本殘留檔案混入新版本
- 安裝到 Claude Code 或 DSH 時，如果啟用百度程式碼使用上報，會自動安裝對應客戶端的全域 reporting hook
- 卸載 Claude Code 或 DSH 時會清理 Codex Mixin 管理的 hook，同時保留使用者自己的設定

### 平台與能力

- 增加 DSH（DeepSeek Harness）provider 整合
- 增加 Fusion provider 的停用和刪除命令
- 修正 DSH Responses SSE relay 的 malformed event 處理
- 改進 gateway 設定更新、provider readiness 和 native reporting 生命週期

### 驗證

- `cargo fmt --all -- --check`
- `cargo check --locked`
- report hook 單元測試
- macOS App 建置、簽名和 bundle 驗證
<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.4.2

This release focuses on seamless updates, cross-client installation, and reporting hooks.

### Updates and installation

- macOS app updates now download, mount, and replace the current app without requiring a manual drag into Applications
- The running gateway is stopped gracefully before replacement, then the app and gateway restart automatically
- Replacement uses a staging bundle so stale files from the previous app are not merged into the new version
- Installing into Claude Code or DSH now installs a client-specific global reporting hook when Baidu code-usage reporting is enabled
- Uninstalling Claude Code or DSH removes only Codex Mixin managed hooks and preserves user configuration

### Platform and capabilities

- Add DSH (DeepSeek Harness) provider integration
- Add Fusion provider disable and delete commands
- Fix malformed Responses SSE relay events for DSH
- Improve gateway configuration updates, provider readiness, and native reporting lifecycle handling

### Validation

- `cargo fmt --all -- --check`
- `cargo check --locked`
- report hook unit tests
- macOS app build, signing, and bundle verification
<!-- codex-mixin:en:end -->

<!-- codex-mixin:zh-Hans:start -->
## v0.4.1

这是一个 DUCX 原生认证紧急修复版本。建议所有使用百度 OneAPI 认证桥的 v0.4.0 用户立即升级。

### 紧急修复

- 修复 OpenAI Responses 和 Chat Completions 路径未注入 DUCX 原生认证 Header，导致部分模型出现认证丢失、502 或无法请求的问题
- 统一 Anthropic Messages、OpenAI Responses 和 Chat Completions 的 DUCX 原生认证 Header 选择逻辑
- 修复切换 DUCX 后认证类型与可执行文件路径可能错配，造成选择 DUCX 却启动 DUCX 的问题
- 对认证类型和托管可执行文件布局增加强校验，错误配置现在会直接拒绝，不再带着错误认证核心运行
- 修复 DUCX 只凭登录文件存在就判定已登录的问题；现在会校验实际 `Bearer-<JWT>` 登录记录，损坏、空白或歧义记录会要求重新扫码
- 修复 macOS Provider 设置中未保存的认证选择看起来已经生效、但模型刷新仍使用旧配置的问题
- 修复 Provider 已恢复健康后，菜单栏仍长期显示 Provider 降级的问题；轻量健康检查现在会携带当前 Provider readiness

### 验证

- 已使用真实 DUCX 登录态完成隔离模型发现，成功刷新 23 个百度 OneAPI 模型
- Rust 单元测试、HTTP 集成测试、启动测试、WebSocket 测试和 macOS Swift 测试全部通过
<!-- codex-mixin:zh-Hans:end -->

<!-- codex-mixin:zh-Hant:start -->
## v0.4.1

這是 DUCX 原生認證的緊急修正版本。建議所有使用百度 OneAPI 認證橋的 v0.4.0 使用者立即升級。

### 緊急修正

- 修正 OpenAI Responses 和 Chat Completions 路徑未注入 DUCX 原生認證 Header，導致部分模型認證遺失、502 或無法請求
- 統一 Anthropic Messages、OpenAI Responses 和 Chat Completions 的 DUCX 原生認證 Header 選擇邏輯
- 修正切換 DUCX 後認證類型與執行檔路徑可能錯配，造成選擇 DUCX 卻啟動 DUCX
- 對認證類型和受管執行檔版面增加強制驗證，錯誤設定現在會直接拒絕
- 修正 DUCX 只憑登入檔案存在就判定已登入；現在會驗證實際 `Bearer-<JWT>` 登入記錄
- 修正 macOS Provider 設定中未儲存的認證選擇看似已生效，但模型更新仍使用舊設定
- 修正 Provider 恢復健康後，選單列仍長期顯示 Provider 降級

### 驗證

- 已使用真實 DUCX 登入狀態完成隔離模型探索，成功更新 23 個百度 OneAPI 模型
- Rust 單元、HTTP 整合、啟動、WebSocket 和 macOS Swift 測試全部通過
<!-- codex-mixin:zh-Hant:end -->

<!-- codex-mixin:en:start -->
## v0.4.1

This is an emergency DUCX native-authentication fix. All v0.4.0 users of the Baidu OneAPI authentication bridge should upgrade immediately.

### Emergency fixes

- Fix missing DUCX native authentication headers on OpenAI Responses and Chat Completions routes, which caused authentication loss, 502 responses, or failed requests for some models
- Use one DUCX native-header selection path across Anthropic Messages, OpenAI Responses, and Chat Completions
- Fix authentication-core and executable-path mismatches that could start DUCX after DUCX was selected
- Reject authentication configurations whose managed executable layout does not match the selected DUCX or DUCX core
- Validate the actual DUCX `Bearer-<JWT>` login record instead of treating any login marker file as an authenticated session
- Prevent unsaved macOS authentication selections from appearing active while model discovery still uses the saved core
- Clear stale macOS Provider degradation status after the gateway reports that providers have recovered

### Validation

- Completed isolated model discovery with a real DUCX login and refreshed 23 Baidu OneAPI models
- Passed the Rust unit, HTTP integration, startup, WebSocket, and macOS Swift test suites
<!-- codex-mixin:en:end -->
