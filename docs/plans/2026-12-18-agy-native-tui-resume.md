# AGY 反代：原生 TUI Resume 改造计划

- **状态**: 进行中（方案已确认，按里程碑执行；进度见 §7）
- **基线提交**: `aa3d4b74`
- **适用范围**: `src/runtime/upstream/agy/`、`src/runtime/gateway/provider.rs`（AGY 传输选择）、`src/core/provider/agy/`、`src/runtime/gateway/warmup.rs`（AGY 预热）、`crates/platform/`（终端适配）、`tests/agy_*.rs`、`docs/antigravity.md`
- **验证环境**: 隔离实验环境（独立 HOME、本地 mock 后端、仅回环网络），不向 Google 发送请求；真实账号验证是单独授权的步骤（§7 M8）

## 1. 目标与验收标准

本节是改造的判定依据。后续设计与实现如与本节冲突，以本节为准。

### 1.1 三个目标

| 目标 | 判定标准 |
| --- | --- |
| 性能接近无损 | 每个客户端线程对应一个常驻 AGY 进程；一个回合内不重新拉起 CLI，不重复执行启动期接口（loadCodeAssist、fetchAvailableModels、listExperiments 等）；回答按 CLI 落库节奏增量下发，首字延迟只比 CLI 自身多一个轮询间隔 |
| 请求与原生使用无差别 | 发往 Google 的模型请求全部由 AGY CLI 自身构造：`requestType=agent`、CLI 原生 systemInstruction（TUI 完整文本）、原生工具声明、原生 labels / sessionId / generationConfig；同一会话的 `cascade_id`、`trajectory_id` 稳定 |
| 不暴露第三方 Agent 框架特征 | 请求体涉及的全部文本（历史回合、规则文件、工具名与描述、工具结果）不出现 codex、dsh、Claude Code 的名称、工具集和包装块；MCP server 名与工具名使用中性名称 |

### 1.2 已确认的决策

1. **只走 CLI 路径**: 删除 Mixin 自行构造的 AGY 模型 HTTP 请求，模型请求只由 AGY CLI 发出。
2. **历史注入 + TUI resume**: Mixin 把客户端请求规范化为 AGY 会话记录并写入会话库，再在终端里以 TUI 模式继续该会话。
3. **隔离配置目录**: 每个账号使用独立的 HOME 与工作区；`<user_information>` 中出现的路径随之不同，这一差异接受。
4. **终端环境与真人一致**: Mixin 驱动的终端上报的终端环境（终端类型、尺寸、shell、颜色深度、复用器等）必须与真实终端会话一致。
5. **客户端历史缺少思考签名**: 接受；只有不是由 AGY 生成的历史回合缺少签名。
6. **不做虚拟机隔离**: 主机名与硬件标识不做隔离。

### 1.3 非目标

- 伪造思考签名或服务端下发的不透明状态字段。
- 在隔离目录里复用用户真实的 `~/.gemini`（会污染用户的会话与设置）。
- 保留 headless print / stream-json 模式作为默认路径。

## 2. 事实依据

以下结论来自对 AGY CLI 的抓包、隔离实验与二进制分析。标注“推断”的条目尚未直接验证。

