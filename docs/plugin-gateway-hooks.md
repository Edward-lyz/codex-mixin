# 网关回调与重试

面向插件作者。清单使用 schema 2，运行时使用 Node stdio。下面的扩展使用 API 1.1 的能力协商，不改变旧的 1.0 握手。用目标二进制的 `codex-mixin --no-tui interface --json` 查看 `plugin_platform.callback_methods`。同一插件可同时注册多个回调。

## 名称与授权

| 出现位置 | 示例 | 谁使用 |
| --- | --- | --- |
| `serve({ mixin: { … } })` | `mixin.gateway.onAttempt` | 作者提供函数 |
| 回调参数 `{ mixin, input, signal }` | `mixin.gateway.retry()` | 作者返回宿主可验证的决定 |
| JSON-RPC | `gateway.on_attempt` | SDK 和宿主交换消息。原来的 `handlers['gateway.on_attempt']` 写法仍可用 |
| 清单、安装授权 | `gateway.on_attempt@1` | 声明和批准能力。后缀是这项权限的契约版本 |

SDK 拒绝同一处理器同时注册两次，也拒绝拼写错误的嵌套处理器。新增回调时，清单必须显式声明授权。用户可以不批准可选能力。不要将上一次调用的 `mixin` 对象保存在全局变量里。

## 最小模型拦截插件

将官方 SDK 与下列两个文件放入同一目录。这个例子只对 `oneapi` 的 `opus-5.5` 生效，按上游报告的名称末尾判断。真实规则先查看模型指纹插件导出的实测名称。模型名只是上游声明，两个渠道若返回相同名称，应改用独立目标配置。

`mixin-plugin.json`

```json
{
  "schema_version": 2,
  "plugin_api": {"major": 1, "min_minor": 1, "max_minor": 1},
  "id": "reported-model-guard",
  "name": "Reported model guard",
  "version": "1.0.0",
  "description": "Retry a selected model before delivery.",
  "kinds": ["middleware"],
  "runtime": {"kind": "node_stdio", "entry": "index.mjs"},
  "capabilities": {},
  "permissions": {},
  "requires": ["gateway.on_attempt@1"]
}
```

`index.mjs`

```js
import { serve } from './mixin-sdk.mjs'

serve({
  mixin: {
    gateway: {
      onAttempt({ mixin, input }) {
        const blocked = input.provider_id === 'oneapi' &&
          input.model_id === 'opus-5.5' &&
          /-channel-b$/i.test(input.reported_model ?? '')
        return blocked ? mixin.gateway.retry() : mixin.gateway.accept()
      },
    },
  },
})
```

```sh
codex-mixin --no-tui plugin validate ./reported-model-guard --json
codex-mixin --no-tui plugin install ./reported-model-guard --grant gateway.on_attempt@1 --json
```

## 一个请求的顺序

```mermaid
flowchart TD
    A[规范化请求] --> B[onBegin]
    B --> C[onRoute 排列已配置候选]
    C --> D[onAccount]
    D -->|跳过| N[下一候选]
    D -->|允许| E[onRequest / onProvider / onHeaders]
    E --> F[脱敏、转换协议、选择凭据并发送]
    F --> G[等待上游原始模型名或首个输出]
    G --> H[onAttempt]
    H -->|重发一次| F
    H -->|切换| N
    N --> D
    H -->|拒绝| R[终止本轮]
    H -->|通过| I[onEvent / onResponse]
    I --> J[交付与 onFinish 通知]
```

