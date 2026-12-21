# 插件工具、网页搜索与页面读取

启用并授权的 Node 插件可以向支持 MCP 的代理提供工具。宿主通过同一条权限链服务 stdio、HTTP 和无界面 CLI。可通过 `interface --json` 的 `capabilities.native_plugin_tools_stdio` 和 `capabilities.native_plugin_tools_http` 发现两个 MCP 入口。

## 使用 Calc

从已检出的官方 market 仓库根目录安装 Calc 2.1.0。Mixin 需支持插件 API 1.1，且本机需有 Node.js 18 或更新版本。

```sh
codex-mixin --no-tui plugin install ./examples/calc \
  --grant ui.action@1 --grant tool.list@1 --grant tool.call@1 --json
codex-mixin --no-tui plugin tools list --plugin calc
codex-mixin --no-tui plugin tools call tool_4_calc_eval --plugin calc \
  --arguments-json '{"expression":"0.1+0.2"}'
```

列表返回 `{"tools":[...]}`。计算结果的 `structuredContent` 包含精确分数和十进制结果。工具不可用时 CLI 返回非零退出码，可用全局 `--json-errors` 获取错误结构。插件的参数错误可作为 MCP 工具结果返回 `isError: true`，自动化调用方应检查该字段。原有 `plugin action calc eval --params-json '{"expression":"0.1+0.2"}' --json` 仍可使用。

在代理的 MCP 配置中添加如下项目。使用代理能找到的 `codex-mixin` 路径，并让代理进程使用安装了该插件的 Mixin 配置。

```json
{
  "mcpServers": {
    "mixin-calc": {
      "command": "codex-mixin",
      "args": ["--no-tui", "plugin", "tools", "mcp", "--plugin", "calc", "--agent", "my-agent"]
    }
  }
}
```

可重复使用 `--plugin ID` 限定插件范围。省略时发现所有已启用且授权的条目。`--agent` 是宿主配置传给处理器的调用方标签。授权、启用状态与包版本按请求检查，禁用或卸载后原名不可调用。MCP 名称采用 `tool_<插件 ID 长度>_<插件 ID>_<本地名>`，搜索和读取分别使用 `search_`、`read_` 前缀。长度字段使 ID 或本地名里的下划线不会造成冲突。MCP 通过 `initialize`、`tools/list` 和 `tools/call` 交互，stdout 专用于 JSON-RPC。

## 通过网关供代理调用

网关运行时，可为已安装的插件开放 Streamable HTTP。以下命令可从任意目录执行，示例使用默认网关地址 `127.0.0.1:8317`。

```sh
codex-mixin --no-tui plugin tools http-access calc loopback --daily-calls 500
```

在代理中添加 Streamable HTTP 服务，地址设为 `http://127.0.0.1:8317/mcp/mixin/tools/calc`。聚合端点为 `/mcp/mixin/tools`。只需要查询和读取时，可配置 `/mcp/mixin/search` 或 `/mcp/mixin/search/<插件 ID>`。各端点使用相同工具名，返回 JSON 响应，通知返回 HTTP 202，GET 返回 405。用 `codex-mixin --no-tui plugin tools http-access calc off` 撤销开放状态。

- 默认 `off`。重装或更新后，需要为新安装再次授权 HTTP。
- `loopback` 仅接受 TCP 对端与 HTTP Host 均为环回的请求，并沿用网关对本地客户端的认证。HTTP 服务拒绝携带 `Origin` 的浏览器请求。带转发头的请求按远程处理。
- `gateway-key` 接受持有效通用网关密钥的客户端，可发送 `Authorization: Bearer <gateway-key>`。局域网也需要密钥。通过 HTTPS 反向代理对外发布时保留客户端转发信息并使用此模式。
- 每个插件每天可接受的 HTTP 调用数默认 500，可通过 `--daily-calls` 调整。搜索、读取和普通工具共享额度，发现请求不计费。额度按 UTC 日重置并持久化，已派发的失败或取消调用也占用额度。超过额度时返回 MCP `isError`。
- `initialize` 响应的 `Mcp-Session-Id` 绑定当前认证和端点。要取消正在运行的请求，用同一认证和端点，在后续 POST 中携带这个会话头并发送 `notifications/cancelled`，其中 `params.requestId` 为原请求 ID。每个会话使用独立的请求 ID。旧客户端仍可直接 POST 请求，由网关超时或连接断开终止在途操作。
- 网关的请求超时覆盖读取请求、发现和执行。超时返回 HTTP 408 并释放执行名额。会话空闲 15 分钟后过期，客户端收到 HTTP 404 时重新初始化。

