# 模型路由

模型路由回答一个问题：客户端请求模型 A 时，网关实际把请求交给谁。每条路由由
**入口模型**（客户端请求的模型）标识，共四种：

| 类型 | 入口模型 | 行为 | 存储 |
|---|---|---|---|
| 融合 `fusion` | 虚拟模型 `auto/<id>` | 会话中每个新用户轮次并行询问 1–8 个面板模型（附带有界的历史对话），裁判模型整合，最终模型作答；同一轮内的工具续调直接走最终模型 | `fusion_profiles`，`mode: orchestration` |
| 规划与执行 `coordinator` | 虚拟模型 `auto/<id>` | 规划模型给出一份短计划，执行模型接收原任务与建议并作答 | `fusion_profiles`，`mode: coordinator` |
| 定时 `schedule` | 虚拟模型 `auto/<id>` | 按本地时间选择模型（1–24 个不重叠时段，跨零点可用），时段外走默认模型 `final_model` | `fusion_profiles`，`mode: time_rotation` |
| 故障转移 `failover` | 已有 provider 模型或 `official:<slug>`；设置 `id` 时另有虚拟模型 `auto/<id>`（源必须是 provider 模型） | 源模型失败时按顺序改用 1–4 个备用模型 | `failover_routes` |

模型引用统一为 provider 目录 slug 或 `official:<slug>`；路由不能引用虚拟模型，
因此不会形成环。旧入口 `mixin/fusion/<id>` 仍可解析。

## 规划与执行：一次计划，一次交接

先用 `codex-mixin route models --json` 找到两个真实模型的 ID，然后显式创建并应用：

```sh
codex-mixin --no-tui route set --route-json '{"kind":"coordinator","id":"plan-build","planner_model":"<规划模型 ID>","final_model":"<执行模型 ID>"}'
codex-mixin --no-tui config apply
```

只有请求 `auto/plan-build` 才使用此路由。例如发送 `{"model":"auto/plan-build","stream":true,"input":"给产品说明写一个带验收清单的初稿"}` 到 `/v1/responses`。也可在 Web/桌面「模型路由」选择「规划与执行」。已有路由及普通模型不变。

- 规划模型只收本轮最后一条用户消息中的单段纯文本（最多 32 KiB），不收历史、系统指令、会话 ID、工具定义或工具结果。它没有工具，只返回短计划。计划必须是助手的可见文本；不传递加密思考或隐藏推理。规划失败、超时或输出过大时返回失败，执行模型不会被调用。
- 执行模型收到原请求、原工具，以及标明为不受信任的计划建议。计划不增加工具权限；工具调用和结果延续原有客户端流程，网关不代为执行。
- 两个模型相同、会话链接、上下文引擎启用、带工具结果/多模态/未知历史、要求保存或超出规划输入范围时，直接走执行模型。常规新文本请求无需分类，会增加一次上游调用和首字延迟。
- 原生 Messages 只有简单文本对话参与规划。含工具、签名思考、附加选项或未知块的请求在转换前直通选定的原生 Anthropic 执行模型，保留原始签名和工具结果；执行模型并非原生 Messages 时明确返回 400。Chat Completions 和 Gemini 兼容入口只支持简单文本；无法无损翻译的请求返回 400，不转发。需要完整工具流程时首选 Responses HTTP / WebSocket 接口。正在使用的规划/执行供应商要先从路由移除，才可删除该账号，以免重排 ID 后换错账号。
- **数据与费用**：选择此入口即选择把本轮文本发给这两个模型，它们可以属于不同供应商。客户端只接收执行模型的响应和用量；规划调用也可能计费。网关不把计划作为独立聊天消息返回或写入客户端历史；执行模型可能在回答中引用计划。不要用跨供应商路由处理不能共享的内容。
- 参考 [Antigravity 模型说明](https://antigravity.google/docs/models/) 与 [动态工作流](https://antigravity.google/docs/dynamic-workflows/)。这里只单独配置两个模型，不另设各角色的思考等级，也没有多轮重规划、文件工具或任务分类器；不是 Antigravity 的内部实现，也不保证比直接使用单模型便宜。

## 故障转移规则

故障转移是显式回退，触发条件、上限和可见状态都是固定的：

- 触发：在向客户端输出任何内容之前，出现以下任一情况就改用下一个模型：
  请求返回任何错误（包括 4xx）；流里先出现 `error` 或 `response.failed`
  事件（例如订阅额度用尽时在 HTTP 200 流内报 429）；30 秒内没有任何输出。
- 最后一个模型：不设首字超时，一直等待；报错时把错误原样返回给客户端。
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
codex-mixin route set --route-json '{"kind":"failover","source":"official:gpt-5.5","fallbacks":["deepseek-v4"]}'
codex-mixin route set --replace-model auto/old --route-json '{"kind":"schedule","id":"night",...}'
codex-mixin route delete --model official:gpt-5.5
```

`--route-json` 是带 `kind` 标签的对象：`fusion` / `coordinator` / `schedule` 的其余字段与
`FusionProfile` 相同（`mode` 由 `kind` 决定），`failover` 为 `{source, fallbacks}`。
`list` 与 `get` 的每一项额外带 `model`（入口模型）。`--replace-model` 用于编辑时
改名或改类型，在一次提交中替换旧路由。保存只写配置；生效需要
`service restart --managed` 或 `config apply`。

旧的 `fusion get|set|delete|models` 子命令保留兼容。`interface --json` 的
`capabilities.model_routes` 表示可用 `route` 子命令。

## 控制台

macOS 与 Windows 控制台的「模型路由」页统一管理四种路由：左侧列出现有路由
（入口模型与目标摘要），点「新建」选择融合、规划与执行、定时或故障转移，右侧表单只编辑
该类型需要的字段。保存调用 `route set`，删除调用 `route delete`，随后自动
`config apply` 重启网关并刷新 Codex 模型目录。菜单栏与托盘中原来的「Fusion 设置」
入口改为打开这一页；Windows 的 `--page=fusion` 仍兼容并映射到模型路由页。
