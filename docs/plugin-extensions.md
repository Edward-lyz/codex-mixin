# 可组合扩展：在插件包里定义业务

先检查 CLI 和运行网关的程序。两者的 `interface --json` 都应在 `plugin_platform.implemented_capabilities` 中列出 `extensions.plan@1`。升级网关后再安装扩展包。旧市场条目保留兼容包；不带授权的市场安装继续选择兼容版。

## 一个只读指标

把以下内容存为 `./attempts/mixin-plugin.json`。此包不启动进程，不申请正文、凭据、探测或健康写入权限。

```json
{
  "schema_version": 2,
  "plugin_api": {"major": 1, "min_minor": 0, "max_minor": 0},
  "id": "attempts", "name": "Attempts", "version": "1.0.0",
  "description": "Count observed provider attempts", "kinds": ["observer"],
  "runtime": {"kind": "declarative"},
  "requires": ["extensions.plan@1", "observe.attempt@1", "metrics.own@1", "ui.view@1"],
  "ui": {"slots": ["plugin_detail"]},
  "extensions": [
    {"id": "events", "type": "subscription@1", "event": "attempt.finished", "fields": ["count"]},
    {"id": "requests", "type": "counter@1", "from": "events", "sum": "count"},
    {"id": "detail", "type": "view@1", "slot": "plugin_detail",
     "cards": [{"label": "Attempts", "translations": {"zh": "上游尝试"}, "value": "requests"}]}
  ]
}
```

在包含 `attempts` 的目录执行。先审查 `source`、`artifact`、`permissions` 和 `added`，再将预览中的摘要代入安装命令：

```sh
codex-mixin --no-tui plugin plan ./attempts --json
codex-mixin --no-tui plugin install ./attempts --approve-plan '<plan_digest>' \
  --grant extensions.plan@1 --grant observe.attempt@1 --grant metrics.own@1 --grant ui.view@1 \
  --grant-scope events --grant-scope requests --grant-scope detail --json
codex-mixin --no-tui plugin query attempts --metric requests --json
codex-mixin --no-tui plugin view attempts --locale zh-CN --json
codex-mixin --no-tui plugin explain attempts --provider example --model m1 --json
```

首次查询 `read_status` 为 `no_data`。发起一次受支持的网关请求，等后台持久化后再查。已采样的零值是 `ok` 和 `0`。传 `--max-age-secs 300` 可将最后一次落盘超过五分钟的结果标记为 `stale`，同时保留累计值。未授权或状态文件不可读时命令失败，`--json-errors` 分别返回 `permission_denied` 或 `unavailable`，`stage` 为 `query`。

`explain` 中的 `eligible` 是静态命中该目标的注册 ID，`events` 标识订阅的事件。账本里的 `finalized` 是已处理的事件数，`matched` 是有脱敏命中的事件数，`missing_samples` 是缺少投影字段的事件数。`host_dropped_events` 是宿主级队列丢弃数。持久化或回调失败可查 `plugin logs attempts --json` 的 `extension_error`。

## 组成规则

每个包最多 128 个注册项，ID 在包内唯一。每个注册项均为必需范围；`optional` 只用于可降级的独立能力。`plugin plan` 不执行插件代码。包内容、来源、安装记录变化会使旧审批失效。升级用 `plugin plan --update ID --json` 和 `plugin update ID`，对新增范围补充 `--approve-plan` 和 `--grant-scope`。使用 `--json-errors` 区分 `stale_plan` 与 `permission_denied`。

