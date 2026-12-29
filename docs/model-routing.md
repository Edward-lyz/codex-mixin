# 模型路由

模型路由回答一个问题：客户端请求模型 A 时，网关实际把请求交给谁。每条路由由
**入口模型**（客户端请求的模型）标识，共三种：

| 类型 | 入口模型 | 行为 | 存储 |
|---|---|---|---|
| 融合 `fusion` | 虚拟模型 `auto/<id>` | 按每轮对话复杂度、可验证性与 Prompt Cache 热度自适应调度 `Single` / `Cascade` / `Critique` 工作流与各角色推理档位；支持 `standard` / `high` / `max` 档位、健康感知降级与会话粘性 Root；同一轮内的工具续调直达当前活跃 Root 模型 | `fusion_profiles`，`mode: orchestration` |
| 定时 `schedule` | 虚拟模型 `auto/<id>` | 按本地时间选择模型（1–24 个不重叠时段，跨零点可用），时段外走默认模型 `final_model` | `fusion_profiles`，`mode: time_rotation` |
| 故障转移 `failover` | 已有 provider 模型或 `official:<slug>`；设置 `id` 时另有虚拟模型 `auto/<id>`（源必须是 provider 模型） | 源模型失败时按顺序改用 1–4 个备用模型 | `failover_routes` |

模型引用统一为 provider 目录 slug 或 `official:<slug>`；路由不能引用虚拟模型，
因此不会形成环。旧入口 `mixin/fusion/<id>` 仍可解析。

## 自适应融合（Fusion）规则

