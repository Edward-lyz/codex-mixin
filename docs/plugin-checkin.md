# 插件账号签到与登录通知

正式网关启动后扫描启用的插件。提供商声明插件 API 1.1、协商 `auth.checkin@1`，且其 `auto_checkin` 布尔设置为 `true` 时，网关会为当前账户签到。CLI 安装、预检和单次查询都不会启动定时任务。

## WorkBuddy 2.3.0

安装或重新授权时，将以下选项合并进 WorkBuddy 的完整安装命令。浏览器登录保留原有登录、续签及地区来源授权。

```sh
--grant auth.checkin@1 --grant-credential 'auth.checkin:browser_session_{region}'
```

手动 OAuth 账户填写 `user_id`，保存 `access_token`，然后用 `--grant-credential auth.checkin:access_token` 授权。若同时授权并配置了两个凭据，网关优先选当前地区的浏览器会话。仅存有 API Key 时无法通过后台签到。

```sh
codex-mixin plugin config set --id workbuddy-proxy --values-json '{"auto_checkin":true}'
```

首次扫描立即到期的账户，随后每五秒检查状态。成功、已签到、无活动、无资格及需要人工操作的结果在北京时间当天保留。失败从该次尝试开始退避五分钟。浏览器账户到期且已授权续签时，网关可在下一次后台签到前续签。WorkBuddy 详情页和通用插件详情显示最近签到结果，手动 **Daily Check-in** 仍可查看并提交签到。API 1.0 保留请求准备或额度刷新触发。API 1.1 必须获独立签到授权。

```sh
codex-mixin plugin account checkin status --id workbuddy-proxy --json
codex-mixin plugin account checkin schedule --id workbuddy-proxy --at 09:30 --timezone Asia/Shanghai
codex-mixin plugin account checkin disable --id workbuddy-proxy --purpose access_token
codex-mixin plugin account checkin enable --id workbuddy-proxy --purpose access_token
codex-mixin plugin account checkin clear-schedule --id workbuddy-proxy
```

时刻按指定 IANA 时区解释，在每个北京时间日选择一次机会。夏令时重叠选较早时刻，夏令时跳过导致本日没有指定时刻时从北京时间零点起可执行。`enable` 和 `disable` 修改当前登录批次的开关，插件总开关 `auto_checkin` 仍须开启。状态报告显示调度时刻、开关、当前账号最近分类与可用的积分和连续签到天数。

查看结果时，WorkBuddy 的 `1001` 表示已签到，`1002` 表示账户无资格，`1003` 表示活动结束。通用计费错误或活动字段缺失按失败退避。活动查询返回 HTTP 401 时检查登录。若刚才的查询成功，只有领取接口拒绝且未明确指明令牌失效，或返回 HTTP 403，则报告需要用户处理，避免重复轮换正常的登录。

## 插件契约

- `auth.checkin` 输入包含 `purpose`、`account_ref`、北京时间 `day`（`YYYY-MM-DD`）和稳定的 `operation_id`。信封只带该次选中的凭据，`auth_key` 指向它。网关依次查找配置且授权的提供商 `credential_purpose`、其余显式授权的签到凭据，最多选一个。其他地区、推理、续签与手动动作各有自己的授权范围。
- 签到返回 `outcome` 和可选的数字 `credit`、`streak`。网关接受 `claimed`、`done`、`inactive`、`ineligible`、`unsupported`、`captcha`、`action_required`、`credential_expired`、`failed`、`busy`。后三种结果会重试，无效结果或 RPC 失败也会退避。宿主保存分类和数值，不保存插件的报错正文。供应商调用应先查活动或支持按 `operation_id` 去重，避免进程在领取成功与本地写入间崩溃后重复领取。
- `gateway.on_sign_in` 独立协商，无需注册请求钩子。输入仅含 `provider_id`、不透明 `account_ref`、`state` 和可为空的 `expires_at_ms`。`ending` 表示会话将在 24 小时内到期，`signed-out` 表示已过期、已移除或签到返回 `credential_expired`。同一登录批次中的重复状态会去重。通知发送前写入记录，失败不会阻断其他订阅者。账号引用不包含供应商用户标识。
- 网关在发送签到 RPC 前核对启用状态、授权和设置，在写入结果前再次检查。后台停止、插件禁用或授权移除后停止发起新签到。已送达供应商的操作可能先于停用完成。`account-checkins` 下的宿主状态跨网关重启和包更新保留，续签沿用该凭据槽的登录批次，明确重新授权或更换凭据会开始一个新批次。卸载时删除宿主签到记录。

