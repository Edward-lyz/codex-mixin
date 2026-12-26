# 插件 API：稳定版 1.0 和协商版 1.1

先查[第三方插件接口核查与唯一授权表](plugin-parity.md)，再按任务阅读[网关拦截与重试](plugin-gateway-hooks.md)、[后台签到和账号](plugin-checkin.md)、[工具与搜索](plugin-tools.md)、[页面与面板](plugin-pages.md)、[Agent](plugin-agents.md)、[隐私识别](plugin-privacy.md)和[来源管理](plugin-sources.md)。

新插件使用 `serve({mixin:{gateway:{onAttempt}}})` 注册回调，处理器内调用 `mixin.gateway.retry()` 返回决定。清单中的 `gateway.on_attempt@1` 用于声明权限。SDK 将作者入口翻译成 RPC，原有 `handlers` 写法依然可用。宿主在 `interface --json` 的 `plugin_platform.callback_methods` 中公布映射。

插件包版本、清单格式、插件 API、CLI 的 JSON 协议是四个独立版本。清单 1 是实验协议：没有协商，首帧继续是业务调用，原设置、凭据、返回形状都不变。清单 2 必须声明 `plugin_api` 范围并使用 SemVer 包版本。宿主在相同主版本的交集中选最高次版本。只支持 1.0 的包写 `{"major":1,"min_minor":0,"max_minor":0}`；同时实现两个版本的包把 `max_minor` 设为 `1`。握手失败不会自动降级。`interface --json` 的 `plugin_platform.plugin_apis` 列出可协商版本，`stable_api` 是稳定基线。

## 1.1：插件如何调用宿主

使用 Node SDK 时，处理器接收 `{ mixin, input }`。`mixin.option("region")` 读一个选项，`mixin.options()` 取得当前调用的非密钥配置；供应商也可用 `mixin.option(providerId, "region")` 显式指定当前作用域。不要把本次调用的 `mixin` 存为进程全局变量。

```js
async function checkAccount({ mixin, input }) {
  const region = mixin.option("region")
  const { configured } = await mixin.credentials.status("session")
  if (!configured) await mixin.app.log("warn", "credential_missing")
  return { ok: true, data: { region, configured, action: input.action_id } }
}
```

这个动作需要 `ui.action@1`、`host.credentials.status@1` 和 `host.log@1`。`session` 要在清单中声明为密钥字段，并单独授权给 `action.run/<动作 ID>`。状态查询返回 `configured` 和可用时的 `expires_at_ms`。它复用处理器原有的凭据授权，不是独立的只读元数据授权。1.1 的所有 `dangerous` 动作都需要 `--confirm`。

| 作者写法 | 作用域和结果 |
|---|---|
| `await mixin.tui.showToast({title, message, variant})` | 需要 `host.toast@1`，支持 info、success、warning 和 error。只保留每个安装最近一条，60 秒内刷新插件状态可见，停用后清除。 |
| `mixin.signal` | 本次处理器的 AbortSignal。将其传给 fetch 等耗时操作，可响应宿主取消和超时。 |
| `mixin.config.get()` | 本包非密钥选项快照，包含默认值。不能读取全局配置。 |
| `mixin.auth.get()` | 宿主从 `provider.credential_purpose` 解析出当前会话，且它是本次调用里唯一的非空凭据时，返回只读 JSON 会话副本。无绑定返回 `undefined`，绑定的内容不是 JSON 对象则报 `invalid_input`。 |
| `mixin.account(providerId)` | 与上述会话一起下发的本次安装的槽位引用，不是用户 ID。相同安装、相同槽位的令牌轮换不改变引用；重新安装后不能沿用。插件自行选择凭据的 `provider.prepare_request` 在返回前无法确认选择，宿主省略会话与引用。 |
| `await mixin.app.log("warn", "credential_missing")` | 每个子进程每 60 秒最多 60 条。只记录级别、父方法和诊断码。`auth_expired`、`credential_missing`、`quota_unavailable`、`rate_limited`、`request_failed`、`sync_failed` 之外的文本统一记为 `plugin_log`。 |
| `await mixin.read("usage:summary", {period: "7d"})` | 需要 `host.read.usage_summary@1`。Node 处理器限 `ui.render`；Web 插件页面通过页面桥读取。按 UTC 日读取已提交的 `today`、`7d` 或 `30d` 汇总。 |