- `mixin.gateway.onBegin` 在本轮选择候选之前运行，接收规范化的 Responses 正文。可返回 `{body,state}`。本轮的请求、路由、账号、供应商、头、尝试和事件回调可以在结果中更新 `state`。宿主只把它交给同一请求中同一安装的后续回调，最多 64 KiB。取消和请求结束会释放状态。
- `mixin.gateway.onRoute` 接收 `source`、`candidates` 和按相同顺序排列的 `seats`。返回 `mixin.gateway.order([1,0])` 可交换两个候选。返回值必须是完整的下标排列，不能追加目标。无故障转移配置时不调用。已有 `route_hint@1` 仅影响备用候选。
- `mixin.gateway.onAccount` 在尝试前接收目标和不透明引用。`mixin.gateway.skip()` 跳过该候选。单个自定义密钥目标只能依赖提供商身份，浏览器会话槽的引用会随登录批次变化。名称相同的上游内部渠道不会自动变成两个账号。
- 旧 `mixin.gateway.onRequest` 保留原有信封。新 `mixin.gateway.onProvider` 另提供当前候选的来源、请求 ID、是否还有候选以及同插件的私有状态。默认正文改写仅限 `instructions`、`input`、`messages` 和 `system`。返回 `{deny:true}` 表示拒绝。另一候选始终从本轮请求重新准备。
- `mixin.gateway.onHeaders` 只接收元数据。返回 `{headers:{"x-mixin-trace":"demo"}}`，最多 16 个自定义元数据头，每个值最多 1024 字节。宿主不向回调发送客户端凭据、请求头或带查询串的 URL。
- `mixin.gateway.onAttempt` 在任何字节交付给客户端之前执行。输入有 `provider_id`、`model_id`、`reported_model` 和 `replayed`。上游未及时报告有效模型名时，收到 `null`。决策可选 `accept()`、`retry()`、`failover()` 或 `reject()`，冲突按拒绝、切换、重试、放行的顺序处理。重试丢弃首个流，保留请求准备结果，每个目标最多额外发送一次。重复命中时该目标失败。已经交付的回复不能撤回。重发可能再次消耗额度，托管工具可能产生副作用。
- `mixin.gateway.onEvent` 逐个接收规范化事件，`mixin.gateway.replace(body)` 替换同类事件，`drop()` 跳过单个事件。丢弃终态会产生显式失败。宿主同步处理正文、函数参数和自定义工具输入增量对应的完成快照，避免终态重新带回删除的文本。隐私保护使用[专用脱敏路径](plugin-privacy.md)。
- `mixin.gateway.onResponse` 处理终态中的完整响应对象。替换时保留 ID 和状态。只改终态不会影响之前已发的增量。
- `mixin.gateway.onFinish` 在终态或取消时收到 `success`、`request`、`response` 和同插件 `state`。它异步执行，无法改变已交付结果。每代网关的并发通知有上限，超出正文预算时以 `truncated:true` 代替正文。可靠计费仍需使用供应商账单。
- `mixin.gateway.onSignIn` 是独立的登录状态通知，见[账号管理](plugin-checkin.md)。
- `mixin.gateway.onUsage` 从每个插件独立的限长队列接收用量、成本、时延和结果摘要。队列满时丢弃记录，不阻塞主请求。即使供应商未返回 token 计数，仍会通知一次结果，缺失字段为 null。

账号池和路由策略可独立启用。路由插件使用 `input.seats` 中的 `account_ref` 配合 `mixin.gateway.selectAccount(ref)`，只对当前尝试生效。供应商须同时批准账号池和实际请求操作使用同一凭据槽。命名策略使用 `serve({strategies:{…}})`，由普通设置 `route_strategy` 选择。策略与直接注册 `onRoute` 互斥。命名策略返回 `mixin.gateway.order(indices)`，不能注入未配置的目标。

处理正文的改写回调需 `read_body` 和 `mutate_body`。只观察结束正文需 `read_body`。授权前请核对插件来源。回调执行时不向其他插件传递账户凭据。

## 客户端上下文与参数授权

生命周期回调接收客户端的 `protocol`、标准入口 `path` 与原始 `stream`。内部仍然按 Responses 流处理。非流式调用即使在网关内部转为流，插件看到的客户端标记也为 `false`。候选与传输使用同一客户端信息，账号、事件和整包回调通过 `input.context` 取得。调用方标签与客户端报告的目录只作提示。