## 同地区多账户

`plugin account` 操作当前地区的一个已获批准的凭据槽。默认使用提供商的浏览器会话槽，操作手动 OAuth 时加 `--purpose access_token`。已有凭据显示为 `default`。不同档案里的凭据仍按插件加密隔离，列表只显示名称、是否激活及到期时间。

```sh
codex-mixin plugin account list --id workbuddy-proxy --purpose access_token --json
codex-mixin plugin account import alternate --id workbuddy-proxy --purpose access_token --file /path/to/oauth-token.txt
codex-mixin plugin account use alternate --id workbuddy-proxy --purpose access_token
codex-mixin plugin account use default --id workbuddy-proxy --purpose access_token
codex-mixin plugin account remove alternate --id workbuddy-proxy --purpose access_token
```

导入文件仅含该槽期望的 UTF-8 凭据值。WorkBuddy 手动 OAuth 可使用令牌，或使用带 `accessToken` 和 `userId` 的账户对象。浏览器会话需为该插件支持的会话 JSON。导入不会激活凭据或联系供应商。激活时原账号自动归档，切回它会恢复已知到期时间和签到记录。只有激活的账号参与推理和签到。需要重新同步模型时用 `codex-mixin plugin sync workbuddy-proxy`。有续签授权的插件可运行 `codex-mixin plugin account refresh --id workbuddy-proxy` 续签当前浏览器账号。

面板及桌面插件详情可选账号、续签、保存或清除签到时刻，以及暂停或恢复当前账号的签到。界面通过 CLI 的只读列表和白名单动作交互，查看和操作仅传递账号名称与到期状态。文件导入和交互登录仍使用 CLI。

支持 API 1.1 账号池的供应商可另外授予 `provider.account_pool@1` 和 `--grant-credential provider.account_pool:KEY`。该槽还须为实际使用的 `provider.prepare_request` 或 `provider.fetch` 显式授权。`gateway.on_account@1` 路由钩子收到 `seats` 后，可返回其中一个已启用的 `account_ref`。路由插件只看到属于其安装的不透明席位引用，以及 `selected`、`expires_at_ms`、`enabled`。对于没有显式选择的请求，网关继续使用激活档案。

选定席位的请求只获得该席位所在槽的单个凭据。并发请求可以选择不同档案，后台签到仍使用激活档案。请求的 401 重试沿用原席位，已授权的 `auth.refresh` 只更新该档案，加密存储中的激活档案不变。账号被删除或授权撤销后，宿主会在发送请求前拒绝该席位。主动报告仍需独立授予 `host.reports.accounts@1` 才能在报告激活阶段看到账号引用。

插件提供并获授权的 `auth.calls@1` 接收 `auth.calls` 请求，包括 `purpose`、`since_ms` 和 1–100 的 `limit`。它应返回 `calls` 数组，每行包含字符串 `id`、`model`、毫秒时间 `at_ms`、`input_tokens`、`output_tokens` 及可选的 `cached_tokens`。宿主会校验数据并将供应商调用 ID 哈希化。使用 `codex-mixin plugin account calls --id PLUGIN --since-ms 0 --limit 25` 查询。需要明确授予当前槽的 `auth.calls:KEY` 权限。WorkBuddy 2.3.0 没有实现调用记录处理器。