用量结果包含 `since`（毫秒）、`calls`（有用量的请求数）、`errors`（独立失败数）、`input`、`output`、`cacheRead`、`cost`（已计价部分的美元金额，无计价时为 `null`）、`unpricedRequests`、`models`、`totalModels`、`truncated`。同名模型跨供应商合并；总计覆盖全部模型，明细按调用数、输入量降序及模型名升序取前 100 个，不含供应商、会话或账号。尚无账本时返回空汇总，账本损坏时报 `unavailable`。

协议实现者须处理以下差异：

1. **握手。** 1.1 的 `plugin.handshake` 参数增加 `host_methods`。插件按 `offered` 选择 `accepted`，并在结果中提供 `implemented_methods` 和 `implemented_actions`，例如 `{"api":{"major":1,"minor":1},"accepted":["ui.action@1"],"implemented_methods":["action.run"],"implemented_actions":["check"]}`。后者只列动态 RPC 动作 ID，不列宿主绑定或声明式动作。缺少已接受能力需要的入口会报 `missing_implementation`。声明式运行时没有 Node 握手。
2. **业务调用。** 宿主用数字 `id` 调用处理器。插件反向请求使用 `p:` 开头的字符串 `id`，并且只带一种身份：本次业务的 `params.call_id` 或后台上报的 `params.activation_id`。例如 `{"jsonrpc":"2.0","id":"p:1","method":"host.credentials.status","params":{"call_id":"<当前调用 ID>","slot":"session"}}`。宿主回复 `{"jsonrpc":"2.0","id":"p:1","result":{"configured":false}}`。两端都要持续读取消息，不能等处理器返回后才读管道。
3. **权限和时限。** 只有 1.1 声明、获批且接受的反调能力可用。`host.log` 参数为 `{call_id,level,message}`，`level` 取 `info`、`warn`、`error`。握手、迁移和业务调用结束后都不能借用调用权限。按 `error.data.code` 区分 `missing_capability`、`permission_denied`、`call_expired`、`rate_limited` 等错误。

### 账号轮换：拿到锁之后再兑换

`provider.list_models`、`provider.fetch_quota` 和已确认的危险动作可以使用 `host.auth.lock@1`。当前处理器必须只获准访问一个凭据键，并且它是宿主选定的会话。用 `mixin.auth.lock({ path: { id: providerId } }, async stored => …)` 在锁内重读；若其他进程已更新会话就直接复用。竞争锁失败会返回可重试的 `conflict`。

在回调中用 `await mixin.auth.set({ path: { id: providerId }, body: nextSession })` 写回 JSON 对象，还需 `host.auth.set@1`。`await mixin.auth.remove({ path: { id: providerId } })` 另需 `host.auth.remove@1`，只允许已确认的危险动作。SDK 在回调结束时释放锁；若单独调用 `set` 或 `remove`，SDK 只在写入期间持锁，不能保护先前的兑换步骤。

### 后台上报：网关激活，按事件去重

对已实现供应商处理器的 Node 插件，在 `serve` 选项中注册 `activate({ mixin, signal })`。正式网关通过 `plugin.activated` 启动它，安装预检和一次性 CLI 不启动。这里的 `mixin` 只能读取配置和上报，不能调用账号接口。收到 `signal` 的终止通知时停止本次激活的后台工作。

| 作者调用 | 需批准的能力 | 行为 |
|---|---|---|
| `await mixin.load("demo", {"model-a": 120})` | `host.models.load@1` | 非负负载值，5 分钟未更新即过期；`null` 撤销。 |
| `await mixin.tag("demo", {"model-a": "排队中"})` | `host.models.tag@1` | 标签最多 64 字节，`null` 清除。 |
| `await mixin.usage("demo", {eventId: "job-42", model: "model-a", kind: "keepalive", input: 40, output: 1})` | `host.usage.report@1` | 同一事件重试返回 `duplicate: true`，同 ID 不同内容报 `conflict`。 |