## 选择系统 Web Search 与 Web Fetch

如果代理希望使用固定的 `web_search` 与 `web_fetch` 工具名，先从 `plugin tools list` 查看已安装的搜索与页面读取插件。用 `PLUGIN:SEARCH_ID` 形式分别设置查询和读取的候选顺序。下例的 ID 均为占位值。

```sh
codex-mixin --no-tui plugin tools web-routes \
  --search main-search:default --search backup-search:default \
  --reader page-reader:default
codex-mixin --no-tui plugin tools list --system-web
codex-mixin --no-tui plugin tools call web_search --system-web \
  --arguments-json '{"query":"MCP documentation","count":3}'
```

带选项的 `web-routes` 命令替换两张列表。单独运行 `web-routes` 可查看当前设置，传 `--clear` 清空。每张列表最多 8 项。只有已启用、具备对应授权、且声明了该 API 的插件才能加入。设置候选只读取工具清单。

将代理的 MCP 地址设为 `http://127.0.0.1:8317/mcp/mixin/web-search`。HTTP 调用仍须满足每个插件的 `http-access` 策略和额度；需要 stdio 时，可启动 `codex-mixin --no-tui plugin tools mcp --system-web`。工具调用从首项开始，跳过不可用或未获准的候选，遇到超时、读取失败或空结果后尝试下一项。任一搜索返回有内容的结果即结束，成功结果的 `vendor` 表示实际来源。所有可用搜索都无匹配时返回空结果，全部尝试失败时返回 MCP 错误。单项最多 8 秒，全链路最多 30 秒。

### 在 Responses 请求内由网关执行

调用 `POST /v1/responses` 时，可用 `{"type":"mixin_web_search"}` 或 `{"type":"mixin_web_fetch"}` 声明网关执行。常规 `web_search` 声明继续走现有供应商托管路径。以下为请求体，替换 `model` 后发送到已配置系统候选的网关。

```json
{
  "model": "example-model",
  "input": "Search for MCP transport documentation and summarize it.",
  "stream": true,
  "store": false,
  "tools": [{"type":"mixin_web_search"}, {"type":"mixin_web_fetch"}]
}
```

网关先将声明投影为函数工具，接到由本轮模型发出的匹配调用后，按系统候选序列执行，再将结果和对应调用 ID 回放给模型。客户端收到统一的 Responses 流，网关内部函数调用和查询参数留在本轮回放中。请求须满足与 HTTP MCP 相同的认证规则和插件 HTTP 授权。网关在一轮最多执行 4 次调用，客户端断开会取消正在等待的 sidecar 调用。本轮请求和续写体各限制在 2 MiB，响应式回放需要完整请求历史，不使用 `previous_response_id`。当前入口适用于单模型路由（允许宿主模型 failover），受脱敏政策保护的路由以及使用 Context Engine 的请求请通过独立 MCP 工具调用。

## 插件处理器契约

清单使用 `schema_version: 2`、`node_stdio` 和支持 1.1 的 `plugin_api`。根据功能，将权限放入 `requires` 或 `optional`，安装时批准。SDK 处理器可在 `serve({ handlers: { "tool.list": list, "tool.call": call } })` 注册，也可以通过 `serve({ mixin: { tool: { list, call }, search: { list: listSearch, query, read } } })` 注册。处理器收到 `{mixin,input,signal}`。表中的输入和输出是 JSON-RPC 业务值，外层 envelope 见[插件 API](plugin-api.md)。

