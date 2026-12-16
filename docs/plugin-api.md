# 插件 API 1.0：首个稳定契约

插件包版本、清单格式、插件 API、CLI 的 JSON 协议是四个独立版本。清单 1 是实验协议：没有协商，首帧继续是业务调用，原设置、凭据、返回形状都不变。清单 2 必须声明 `plugin_api: {"major":1,"min_minor":0,"max_minor":0}`，并使用 SemVer 包版本。不要用包版本判断宿主能力。

## 最小示例与授权

```json
{"schema_version":2,"plugin_api":{"major":1,"min_minor":0,"max_minor":0},
 "id":"example-view","name":"Example","description":"A local view","version":"1.0.0","kinds":["tools"],
 "runtime":{"kind":"node_stdio","entry":"main.mjs"},"requires":["ui.view@1"],
 "optional":[],"ui":{"slots":["plugin_detail"]}}
```

先用 `codex-mixin plugin validate ./example --json` 查清单（不会运行代码），再用 `codex-mixin plugin install ./example --grant ui.view@1`。Node 插件是**可信本地代码，不是 OS 沙箱**；授权限制宿主提供的能力，不能把下载的任意脚本变成不可信代码沙箱。声明式插件不启动进程，安装时由宿主静态检查清单，并编译规则。

Node 的首帧是 JSON-RPC 2.0 方法 `plugin.handshake`。宿主给出所选 `api`、`offered`、`grants` 和 `limits`；插件返回同一 `api` 和其接受的子集。每次启动新进程都重新验证，先在临时目录试运行再原子替换。未知必需能力、未批准的必需能力、缺少批准来源、不兼容版本或实现拒绝必需能力都拒绝安装。可选能力不影响其他功能。业务请求为 `{call_id,input,settings,credentials?}`；不会广播所有凭据。方法及独立 action 只能取得批准给自己的键。错误保留 JSON-RPC 数字编码及受限 `code/retryable/committed/stage`，不回显脚本异常或标准错误。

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