将示例中的 `demo` 和 `model-a` 换成本插件的供应商和已同步、选中的模型。`codex-mixin plugin status --json` 的 `plugin_reports` 单列自报数据，不计入网关实测用量。同一安装与授权修订下保留最多 512 个不同事件 ID；子进程重启不清空。为防止迟到的重试重复计量，写满后拒绝新事件并返回 `rate_limited`。禁用或卸载会清除报告。

### 网关请求和 Web 页面

- **请求改写**：Node 插件声明 `gateway.on_request@1`、`capabilities.hooks: ["before_request"]` 和 `permissions.read_body: true`、`permissions.mutate_body: true`。`gateway.on_request` 收到 `input.body`、`input.provider_id`、`input.model_id`；返回 `{}` 放行、`{deny: true}` 拒绝，或 `{body: replacement}` 提交完整替换体。只能改变 `input`、`instructions`、`messages`、`system` 四个顶层字段。原始和替换请求体均限 3 MiB，给 4 MiB 通信帧留出封装空间。
- **插件页面**：清单 `requires` 加入 `ui.page@1`，并声明 `ui.page`，例如 `{"title":"Usage","html":"page/index.html","styles":["page/style.css"],"scripts":["page/app.js"]}`。路径相对包根，UTF-8 资源合计最多 256 KiB。Web 面板在独立的沙箱 iframe 内加载页面；页面脚本通过 `await window.mixin.ready` 等待初始化，再用 `window.mixin.options.get()` 读取本包非密钥设置。用量读取需单独授权。
- **页面设置**：非供应商插件可申请 `ui.page.options@1`，用 `await window.mixin.options.set({period: "7d"})` 保存已声明的普通选项，传 `null` 恢复默认值。凭据选择器、声明式策略绑定和供应商设置由宿主配置界面管理，以便重新检查授权并刷新模型。页面复制文本还需要用户在宿主面板确认。
- **页面调试**：安装并启用插件后，运行 `codex-mixin plugin page ID --json` 获取资源和 `revision`。用 `codex-mixin plugin page-read ID --name usage:summary --period 7d --revision REV --json` 读取数据，或 `codex-mixin plugin page-options ID --revision REV --values-json '{"period":"7d"}' --json` 更新已声明的选项。将 `ID`、`REV` 替换为实际值。收到 `stale_revision` 后重新打开页面获取当前授权。
- **代理工具**：见[插件工具、网页搜索与页面读取](plugin-tools.md)，其中列出 MCP stdio、HTTP、方法权限与业务输入输出。
- **隐私模型**：见[本地隐私模型插件](plugin-privacy.md)，其中列出按供应商启用、区间检测和可逆替换协议。
- **包来源**：见[插件来源与固定版本更新](plugin-sources.md)，其中列出 npm、GitHub 的下载、审批和更新诊断。

## 最小示例与授权

```json
{"schema_version":2,"plugin_api":{"major":1,"min_minor":0,"max_minor":0},
 "id":"example-view","name":"Example","description":"A local view","version":"1.0.0","kinds":["tools"],
 "runtime":{"kind":"node_stdio","entry":"main.mjs"},"requires":["ui.view@1"],
 "optional":[],"ui":{"slots":["plugin_detail"]}}
```

把清单保存为 `example/mixin-plugin.json`，在 `example` 的上级目录用目标宿主检查。此时可以还没有 `main.mjs`。

```sh
codex-mixin --no-tui --json-errors plugin validate ./example --json
```

`validate` 仅读取清单。对清单 2，它选择双方都支持的最高次版本，逐项检查 `requires` 与当前 API、运行时和权限声明是否兼容。成功返回清单声明的 `plugin_api` 范围和 `executed: false`。清单 1 保留原来的校验方式。

清单校验失败时退出码非零，stdout 为空。上面的命令将错误 JSON 写到 stderr 最后一行，`error.code` 为 `before_commit`，`error.committed` 为 `false`。可根据以下提示排查。