| 权限与方法 | 输入 | 返回 |
| --- | --- | --- |
| `tool.list@1` · `tool.list` | `{}` | `{tools:[{name,description,inputSchema}]}` |
| `tool.call@1` · `tool.call` | `{name,arguments,context}` | MCP `{content,structuredContent?,isError?}`，或转换为文本 part 的字符串 |
| `search.list@1` · `search.list` | `{}` | `{searches:[{id,name,reads?}]}` |
| `search.query@1` · `search.query` | `{id,query,count,context}` | `{results:[{title?,url,text}]}` |
| `search.read@1` · `search.read` | `{id,url,context}` | `{title?,url?,text}`，或页面文本 |

`context.agent` 来自 stdio 的 `--agent`，或 HTTP 已认证的客户端/密钥名称。匿名环回使用 `local-mcp`。工具名使用 1–48 个 ASCII 字母、数字、下划线或连字符。搜索条目 ID 使用 1–32 个小写 ASCII 字母、数字或连字符，以字母或数字开头。工具和搜索条目每类每包最多 64 个。一个 MCP 目录最多 256 项。插件负责按声明的对象 JSON Schema 校验参数、填写默认值，并可用 `isError` 返回参数错误。内容可用 `text`、`image`、`audio`、`resource` 或 `resource_link` 类型。

工具需要同时获批发现和调用权限。搜索供应商需要获批发现及查询权限才能供代理搜索。页面读取需要获批发现及读取权限，并声明 `reads: true`；一个供应商可单独提供读取。搜索默认最多返回 6 项，`count` 可指定 1–6。每项文本最多 256 KiB，通过 MCP 文本和结构化结果一并返回。宿主将原查询交给该插件。读取只接收未携带用户信息的 HTTP(S) URL，宿主在调用前检查 IP 或 DNS 结果。插件控制最终的请求及重定向，应自行执行网络策略。

发现和一般工具调用没有凭据入口。搜索或读取可在清单的 `permissions.credentials` 中给相应方法声明本包的槽位，例如 `{"search.query":["api_key"]}`。该槽位需单独授权，处理器通过 `mixin.credentials.get("api_key")` 读取。查询与读取的槽位按方法隔离。Node 插件以本机用户身份执行，安装前核对来源与代码。

当查询或读取的唯一授权槽位是插件供应商当前选定的会话，且同一槽位获准调用 `auth.refresh`，宿主复用账号刷新及凭据事务。临近到期时先刷新，插件报告 `credential_expired` 时可刷新并重试一次。手动密钥和没有刷新授权的槽位沿用各自的调用路径。

工具调用限时 10 分钟，搜索及读取的 sidecar 调用限时 30 秒。API 1.1 SDK 握手提供 `supports_cancel: true` 后，宿主会在调用取消或超时时尝试发送 `plugin.cancelled`，包括指向原调用的 `call_id`。该通知没有请求 ID。`signal` 与 `mixin.signal` 是同一 AbortSignal，适合传给 `fetch(url, {signal})` 或本地耗时任务。宿主会撤销结束调用的反调作用域；不支持或未处理取消信号的插件，其 JavaScript 工作可继续到子进程退出。

## 与 Magpie 的接口差异

- Mixin 以插件 API 1.1 和 JSON Schema 发现工具，批准按方法区分。OpenCode 的 Zod、`attachments` 和技能上下文需由插件适配为上表的格式。
- Mixin 提供本地 stdio 和网关 HTTP 的聚合及单插件端点。HTTP 额度按插件计算。当前代理配置由使用者添加端点，尚无 Magpie Library 的代理分发、技能授权或密钥级额度模型。
- Mixin 提供显式选择、有序回退的系统 Web Search 与 Web Fetch，以及可直接调用的单插件查询与读取。调用使用单独授予的插件凭据。

[Magpie Plugin tools](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/plugin-tools.md)