## 额度与钱包

声明 `supports_quota: true` 的插件可通过既有 `provider.fetch_quota` 返回 `windows`。API 1.1 增加可选的窗口字段 `kind`（`subscription`、`plan`、`balance`）、`balance`、`credits`（主额度结束后还有可用积分）、`free`、`marker`（0–100 的刻度）、`outlasts`、`runs_out`、`runs_out_at`（毫秒）和 `sessions: { used, limit, reset_at? }`。余额型窗口可以省略已用和总额。老包仍使用原有字段。CLI 的 `quota --json` 和面板现有额度查询展示扩展信息。窗口元数据目前用于观测，不对 Mixin 路由作自动承诺。

为共享设备按百分比分摊时，窗口须有有效的 `used`、`limit` 和可验证的周期：定期额度返回 `reset_at`，可选 `window_seconds` 用于确定本期起点；明确不重置的钱包返回 `kind: "balance"`。未开始的周期可以在用量为零时只返回时长。仅有 `unit: "credits"` 或 `credits: true` 不会让窗口变成永久额度；缺少边界仍可展示，但不能签发这种分摊。

## 交互式认证及文件解析

支持 `auth.interactive@1` 的插件还需批准 `auth.callback:KEY` 和认证 HTTPS 来源。通过 `codex-mixin plugin account login --id PLUGIN --method METHOD` 启动已知的供应商登录方式。可选 `--purpose KEY` 选择已获授权的凭据槽，`--name NAME` 将登录结果写入新的未激活档案，`--no-open` 只显示批准的验证地址。已有 CLI 浏览器登录动作继续使用原有授权。

- `auth.prompt` 接收已有 `inputs`，返回 `prompt: null` 或 `prompt: { key, type, message, options? }`。`type` 可为 `text`、`password`、`select`，选项含 `label` 和 `value`。密码在终端内隐藏输入。`auth.validate` 接收单个 `key` 和 `value`，返回 `valid: boolean`。
- `auth.authorize` 接收已验证的 `inputs`，返回 `session`、`flow`、`expires_at_ms` 和必要的 `authorization_url`。对于 `code`，宿主在打开已批准的地址后请求代码。对于 `device`，宿主还显示 `user_code`，然后由回调等待供应商确认。`auto` 由回调等待浏览器授权。`direct` 直接进入回调。
- `auth.callback` 接收 `session` 及可选 `code`，返回原有的 `credential_update` 对象。宿主核对用途、凭据版本、截止时间和当前安装授权后保存。流程取消或失败时调用 `auth.cancel_authorization`，传入 `attempt_id` 和可用的 `session`，用于清理插件内会话。多阶段 RPC 共用宿主生成的 `attempt_id`、`method`、`purpose` 和 `credential_revision`。
- 批准 `auth.import@1` 和 `auth.import:KEY` 后，`plugin account import NAME --id PLUGIN --file PATH --format provider` 可以把选中的单个 UTF-8 文件交给插件解析。`auth.import` 收到 `purpose`、`text` 和 `credential_revision`，返回 `credential_update`。只有激活命令才会切换当前认证。交互式流程和导入处理器均无法读取当前凭据。

## 账户动作及厂商 CLI

批准 `auth.actions@1` 和 `auth.action:KEY` 后，`plugin account actions --id PLUGIN` 可查看当前账号的动态按钮。插件的 `auth.actions` 收到不透明账号引用和凭据槽名，最多投影四个合法的 `{ id, label, confirm? }`。执行 `plugin account action ACTION --id PLUGIN --confirm --confirmation ID` 时，传入刚才读取的 `confirmation`，宿主会重新核对活动账号、安装授权与动作说明。界面在用户确认后才发起请求，普通插件动作继续使用 `action.run`。