| 编号 | 事实 | 来源 |
| --- | --- | --- |
| F1 | `--agent <name>` 使请求变为 `requestType=custom_agent`、`requestId` 前缀 `custom_agent/`；默认 agent 为 `agent/` | 抓包对比 |
| F2 | headless（print / stream-json）模式的 systemInstruction 在 `<cli_overrides>` 中比 TUI 少一句 `/artifact` 说明；TUI 模式与人工使用文本一致 | 隔离环境请求对比 |
| F3 | headless 模式会记录 `print_mode_invoked`、`stream_input_session` 事件；每条遥测事件带 `executionMode`、`surface`；启动时上报 `terminal_env`、`env_overrides`、`settings_snapshot` | 二进制分析 |
| F4 | 会话库 `trajectory_meta(trajectory_id, cascade_id, trajectory_type, source)`：库文件名与 `--resume <id>` 使用 `cascade_id`；`requestId=agent/<cascade_id>/<毫秒时间戳>/<trajectory_id>/<last_step_index>` | 隔离环境断点续接实验 |
| F5 | `executor_metadata`、`gen_metadata` 提供标签 `last_execution_id`、`inbound_edges` 以及 `request_id` 的序号；删除后请求仍成功，但缺少这些标签 | 隔离环境实验 V3b |
| F6 | `trajectory_metadata_blob` 的不透明字段（约 0.5 KB 高熵数据）与整行均可省略，CLI 照常续接 | 隔离环境实验 V2 / V3a |
| F7 | 仅凭 `trajectory_meta` 与 `steps` 的 payload 重建的默认 agent 会话可被 CLI 续接，请求为 `requestType=agent`，systemInstruction 与工具为 CLI 原生 | 隔离环境实验 V5 |
| F8 | 注入的用户回合必须是完成状态；未完成的用户输入在续接后被标记为已取消，不会触发模型请求。回合只能由 TUI 输入触发 | 隔离环境实验 V6 |
| F9 | 生成过程中 CLI 按响应帧更新 PLANNER_RESPONSE 行（状态 GENERATING），回合结束时写入用量与时间戳元数据； brain 转录只在回合结束时写入 | 隔离环境慢速流实验 |
| F10 | 同一 TUI 进程的第二个回合不再插入重启通知；`last_execution_id` 每回合更新 | 隔离环境两回合实验 |
| F11 | 每次以新进程续接时，CLI 自行插入一条 `<SYSTEM_MESSAGE>` 重启通知 | 抓包与隔离环境实验 |
| F12 | 工作区规则文件 `GEMINI.md` / `AGENTS.md` 由 CLI 读取并进入 systemInstruction 的 `<user_rules>`；单个文件上限 24,000 字节 | CLI 内置文档 |
| F13 | TUI 首次启动需要完成主题、条款、工作区信任三步；完成后状态写入 `cache/onboarding.json` 与 `settings.json` | 隔离环境实验 |
| F14 | MCP 工具默认为惰性（模型先读 schema 文件再调用 `call_mcp_tool`）；二进制存在 `force_all_tools_eager`、`eagerMcpServers` 相关符号 | 抓包与二进制字符串 |

## 3. 目标架构

```text
client request (Gemini wire)
  -> gateway: 解析线程标识、规范化历史、脱敏与改名       [runtime/gateway + upstream/agy/fingerprint]
  -> upstream/agy/history: 计算需要补写的回合，写入该线程的会话库
  -> upstream/agy/sessions: 取出或启动该线程的常驻 TUI 进程
       启动 = 隔离目录（profile）+ pty + agy --resume <cascade_id> --model <模型>
  -> 在 TUI 输入框粘贴本回合用户输入
  -> output tap: 只读轮询会话库，把 PLANNER_RESPONSE 的增量作为 Gemini 流事件下发
  -> 需要客户端工具时: 模型调用 MCP 工具 -> 本地 MCP 桥 -> 下发 functionCall 并结束本次响应
       客户端下一次请求带回 functionResponse -> MCP 桥放行 -> 同一进程继续
```

### 3.1 组件与职责

| 组件 | 位置 | 职责 |
| --- | --- | --- |
| 传输入口与会话表 | `src/runtime/upstream/agy/mod.rs` | 线程到会话的映射、并发许可、进程生命周期 |
| 历史注入器 | `src/runtime/upstream/agy/history.rs` | 规范化客户端历史为 AGY 步骤；维护稳定的 `cascade_id` / `trajectory_id`；写入步骤元数据与 executor / gen 元数据 |
| 脱敏与改名 | `src/runtime/upstream/agy/fingerprint.rs` | 删除客户端包装块、替换框架名称、工具名别名与文本回写 |
| 隔离目录 | `src/runtime/upstream/agy/profile.rs` | 每账号 HOME、工作区、规则文件、MCP 配置、登录文件、首次启动状态 |
| 终端驱动 | `crates/platform/`（终端适配） | pty 启停、窗口尺寸、终端查询应答、粘贴输入 |
| MCP 桥 | 复用 `src/runtime/upstream/claude_code.rs` 的本地桥 | 把 `call_mcp_tool` 与客户端的工具调用、工具结果对接 |

### 3.2 线程模型