- `unsupported_version` 会列出插件要求的 API 范围和宿主支持的版本。选择兼容的插件版本，或在实际运行插件的机器上升级宿主。
- `missing_capability` 一次列出不兼容的必需能力。例如仅声明 API 1.0 的 Node 插件要求 `host.log@1` 时，会提示该能力可用于 1.1。用 `codex-mixin --no-tui interface --json` 对照 `plugin_platform`。只有实现了对应版本的握手和回调，才调整清单中的 API 范围。
- 如果错误指向 `permissions.credentials`，请给对应方法列出至少一个已在 `settings_schema` 中声明的密钥字段。例如 `auth.refresh@1` 读取 `permissions.credentials["auth.refresh"]`，`auth.browser@1` 读取 `permissions.credentials["auth.complete"]`。清单中只填字段名，安装时再用 `--grant-credential` 授权。
- `auth.browser@1` 和 `auth.interactive@1` 还需要在 `permissions.auth_origins` 中列出至少一个 HTTPS 来源，例如 `https://login.example.com`。安装时用 `--grant-auth-origin` 选择已声明的来源。
- `host.reports.accounts@1` 需要在 `requires` 或 `optional` 中同时声明至少一项报告能力，可选 `host.models.load@1`、`host.models.tag@1` 或 `host.usage.report@1`。启用账户报告时须同时授权至少一项，插件也须在握手时接受。
- `optional` 项缺少上述声明或凭据列表为空时仍可校验并安装其他能力。清单中已填写的来源和凭据键仍须合法。安装后用 `codex-mixin --no-tui plugin status --json` 查看 `unavailable_optional`。`unsupported` 表示当前 API 或清单条件不支持，`not_granted` 表示具备所需声明但尚未授权，`declined` 表示插件在握手时未接受。

补齐入口文件后，用 `codex-mixin --no-tui plugin plan ./example --json` 检查包内容和授权范围。信任代码并核对权限后，用 `codex-mixin --no-tui plugin install ./example --grant ui.view@1` 安装并验证握手。**Node 插件拥有当前用户的系统权限**，授权只限制它调用的宿主能力。声明式插件由宿主编译规则，不启动进程。

Node 的首帧是 JSON-RPC 2.0 方法 `plugin.handshake`。宿主给出所选 `api`、`offered`、`grants` 和 `limits`；插件返回同一 `api` 和其接受的子集。每次启动新进程都重新验证，先在临时目录试运行再原子替换。未知必需能力、未批准的必需能力、缺少批准来源、不兼容版本或实现拒绝必需能力都拒绝安装。可选能力不影响其他功能。业务请求为 `{call_id,input,settings,credentials?}`；1.1 另有按作用域提供的 `provider_id`、`auth_key` 和 `account_ref`。方法及独立 action 只能取得批准给自己的键。错误保留 JSON-RPC 数字编码及受限 `code/retryable/committed/stage`，不回显脚本异常或标准错误。

| 能力 | 稳定边界 |
|---|---|
| `provider.http@1` | `prepare_request` 原因是 `request` 或 `auth_rejected`；模型和额度返回 `{models}` / `{windows}`。网关与主动探测共用出站校验；401 从未修改的请求重放，不保留上次补丁。|
| `provider.selected_credential@1` | 同时支持静态凭据和浏览器凭据时，可显式声明此能力。`prepare_request` 的返回字段 `uses_refresh_credential` 表示**这次请求**是否使用清单中唯一的 `credential_purpose`。返回 false 不刷新无关账号；true 或明确的 `credential_expired` 才可触发已批准的刷新。宿主仍决定临期/401/CAS，不接收插件指定的任意凭据键。不协商此能力的插件保持原时序。|
| `provider.wire_policy@1` | 若获授权，模型可返回 `wire:{protocol,api_path}`，只改变同一来源的受控路径；不覆盖凭据、受保护头、出站来源。|
| `declarative.rules@1` | 显式 `setting_bindings`；请求改写/脱敏、流过滤使用宿主管线。普通转发不被强迫改格式；强制策略不能安全处理的原始消息返回错误，不发送上游。|
| `observer.health@1` / `probe.active@1` | 每观察器独立有界队列、尽力交付，不能阻塞流。建议只带状态、置信度、TTL、信号；宿主绑定来源/目标/时钟。主动探测先预留每日预算，后续取消不退回；只读取本目标的记录。|
| `agent.patches@1` | 宿主验证声明的文件、字段、启动变量和占位符，物化前核对安装与授权修订；不是任意文件写入工具。|
| `ui.view@1` / `ui.action@1` | 仅已声明、被当前消费方支持的 slot 和动作。视图使用宿主公布的七种数据块，不执行插件前端代码。副作用由显式绑定决定，不根据动作 ID 猜测。|
| `auth.browser@1` / `auth.refresh@1` | 显式 `auth_browser` / `auth_refresh` 绑定作用域；宿主在开始登录、打开授权链接**之前**保存凭据修订，仅接受精确匹配的 HTTPS 登录来源。完成或刷新时同一修订才允许写回加密存储。若登录已提交但模型同步失败，结果是 `committed:true,stage:"sync_pending"`，勿再发起登录。|

