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

每个新用户轮次进入 `mode: orchestration` 的 Fusion 路由时，网关在零额外 LLM 调用开销下完成规划并执行：

1. **对话级打分**：扫描最近最多 4 条用户消息（跳过工作区注入块）、声明的编码工具、工具调用轨迹与近期报错/用户纠错信号，计算 `complexity`（0–100）、`verifiability`（0–100）、`failure_pressure`（0–100）与上下文 token 估算。
2. **Effort 档位与策略表（Policy-as-Data）**：按 `effort`（`standard` / `high` / `max`，默认 `high`）加载版本化决策表（可在配置中通过 `policy` 字段自定义，启动与保存时严格校验版本、维度边界、评分阈值、推理档位与**末条显式无条件兜底规则**），自上而下命中首条规则并记录 `rule_id`：
   - **`Single`**：单模型直接流式作答（绝大多数日常问答与常规续写直接落在此处，低延迟且保留缓存）。
   - **`Cascade`**：高效 `fast_model` 先起草（含拟调用工具），只读 `judge_model` 给出 1–5 分；若草稿完整且 `score >= cascade_accept_score`（`standard`/`high` 默认 3，`max` 默认 4）直接采纳并回放，否则（含 `max_output_tokens` 截断草稿）将草稿与修复意见交由 `final_model` 修复。
   - **`Critique`**：由当前 Root 模型（`final_model`）先起草，再从 `critic_models` 并行挑选至多 1–3 位优先**跨模型家族**的只读 Critic 评审；若全部成功 Critic 一致 `approve` 且草稿未截断、达到最小评审数，直接短路返回草稿；任一 Critic 提出有效修订意见即由原 Root 模型完成修订；若截断草稿需直接回放，保持原 `response.incomplete` 状态与原因。
3. **Prompt Cache 粘性 Root 与按调用续调归属**：
   - 评审与裁判始终运行在只读旁路，不接管主对话上下文；修复与评审上下文在尾部拆分为固定的 `developer` 指令消息与独立的 `user` 不可信数据消息，既不污染 `system` / 前缀缓存，也不提升外部模型评语的指令权限。
   - 同一会话的后续轮次默认保留当前温热的 Root 模型；只有当历史较短、缓存已冷却/压缩，或任务复杂度跃迁 / 报错压力足以抵消重算前缀成本时才切换 Root。
   - 网关按 `call_id` 与 `response_id` 精确记录每次回复的实际处理模型：同一轮或并发交错的工具续调（以及无会话头的增量续调）都会准确回到发出该工具调用的原模型，仅在未命中时回退到会话粘性 Root 或默认模型。
4. **工作区工具授权边界**：
   - `critic_tools.enabled` 默认关闭（`false`）。仅在显式开启 **且** 工作区通过 `critic_tools.allowed_roots` 绝对路径白名单校验（或来自本机回环受信头 `x-codex-mixin-workspace`）时才向 Critic 提供只读宿主文件工具；可通过 `critic_tools.allowed_models` 进一步限定允许接收工作区内容的模型。
5. **健康感知、半开探测与可观测降级**：
   - 规划前检查路由可用性、带指数退避的瞬态失败冷却与带 TTL 的插件 `HealthStore`（与持久化累计用量统计解耦，避免历史错误永久饿死已恢复模型）；冷却期满后自动放行单次并发受控的半开恢复探测，探测成功即恢复正常流量。
   - 任一 `Cascade` 或 `Critique` 关键角色不健康时自动跳过不健康模型，并按健康度、会话缓存亲和、任务复杂度匹配与价格排序降级为健康的 `Single` 模型；每次决策、跳过模型与降级均记录结构化日志与内存指标计数。
6. **旧配置自动升级**：加载旧版 `fusion_profiles` 时自动兼容 `panel_models` → `critic_models`、`panel_tools` → `critic_tools`，并为缺少 `effort` 的旧配置补齐默认 `effort: "high"` 与推断的 `fast_model`；新版显式留空 `fast_model`（Auto）跨重载保持 `None` 并在运行时按模型单价动态择优。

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