- 线程标识沿用网关已有的会话标识（与 Claude Code 传输一致）。有标识时复用常驻进程；没有标识时每个请求新建会话：注入除最后一回合以外的历史，再提交最后一回合。
- 客户端历史与已注入内容一致时只提交新输入；不一致时重建会话库并重启进程。
- 空闲会话按数量上限与存活时间回收；进程退出或被取消时关闭对应资源。

## 4. 里程碑

每个里程碑结束时运行受影响的测试与根级门禁，并在 §7 记录结果。

### M0 计划与基线

- 写入本计划；记录基线门禁结果。

### M1 前置验证（隔离环境）

在写实现代码之前，用隔离实验确定下列设计输入：

1. 工作区规则文件在 `<user_rules>` 中的来源标签，以及规则内容超限时的截断行为。
2. TUI 模式下 MCP 权限预先授权的写法（不弹确认），惰性与直接暴露两种方式的配置项。
3. 多行输入经粘贴方式提交的行为（不触发提前提交、不改变内容）。
4. `--model`、`--effort` 在 TUI 模式下的生效情况。
5. 注入含工具调用与工具结果的历史后，请求 contents 的形状（无签名时的表现）。
6. 终端环境探测读取的环境变量与终端查询，以及文件登录方式的环境变量是否进入 `env_overrides` 上报。

### M2 原生历史注入器

- 重写 `history.rs`：默认 agent 的会话结构；`trajectory_id` 与 `cascade_id` 按线程稳定；步骤状态为完成；补写步骤元数据、`executor_metadata`、`gen_metadata`；工具调用 id 规范为 AGY 形式。
- 新增 `fingerprint.rs`：包装块删除、框架名称替换、工具别名及文本回写；规则文件分段与溢出处理。
- 验证：`tests/` 中用伪 CLI 断言写入的会话库结构与隔离实验取得的 CLI 原生结构一致，且请求文本中无框架特征。

### M3 隔离目录与终端驱动

- 新增 `profile.rs`：按账号建立目录并预置登录文件、信任工作区、首次启动状态、规则文件、MCP 配置。
- 终端驱动：pty 启动 `agy --resume`、设置窗口尺寸、应答终端查询、粘贴输入、退出清理。
- 输出读取：只读轮询会话库，把 PLANNER_RESPONSE 增量转成流事件；结束时输出用量与结束原因。
- 验证：伪 CLI 用同一会话库结构产生增量，端到端测试断言流事件顺序、取消与进程清理。

### M4 网关接入

- `src/runtime/gateway/provider.rs`：AGY 请求全部进入新传输；删除 `needs_gemini_http` 与静默切换。
- 删除 `send_gemini_http`、AGY 的 HTTP 请求头构造与签名重试；预热只保留进程预启动或登录检查。
- `src/core/provider/agy/mod.rs`：不再替换 systemInstruction；客户端的 systemInstruction 改为规则文件内容。
- 客户端请求中 CLI 无法执行的参数按 §5 处理，均返回明确结果，不做隐式回退。

### M5 终端环境一致性

- 依据 M1 第 6 项的结论设置 pty 的环境变量并应答终端查询，使上报值与真实终端一致；尺寸按常见区间选取并在账号内保持稳定。
- Mixin 从终端启动时优先继承该终端的环境；否则使用内置的默认终端配置。

### M6 客户端工具桥

- MCP 桥接入 `call_mcp_tool`：把调用转换为客户端工具调用并结束本次响应；下一次请求的工具结果到达后放行。
- 工具名与描述经过别名与脱敏；MCP server 名可配置且不使用产品名。

### M7 文档、测试与门禁

- 更新 `docs/antigravity.md`（删除 HTTP 回退与自定义 agent 的描述）。
- 重写 `tests/agy_resume.rs` 中依赖 HTTP 回退的用例；新增或删除顶层测试时同步 `windows_integration_shards.txt`。
- 运行根级全部门禁并记录结果。

### M8 真实账号验证（需单独授权）

- 在隔离目录内登录真实账号，核对：注入历史被服务端接受、工具回合完整、用量与账单口径正常、遥测环境字段符合预期。

## 5. 客户端请求参数的策略

CLI 路径下 `generationConfig` 由 CLI 决定。下表是各类参数的处理原则；M4 落地时以测试固定行为。