获准运行 `auth.vendor_cli@1` 的插件可提供 `auth.cli_installed` 和 `auth.cli_install`。运行 `plugin account vendor-cli status --id PLUGIN` 检测状态，运行 `plugin account vendor-cli install --id PLUGIN --confirm` 明确安装。插件可调用 SDK `progress(done, total?)` 报告字节数，终端通过 stderr 展示，最终结果从 stdout 返回。宿主独立复查安装状态。安装与检测均不收取账户凭据，登录流程不会代用户安装。

## 按账户报告模型负载、标签和用量

提供商在已获至少一项 `host.models.load@1`、`host.models.tag@1`、`host.usage.report@1` 的前提下，可另外请求 `host.reports.accounts@1` 和明确的 `--grant-credential 'host.reports.accounts:KEY'`。正式网关只发送已批准槽中的不透明账号引用，涵盖当前和归档账号，不发送名字、密钥或供应商账号标识。SDK 的 `mixin.account(provider)` 返回当前选中的引用，`mixin.accounts(provider)` 返回全部获授权引用。

调用 `mixin.load(provider, loads, { account })`、`mixin.tag(provider, tags, { account })` 或 `mixin.usage(provider, { ...call, account })` 按账号分开记录。省略账号继续记录在原有提供商维度。CLI `plugin status --json` 在报告的 `accounts` 字段中返回账号维度记录。宿主核对提供商、当前插件授权、激活会话和仍存在的账号档案。撤销授权或删除档案立即隐藏相应记录，报告事件 ID 在每个账号范围内判重。

## 与 Magpie `65dc718` 对照

| 能力 | Magpie 源码 | Mixin 状态 |
| --- | --- | --- |
| 宿主每日调度、去重、退避 | `internal/provider/plugin_checkin.go`、`checkin.go` | 正式网关按北京时间处理当前凭据，支持插件时区时刻、逐登录项开关、重启和更新去重。固定退避，短活动窗口重查及供应商签到数据迁移尚未接入。 |
| 内置供应商及中转签到 | `internal/provider/workbuddy_checkin.go`、`relay_checkin.go` | WorkBuddy 2.3.0 已接入。Trae、MiniMax Code、Qoder 和中转账户的内置签到还未迁入。 |
| 提供商账号列表及账户动作 | `internal/plugin/providers.go` 的 `AccountAction`、`AccountUsage` | CLI 可在同地区同槽导入、枚举、切换和删除多个命名账户。授权账号池支持并发请求按席位取凭据。逐账户配额路由尚未接入。 |
| 登录、续签及账号文件导入 | `internal/provider/pluginsignin.go` 的 `ImportPluginFilesWithProxy`、`internal/plugin/providers.go` 的 `Prompt` / `Authorization` | 浏览器登录、动态提示和验证、设备码、回调及取消都可从 CLI 发起。导入支持原样凭据或经授权的供应商单文件解析。批量导入、自动发现原系统账号和 Magpie 登录资料迁移尚未迁入。 |
| 网关登录通知 | `internal/gateway/signin_hooks.go`、`internal/plugin/gateway.go` | 插件提供商到期和签到拒绝会发出脱敏通知。Magpie 对内置订阅、请求拒绝告警和独立桌面通知的覆盖尚未迁入。 |
| 额度、签到展示与站外调用 | `internal/provider/plugin_usage.go`、`PluginCheckins`、`AccountCalls` | CLI 和面板展示钱包、积分、窗口与最近签到。插件实现 `auth.calls` 时 CLI 可读激活账户的站外调用。跨日签到历史、统一账户卡片及调用归因尚未迁入。 |
| 厂商 CLI | `internal/plugin/host.js` 的 `cliInstalled`、`installCli` | 可从 CLI 与插件详情显式检测、确认安装，并报告字节进度。 |

从 Mixin 仓库根目录运行 `cargo test --locked --test native_plugins checkin::formal_gateway_checks_in_without_traffic_and_deduplicates_restart`，通过隔离 CLI、正式网关和本地 Node 进程验证后台签到、凭据隔离、通知及重启去重。