- `session`、`subagent` 和 `parent_subagent` 是按调用方和网关密钥编号隔离的引用。支持 Codex、Claude Code、OpenCode 的主从关系，生成标题等辅助调用不算新子代理。标识缺失时对应字段可以为空。
- `onBegin` 和 `onFinish` 的 `origin` 表示 `local`、`gateway-key` 或 `remote`。只有宿主确认的环回连接且没有转发标记，才可能归为本机。匹配到网关密钥时 `key` 最多有公开编号及名称。供应商回调中的 `origin` 则是目标的协议和主机。
- `query` 是最近用户消息的文本片段，跳过环境和指令通知，最多 16 KiB。`cwd` 只取请求内环境通知的 `<cwd>`，最多 4096 字节。两项均可能为空。请求正文仍受原有授权控制。
- `gateway.model_map@1` 允许 `mixin.gateway.onBegin` 使用 `mixin.gateway.replace({...input.body, model: "m2-primary"})`。目标必须是同一供应商已启用的目录模型。宿主重新解析模型并保留客户端原名，映射结果不递归选路。跨供应商故障转移由 `onRoute` 重排既有候选。
- `gateway.request_options@1` 允许 `onBegin` 和 `onProvider` 改写或删除采样和输出选项。支持 `temperature`（0–2）、`top_p`（0–1）、正整数 `top_k` 和 `max_output_tokens`、布尔 `parallel_tool_calls`、`reasoning` 的 `effort` 与 `summary`、`service_tier`。还可以给已声明的对象工具参数补缺失的空 `required` 数组。不能增删工具、修改工具名、放宽既有必填项或改写 `tool_choice`。最终出站仍按目标协议和采样策略处理。

这两项附加授权使用原回调，不新增同名 RPC。模型、档位或输出上限变化可能改变费用。原来的 `onRequest` 只允许改写对话字段。

## Provider 自管传输

默认路径由 `mixin.provider.prepareRequest` 准备 URL、请求头与补丁，Rust 发送。选择自管传输时声明 `provider.http@1`、`provider.fetch@1`、`fast_path_http:false` 与正文读写权限，使用 `provider.fetch:KEY` 单独授权凭据。保留 `mixin.provider.listModels`。

```js
async function fetchProvider({ input, mixin, signal }) {
  return fetch(input.url, {
    method: input.method,
    headers: {
      ...input.context.headers,
      authorization: 'Bearer ' + mixin.credentials.get('key'),
      'content-type': 'application/json',
    },
    body: JSON.stringify(input.body),
    signal,
    redirect: 'error',
  })
}
```

将该函数注册为 `mixin.provider.fetch`。插件返回原生 `Response`。SDK 负责按需读取、分块与关闭，不需要手写 `provider.fetch_read`。宿主检查目标来源，只转交受限响应元数据。Node 插件是受信任的程序，网络授权约束宿主发起的请求，无法沙箱化插件自行启动的本机进程或网络连接。自管传输自行负责令牌续期及协议翻译。网关重试会再次调用插件。

## 空回复

`onEvent` 或 `onResponse` 可在成功完成事件上返回 `mixin.gateway.fail('empty_reply')`。宿主保留响应 ID，发送 `response.failed`，错误类型为 `empty_reply`。该操作本身不会重发请求。市场插件 `empty-reply` 使用事件回调，同时覆盖流式与由网关收集的整包响应。

## 验收

从 Mixin 仓库根目录运行下列离线用例。

```sh
cargo test --locked --test native_plugins -- reported_model_guard route_and_request_lifetime scoped_provider_fetch
```

用例通过真实 CLI、Node 子进程和本机网关验证丢弃首个流、重发上限、目标排序、请求状态关联、取消、权限撤销和事件替换。