操作可以声明 `input_schema`：闭合的 JSON 对象、字符串/数字/整数/布尔字段、必填键及 `additionalProperties:false`。Web 展示字段，Desktop 提供带字段类型提示的 JSON 输入，CLI 用 `--params-json`。宿主在执行动作前统一校验参数；危险动作在 Web/Desktop 继续需要确认。

诊断命令：`interface --json` 的 `plugin_platform` 是宿主实现清单；`plugin status --json` 看每个包的有效能力、未启用原因、修订和观察事件丢弃计数；`plugin logs ID --json` 是有界的宿主生命周期记录。`plugin plan --update ID --json` 预览变更，`plugin update ID` 更新同源包。新增授权通过更新命令确认。`--grant-origin` 批准上游，`--grant-auth-origin` 独立批准浏览器授权来源，`--grant-credential '方法:键'` 按方法批准凭据。

`plugin plan ID --json` 和更新预览的 `required_upstream_origins` 列出必需上游：服务商 `base_url` 和定时任务 `fetch_json` 对应的来源。按协议、主机和有效端口去重，沿用 `permissions.upstream_origins` 中的声明原文。桌面端和 Web 预选这些地址，确认后逐项传入 `--grant-origin`。

`recommended_grants` 是只读的浏览器登录建议，按 `grant`、`grant-origin`、`grant-auth-origin`、`grant-credential` 分组，叠加在必需权限上。宿主将服务商 `website_url` 与声明的登录来源精确匹配，并用主登录动作的 `auth_browser` 绑定和 `credential_purpose` 选择会话。无匹配组合时返回 `{}`。

除登录、续期、请求、模型同步和额度查询外，推荐授权还可包含 `test_auth`、`refresh_quota`、`daily_checkin` 三个账号操作。插件须声明 `ui.action@1` 和各自的 `action.run/<id>` 会话权限。只有无绑定、无输入、无需目标模型且未标记为危险的操作才会列入。每项只授权该登录会话，不附带其他凭据。授权本身不会执行操作。

桌面端新装时预选这组权限，可取消或展开「权限明细与其他选项」。已安装的插件在详情中选择「更新与授权」，勾选「补充登录授权」后点「更新」，同版本也能补授权。更新时沿用仍有效的同源授权，模型同步保留手动关闭的服务商。确认后桌面端才提交 `--approve-plan` 和对应授权参数。CLI 安装不会自动应用建议。

**在一个包内组合规则、指标、后台算法和展示**：见[可组合扩展](plugin-extensions.md)。扩展复用 API 1.0，额外要求 `extensions.plan@1`、内容摘要和逐项范围批准。

## 兼容与上线顺序

1. 先升级宿主。无授权选项的市场安装仍选原包；旧宿主只读旧市场字段。已有实验包和旧版 Agent 补丁不需重打包。
2. 再合入市场配套改动。管理员明确批准所需能力后才选择新版 WorkBuddy。保留旧包、配置和有界账本；观察器首用前备份可读旧账本；参见[旧账本对照与资源测量](benchmarks/plugin-observer-migration.md)。回退稳定插件到实验包须显式 `--allow-legacy-downgrade`；同一 ID 的原有授权不会隐式扩大。
3. Web 和 Desktop 都支持 `plugin_detail`。Web 另有 `dashboard_card`、`provider_badge` 和 `model_row`；Desktop 在插件详情中支持 `quota_wall`，菜单栏面板只展示服务商额度、网关状态和快捷操作。目标视图和动作需协商 `ui.target@1`。旧端可使用详情页或 CLI。