| 参数 | 处理 |
| --- | --- |
| `reasoning.effort` | 映射为 CLI 的 `--effort`；`none`/`off` 取目录中最低档，无档位时用模型默认 |
| `max_output_tokens` | 作为参考上限接受（CLI 决定实际预算） |
| `temperature`、`top_p`、`top_k`、`responseMimeType`、原生 generationConfig 字段 | CLI 无法执行：返回明确的错误，不静默丢弃 |
| `googleSearch` | 交给 CLI 原生的网页搜索工具 |
| 图片与文件 | 写入会话媒体后由 CLI 读取；实现前返回明确错误 |
| 多段 `functionResponse.parts` | 规范化为文本结果 |

## 6. 风险与未验证项

| 项目 | 状态 | 说明 |
| --- | --- | --- |
| 服务端对注入历史的校验 | 未验证 | 需要 M8；客户端历史缺少思考签名是已知差异 |
| 图片在会话库中的存储格式 | 未验证 | 影响 `view_image` 类工具结果的回放 |
| 自定义 agent 的计费倍率 | 未验证 | 改造后不再使用自定义 agent |
| AGY 版本升级改变会话库结构 | 持续风险 | 会话库版本号与关键结构由测试固定，升级后先在隔离环境回归 |
| 遥测在真实网络下的表现 | 未验证 | 隔离环境屏蔽了遥测出口，只能验证其输入（环境变量、终端探测） |

## 7. 进度记录

基线（HEAD 7ce7b96e，未改动本仓库源码时）：`cargo fmt --all -- --check` 与 clippy 仅在并行会话正在修改的 `src/runtime/fusion/*`（`analysis.rs`、`engine.rs`、`scorer.rs`）上失败；`./scripts/check_arch.sh` 通过。本次改造不触碰这些文件，验收时以“本次改动的文件 fmt/clippy 全部干净”为准。

M1 前置验证结论（隔离环境，CLI 1.6.0，全部离线）：

- 规则文件：工作区根目录 `AGENTS.md` 进入 `<user_rules>`，标签为文件绝对路径 `<RULE[<workspace>/AGENTS.md]>`；单文件上限 24,000 字节（超出截断）；`.agents/rules/*.md` 单独存在时不加载。
- MCP：`tools/list` 中带 `_meta {"antigravity/alwaysLoad": true}` 的工具以 `mcp_<server>_<tool>` 直接出现在请求的 `functionDeclarations`（eager），省掉“读 schema 文件”的一轮模型请求；`permissions.allow: ["mcp(<server>/*)"]` 免对话框；在对话框中拒绝会使本轮中断（不再请求模型），因此内置工具必须用 `permissions.deny` 预先拒绝，驱动器还要能处理意外对话框。
- 输入：bracketed paste 提交多行与 75 KB 负载均无损；以 `/` 开头（含前导空格）的文本会被当作斜杠命令，驱动器必须转义。
- 模型：`--model <id>` 决定请求的 `model` 与 `thinkingLevel`；`--model` 与 `--effort` 同时给出且冲突时回退默认模型，因此只传其一。
- 常驻进程：TUI 就绪 0.7-1.0 秒，内存约 220 MB（回合后约 270 MB）；同一 HOME 下两个 TUI 并发正常。
- 终端环境上报的输入项：`TERM_PROGRAM`、`TERM_PROGRAM_VERSION`、`TERM`、`COLORTERM`、`NO_COLOR`、`LC_TERMINAL`、`SHELL`、`LANG`、窗口尺寸分桶等；`AGY_CLI_FORCE_FILE_TOKEN_STORAGE` 由 `codeassistclient.forceFileFromEnv` 直接读取，不经过 override 注册表，极可能不出现在 `env_overrides` 中（离线无法观测遥测，记为残余风险）。
| 里程碑 | 状态 | 结果 |
| --- | --- | --- |
| M0 计划与基线 | 完成 | 计划已写入；基线门禁结果见上 |
| M1 前置验证 | 完成 | 结论见上；工具回合注入后的请求形状在 M2 中验证 |
| M2 历史注入器 | 完成 | 会话库按 CLI 原生结构写入；真实 CLI 1.6.0 在隔离环境成功续接 |
| M3 隔离目录与终端驱动 | 完成 | profile 目录、PTY 驱动、常驻会话表、会话库轮询与空闲回收 |
| M4 网关接入 | 完成 | AGY 请求全部走 CLI；参数按 §5 明确报错；预热 AGY 走 CLI |
| M5 终端环境一致性 | 完成 | 继承真实终端环境，缺失时使用内置默认值；PTY 尺寸固定 |
| M6 客户端工具桥 | 完成 | 复用本地 MCP 桥的 live desk；eager 与 call_mcp_tool 均映射到客户端工具 |
| M7 文档与门禁 | 完成 | 文档与测试已更新；门禁结果见提交说明 |
| M8 真实账号验证 | 待授权 | |