每次收到新的用户请求，网关根据最近的对话选一次执行路径，选路本身不调用模型。工具调用和结果续传属于同一轮。内置策略参考 [GitHub Copilot Fusion 的公开流程](https://blog.github.com/ai-and-ml/copilot-fusion-1-among-coding-agents-at-one-third-the-cost/)和[档位说明](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)。具体打分规则、模型池和健康排序由 Mixin 在本地实现。

| 内置档位 | 工作流 | 评审上限 |
|---|---|---:|
| Flash（`standard`） | 只用 Single。常规任务优先快速模型，复杂任务可直接用主力模型 | 0 |
| Plus（`high`） | Single、Cascade、Critique | 2 |
| Max（`max`） | Single、Cascade、Critique，复杂且可验证的任务更早进入评审 | 3 |

自定义 `policy` 会替换内置策略表。下面的默认值适用于未自定义策略的配置。

1. **对话级打分**：扫描最近最多 4 条用户消息（跳过工作区注入块）、声明的编码工具、工具调用轨迹与近期报错/用户纠错信号，计算 `complexity`（0–100）、`verifiability`（0–100）、`failure_pressure`（0–100）与上下文 token 估算。
2. **Effort 档位与策略表（Policy-as-Data）**：按 `effort`（`standard` / `high` / `max`，默认 `high`）加载版本化决策表（可在配置中通过 `policy` 字段自定义，启动与保存时严格校验版本、维度边界、评分阈值、推理档位与**末条显式无条件兜底规则**），自上而下命中首条规则并记录 `rule_id`：
   - **`Single`**：单模型直接流式作答（绝大多数日常问答与常规续写直接落在此处，低延迟且保留缓存）。
   - **`Cascade`** 由 `fast_model` 起草，只读 `judge_model` 按 1–5 分评分。内置策略直接采纳达到 3 分的完整草稿，低于 3 分或草稿截断时交给 `final_model` 修订。自定义策略沿用配置的 `cascade_accept_score` 和裁判显式要求返工的规则。
   - **`Critique`** 由当前主模型起草。各只读评审独立、并行检查同一份工作，排除已识别的同家族模型。无法识别家族的自定义模型按上游模型 ID 区分。没有可用评审时降级为 Single。评审达到最低数后，原主模型综合全部意见完成一次修订，可以保留已正确的实现。部分评审失败时仍交还有效的改动建议。无有效结果时直接回放原稿，保留截断状态。
   - 评审按参与顺序分工。第一位从调用方追到最终结果，检查其他出口。第二位从需求独立推导反例。第三位检查兼容性和回归风险。人数由档位、配置和可用性决定。
   - 每条意见包含文件、符号、触发条件、预期、实际行为、建议和验证方法。网关仅使用这位评审成功取得的结果核对引用。从文件开头读取的内容里有唯一整行匹配时，附上行号。只在同一文件的 Git 补丁新增行里匹配时，注明依据是差异记录。其他引用保留为待核实，不额外读取文件。
   - 主模型逐项核对反例，定位实际行为最早偏离需求的位置。判断依据应独立于本次改动，能区分修复前后的表现。旧版结构化意见缺少验证方法时，网关可以用已有的触发条件、预期和实际结果组合出核对步骤。缺少必要信息的条目会被跳过。修复建议有误时，主模型可保留有效反例并采用其他方案。
3. **Prompt Cache 粘性 Root 与按调用续调归属**：
   - 评审与裁判始终运行在只读旁路，不接管主对话上下文；修复与评审上下文在尾部拆分为固定的 `developer` 指令消息与独立的 `user` 不可信数据消息，既不污染 `system` / 前缀缓存，也不提升外部模型评语的指令权限。
   - 同一会话的后续轮次默认保留当前温热的 Root 模型；只有当历史较短、缓存已冷却/压缩，或任务复杂度跃迁 / 报错压力足以抵消重算前缀成本时才切换 Root。
   - 网关按 `call_id` 与 `response_id` 精确记录每次回复的实际处理模型：同一轮或并发交错的工具续调（以及无会话头的增量续调）都会准确回到发出该工具调用的原模型，仅在未命中时回退到会话粘性 Root 或默认模型。
   - 热重载使旧模型绑定失效时，未改变的 Fusion 配置只保留待评审会话、任务指纹、待返回的工具调用 ID 和已用起草时间。客户端完整重放用户请求、工具调用和结果时，须同时匹配明确的会话、原任务和调用 ID，才能按当前权限恢复评审。单独的工具输出不用于推断原任务。
   - 主模型修订时仍可多次调用工具。完整重放中，只有客户端、会话、上下文缓存键、原任务和待返回的调用 ID 都匹配，才会重新附上本轮的评审要点。每次沿用约 6,000 字符的证据预算，省去原稿，不重复评审。定稿、新任务或绑定失效时清除这些临时意见。
   - Cascade 的 `timeout_ms` 是本轮快速模型的累计起草预算。每次工具续调只使用剩余时间，客户端执行命令和等待下一次请求的时间不计入。预算耗尽时由主力模型接管当前工作，不再等待一个未完成的草稿给裁判打分。累计耗尽本身不触发模型冷却。裁判和评审仍分别计时。
   - 评审材料关联编辑请求与工具结果，并把长命令的后续输出关联回原命令。已识别的失败补丁只保留诊断，不能作为已生效的改动。关闭中间展示时，HTTP 状态提示使用 SSE 注释，不写入模型回答。
4. **工作区工具授权边界**：
   - `critic_tools.enabled` 默认关闭（`false`）。仅在显式开启 **且** 工作区通过 `critic_tools.allowed_roots` 绝对路径白名单校验（或来自本机回环受信头 `x-codex-mixin-workspace`）时才向 Critic 提供只读宿主文件工具；可通过 `critic_tools.allowed_models` 进一步限定允许接收工作区内容的模型。
5. **健康感知、半开探测与可观测降级**：
   - 规划前检查路由可用性、带指数退避的瞬态失败冷却与带 TTL 的插件 `HealthStore`（与持久化累计用量统计解耦，避免历史错误永久饿死已恢复模型）；冷却期满后自动放行单次并发受控的半开恢复探测，探测成功即恢复正常流量。
   - 任一 `Cascade` 或 `Critique` 关键角色不健康时自动跳过不健康模型，并按健康度、会话缓存亲和、任务复杂度匹配与价格排序降级为健康的 `Single` 模型；每次决策、跳过模型与降级均记录结构化日志与内存指标计数。
6. **旧配置自动升级**：加载旧版 `fusion_profiles` 时自动兼容 `panel_models` → `critic_models`、`panel_tools` → `critic_tools`，并为缺少 `effort` 的旧配置补齐默认 `effort: "high"` 与推断的 `fast_model`；新版显式留空 `fast_model`（Auto）跨重载保持 `None` 并在运行时按模型单价动态择优。

## 官方订阅额度保护

网关默认给 ChatGPT（Codex OAuth）、Antigravity（AGY）和 Claude Code 官方订阅保留最后 1% 的额度。当前模型适用的任一有效窗口剩余 ≤ 1% 时，网关会停止向该账号发送新请求。已配置故障转移的请求按原顺序尝试备用模型，否则 HTTP 返回 429，Responses WebSocket 返回 `response.failed`。API Key 和第三方兼容服务不受影响。

ChatGPT 使用 Codex 主额度的短期和长期窗口。AGY 分别检查 Gemini 和第三方模型组。两者按账号缓存查询结果 30 秒，单次查询最多等待 2 秒。Claude Code 使用最近回复记录的同账号额度。窗口重置后旧读数失效，查不到额度时继续放行。`codex-mixin quota --json` 保留上游实测值。

## 故障转移规则

故障转移是显式回退，触发条件、上限和可见状态都是固定的：

- 触发：在向客户端输出任何内容之前，出现以下任一情况就改用下一个模型：
  请求返回任何错误（包括 4xx）；流里先出现 `error` 或 `response.failed`
  事件（例如订阅额度用尽时在 HTTP 200 流内报 429）；30 秒内没有任何输出。
- 新建路由、添加备用或改选主模型时，普通 provider 的新选模型必须在当前可路由目录中，否则不会保存。编辑已有路由时，可以保留下架成员、调整备用顺序，或把可用备用换成主模型；停用状态不会绕过对新选模型的检查。
- 模型下架或不再可路由时，该成员在原有顺序中产生解析错误，不发上游请求；切换、错误记录和最终错误仍由原策略决定。只要还有可用成员，刷新模型目录不会停用故障转移路由；缺失成员仍显示在 `codex-mixin route list --json` 的 `missing_models` 中。已停用的路由不会自动开启。
- 策略中的最后一个成员：不设首字超时，一直等待；报错时把错误原样返回给客户端。
- 等待首个输出期间缓冲的事件按原顺序回放，成功的流到达客户端时内容不变。
- 上限：按顺序尝试备用列表，每个备用模型最多一次，备用模型自身的故障转移不级联。
- 可见：每次切换写 `warn` 日志 `model failover`；成功后流的第一个事件是一条
  reasoning summary 状态（`item_id: failover_status`），写明哪个模型失败、改用谁。
  客户端看到的 `model` 字段保持为请求的模型。
- 覆盖范围：所有经 `GatewayExecutor::send_round` 的请求，包括 Responses HTTP/WS、
  Chat Completions、Gemini、Anthropic 转 Responses 以及上下文引擎的内部回合。
  官方模型配置故障转移后不再走透传，改走网关计划路径以便观察上游状态。
  Anthropic 原生透传（不经过请求计划）不在覆盖范围内。

## CLI

```sh
codex-mixin route list --json
codex-mixin route models --json
codex-mixin route get --model auto/night --json
codex-mixin route set --route-json '{"kind":"fusion","id":"coding","effort":"high","fast_model":"gpt-5.4-mini-openai","critic_models":["gpt-5.4-openai","gemini-3-pro-agy"],"judge_model":"gpt-5.4-mini-openai","final_model":"claude-opus-4-6-anthropic"}'
codex-mixin route set --route-json '{"kind":"failover","source":"official:gpt-5.5","fallbacks":["deepseek-v4"]}'
codex-mixin route set --replace-model auto/old --route-json '{"kind":"schedule","id":"night",...}'
codex-mixin route delete --model official:gpt-5.5
```

`--route-json` 是带 `kind` 标签的对象：`fusion` / `schedule` 的其余字段与
`FusionProfile` 相同（`mode` 由 `kind` 决定，`fusion` 支持 `effort`、`fast_model` 与可选 `policy`），`failover` 为 `{source, fallbacks}`。
`list` 与 `get` 的每一项额外带 `model`（入口模型）。`--replace-model` 用于编辑时
改名或改类型，在一次提交中替换旧路由；若新入口已属于另一条路由，两条都不会改动。保存只写配置；生效需要
`service restart --managed` 或 `config apply`。

旧的 `fusion get|set|delete|models` 子命令保留兼容。`interface --json` 的
`capabilities.model_routes` 表示可用 `route` 子命令。

## 控制台

macOS、Windows、Linux 桌面端与 Web 控制面板的「模型路由」页统一管理三种路由：左侧列出现有路由
（入口模型、档位与目标摘要），点「新建」选择融合、定时或故障转移，右侧表单编辑
该类型需要的字段（Fusion 支持切换 `Standard` / `High` / `Max` 档位、可选指定 `Fast` 日常/草稿模型，以及配置 Critic / Judge / Root 模型）。保存调用 `route set`，删除调用 `route delete`，随后自动
`config apply` 重启网关并刷新 Codex 模型目录。菜单栏与托盘中原来的「Fusion 设置」
入口改为打开这一页；Windows 的 `--page=fusion` 仍兼容并映射到模型路由页。