| 注册 | 权限与语义 |
|---|---|
| `transform@1` | `request.policy@1`，配合 `declarative.rules@1`、正文读写权限。`rule` 选同包规则 ID 或 `*`。流过滤和可逆替换还要 `stream.policy@1`。多个扩展同时写一个字段会在发送前被拒绝。 |
| `subscription@1` | `attempt.finished` 需 `observe.attempt@1`；`turn.finished` 需 `observe.turn@1`。`providers`、`models` 为精确匹配列表，空表示不限。一个客户端回合可有多次尝试，例如鉴权重发。 |
| `counter@1`、`ratio@1` | `metrics.own@1`。计数器对 `from` 订阅投影的 `sum` 字段求和，或对 `保护注册ID.masked`、`保护注册ID.restored` 的 `count` 求和。比率引用两个计数器 `numerator`、`denominator`，分母为零返回 `null`。 |
| `view@1` | `ui.view@1`。`cards` 绑定本包计数或比率；`percent:true` 显示百分数。`slot` 同时列入 `ui.slots`。目标行由 Node 的 `ui.render` 处理，另需 `ui.target@1`。 |
| `action@1` | `operation.bind@1`。同名 `ui.actions` 项必须标记 `dangerous:true`，执行加 `--confirm`。`metrics.reset` 的 `targets` 只能包含本包计数器；`health.clear` 只清自己的建议，另需 `health.suggest@1`。 |
| `state@1` | `state.own@1`。一个受版本控制的 JSON 文档，最多 64 KiB；写入须匹配操作 ID 和当前修订。 |
| `route_hint@1` | `route.hint@1`。`source` 对应已配置的故障转移来源，`prefer` 只能重排已有备用目标。保留首选和粘性选择；多包偏好冲突沿用原顺序。可用于优先同地域或低成本备用模型。 |
| `context_hint@1` | `context.hint@1`。`model` 对应请求模型，`window_tokens` 只可收紧上下文窗口，取宿主与各建议的最小值。可用于保留输出空间或限制长会话成本。 |
| `interval@1` | `task.interval@1`。每包一个 `seconds`，范围 60–86400，首次等一个周期；可做周期汇总或过期清理。可选 `fetch_json` 需 `service.read@1`、`permissions.upstream_origins` 和 `--grant-origin`。宿主只 GET 固定无查询串 URL，可读取服务状态或公开版本信息。HTTPS（回环允许 HTTP），不跟随重定向、不传凭据，限 5 秒、64 KiB。 |

投影 `fields` 支持 `count`、`outcome.error`、`outcome.empty_reply`、`timings.ttft_ms`、`timings.total_ms`、`target.provider_id`、`target.model_id`、`usage.input_tokens`、`usage.cached_tokens`、`usage.output_tokens`、`usage.reasoning_tokens`。只在尝试事件里单独授权 `observe.reported_model@1` 才能读 `reported_model`。同一订阅同时要求输入和缓存计数时，缺任一就不计两者。100/80 和 900/90 两次输入/命中得到 170/1000，即 17%。

## 后台处理器

可信 `node_stdio` 可同时声明宿主原生规则。`handler:true` 才把所选字段交给 `extension.attempt` 或 `extension.turn`。`input` 含 `id`、`operation_id` 和扁平 `fields`。周期任务为 `extension.tick`，有获批读取时输入另含 `snapshot`。每个安装有独立的 256 项队列，回调超时 5 秒；观察是尽力投递，不能作为计费依据。

声明 `state@1` 时，输入另含 `state:{revision,version,target_version,value}`。返回 `state_update:{operation_id,expected_revision,value}`；宿主复核授权和修订后提交。升级已写入状态的版本时，候选包在临时目录握手并执行 `extension.migrate`，同样返回 `state_update`。失败保留旧安装。`health_suggestion` 单独要求 `health.suggest@1`，宿主绑定事件目标、来源与过期时间，定时任务不能代写健康记录。一个来源的恢复不会覆盖其他来源的告警。

流式还原按输出项、文本块和工具调用分别处理，交付终态前结算；完整快照补缺但不重复计数。官方 Responses 对需要保护却无法安全检查的输入拒绝转发；原生 Messages 的不透明直通不能依赖只读观察。旧版全局脱敏数保留原口径，不分摊给新安装。

新版宿主记录市场索引地址。同一索引、相同直链或同一本地目录的指纹包可迁移旧账本。若旧宿主只保存了市场 ID，无法核实原索引，则保留原文件、不自动复制。参见[真实 CLI 与网关用例](../tests/native_plugins/plan.rs)和[重试、状态迁移用例](../tests/native_plugins/v2.rs)。