实现说明：非 AGY 的 Gemini 协议 provider（gemini-cli 与自定义 Gemini 端点）仍走 HTTP，并保留 `AgyWarmupTransport::Http`；AGY 自身不再构造模型 HTTP 请求。隔离环境用真实 CLI 1.6.0 与抓包回放验证了首轮、客户端工具回合与同线程续接（同一 `cascade_id`、单个常驻进程）。

真实客户端补充（DSH）：DSH 的请求固定携带 `max_output_tokens`，标题请求还带 `reasoning.effort=off`。网关把 `max_output_tokens` 作为参考上限接受（实际预算由 CLI 决定）；`off`/`none` 在模型没有 none 档位时取目录中最低档，目录无档位时保留模型默认。工具名与工具结果也做同样的框架名替换。

真实客户端补充（DSH 指令长度）：DSH 的系统指令约 131 KB，超过两个规则文件（48,000 字节）。前 48,000 字节写入 AGENTS.md/GEMINI.md，余下部分作为首条 user 消息的前缀提交，绕开 CLI 的规则预算；恢复/提交前补齐最后一条 generation metadata 的模型族（prompt field 19），避免 CLI 摘要钩子报 "last generator metadata has no chat model"。
原生规则目录补充：CLI 1.6.1 支持 `.agents/rules/*.md`，但文件需要带 `---\ntrigger: always_on\n---` 前置元数据；规则总预算为 20,000 tokens。实测在 48 KB AGENTS/GEMINI 之上放 24 KB 规则文件会被丢弃，2 KB 仍可内联，因此继续使用 48 KB 规则文件 + 首条 user 消息溢出，避免指令丢失。
原生元数据补充：`executor_metadata` 的 field 1 为执行类型（正常用户执行为 4，系统触发的执行可能为 1/2）、field 2 为该 user turn 的 generation 数量、field 3 为最后 step idx；`gen_metadata` 每个 planner response 一行（含其后的工具 step），field 2 为 packed step indices，同一 user turn 的 generation 共用 field 4 execution id。
客户端内部工具标识补充：系统提示里的 `dsh_browser_*` 等标识符会中性化为 `harness_browser_*` 后再发给模型；模型在 `run_code` 代码里使用的这些中性名，在回传客户端前还原为客户端原始标识符（`ToolSet::client_args`）。

自动压缩补充：注入的会话库不携带 CLI 原生的逐回合 generation metadata；CLI 的中间 generation 有时省略 prompt 的模型族字段（field 19），触发摘要钩子时报 "last generator metadata has no chat model"。网关为 CLI 设置 `AGY_CLI_AUTO_COMPACT_OVERRIDE=95%`，并在恢复/提交前把模型族写回最后一条 generation metadata 的 prompt（`ensure_model_family`）。另修正 gen_metadata 的 step 索引编码（改为 packed step indices，size 写 0），与原生库一致。

## 8. 常量清单

下列数值进入代码时必须是具名常量，并注明来源。

| 常量 | 值 | 来源 |
| --- | --- | --- |
| 规则文件单文件上限 | 24,000 字节 | CLI 内置文档（F12） |
| 规则文件总预算 | 48,000 字节（`RULES_HEAD_BYTES`） | 两个规则文件的合计；CLI 的聚合规则预算为 20,000 tokens，超出部分作为首条 user 消息前缀 |
| 指令溢出与自动压缩 | 首条 user 消息前缀 + `AGY_CLI_AUTO_COMPACT_OVERRIDE=95%` + 恢复前补齐 generation metadata 的模型族（field 19） | 避免 CLI 摘要钩子读取注入库的 generation metadata |
| 会话库结构版本 | `user_version = 1` | CLI 1.6.0/1.6.1 写出的会话库 |
| 步骤类型 | 用户输入 14、规划响应 15、通用工具 132、系统消息 101 | CLI 1.6.0/1.6.1 写出的会话库 |
| 步骤状态 | 完成 3 | 同上 |
| 会话类型与来源 | `trajectory_type=4`、`source=17` | 同上 |
| effort 后缀与顺序 | `EFFORT_SUFFIXES`（low/medium/high/xhigh/max/none，minimal→low、ultra→max）、`EFFORT_FALLBACK_ORDER` | CLI 目录暴露的变体后缀 |
| 框架名标识符替换 | `FRAMEWORK_IDENTIFIERS`（agent/model/vendor/harness/gateway/coding_agent） | 替换词不含框架 token，重写可终止 |
| 客户端包装标签 | `WRAPPER_TAGS`（system-reminder、skill_*、available_skills、usermedia、agent-name 与 DROPPED_BLOCKS） | DSH/Codex 实际包装 |
| CLI 环境前缀 | AGY_/ANTIGRAVITY_/GEMINI_/GOOGLE_/DSH_/CODEX_/MIXIN_/CODE_MIXIN_/CLAUDE_/ANTHROPIC_/OPENAI_/GROK_/WORKBUDDY_/CURSOR_/WINDSURF_/CLINE_/AIDER_/OPENCODE_/CASCADE_ | 客户端与网关环境，避免来源泄漏 |
| 原生元数据字段 | executor field 1=4（正常执行；系统触发可为 1/2）、field 2=generation 数、field 3=最后 step idx；gen field 2=packed step indices、field 4=execution id | CLI 1.6.1 原生会话库抽样 |
| MCP server 与工具名上限 | `devtools`、`MAX_WIRE_NAME=64` | AGY 的 `mcp_<server>_` 前缀与 CLI 工具名上限 |
| 空闲会话 | `MAX_IDLE_SESSIONS=4`、`IDLE_TTL=20min`、`SWEEP_INTERVAL=60s` | 与 Claude Code 传输一致；单进程约 220 MB |
| 回合与队列 | `TURN_TIMEOUT=180s`、`EVENT_QUEUE=16`、`POLL_INTERVAL=20ms`、`READY_TIMEOUT=50s` | 原 print 模式上限与终端启动上限 |
| PTY 尺寸与弹窗 | 45x140、`DIALOG_COOLDOWN=1s`、`MAX_INTERRUPTS=3` | 常见终端分桶与有界弹窗处理 |
| 并发 | `MAX_WORKERS=4`，预热保留 2 个许可 | 保持 worker-yield 契约 |
| 终端默认值 | ghostty、1.0.0、truecolor、en_US.UTF-8 | 网关无终端时的遥测默认 |

CLI 自己生成的值（请求 id、标签、`sessionId`、`generationConfig`、User-Agent）一律不由 Mixin 写死。

## 9. 当前实现与本计划的差距

| 位置 | 现状 | 目标 |
| --- | --- | --- |
| `src/runtime/upstream/agy/mod.rs` 的 `AGENT_FILE` 与启动参数 | 自定义 agent `mixin-gateway`，请求为 `custom_agent` | 默认 agent |
| `src/runtime/upstream/agy/mod.rs` 的启动参数 | headless stream-json，每回合一个进程 | TUI 常驻进程 |
| `src/runtime/upstream/agy/history.rs` 的 `trajectory_meta` 写入 | 每回合新的 `trajectory_id` | 按线程稳定 |
| `src/runtime/upstream/agy/history.rs` 的步骤写入 | 仅写 payload，无元数据 | 补齐元数据与 executor / gen 元数据 |
| `src/core/provider/agy/mod.rs` 的 `wire_policy_for_model` | 用 1.5.20 快照替换 systemInstruction | CLI 原生 systemInstruction，客户端指令进入规则文件 |
| `src/runtime/gateway/provider.rs` 的 `needs_gemini_http` | 静默切换到 HTTP | 删除，按 §5 明确处理 |
| `src/runtime/upstream/agy/mod.rs` 的 `send_gemini_http` | Mixin 构造模型请求 | 删除 |
| 客户端历史文本 | 原样写入 | 脱敏与改名 |
