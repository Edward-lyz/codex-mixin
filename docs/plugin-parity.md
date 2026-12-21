# 第三方插件接口核查与迁移

对照版本为 [Magpie 65dc718](https://github.com/yetone/magpie/tree/65dc718b578dfac41037f0a3ef6e48390ac8ec7e)，Mixin 基线为 [b3cdd019](https://github.com/Edward-lyz/codex-mixin/tree/b3cdd019)。核查单位是第三方作者可实现的回调、可调用的服务、可声明的注册项与启动入口。Magpie 编译进 Go 二进制的内部组件、未实现的代理桩和某一家供应商私有的业务规则单独说明，不把它们计作可用 API。

## 如何判断一个功能能不能用

1. 在运行网关的同一份安装中执行 `codex-mixin --no-tui interface --json`。查看 `plugin_platform` 下的 `implemented_capabilities`、`callback_methods` 和 `host_methods`。仅凭 API 次版本无法判断增量能力。
2. 执行 `codex-mixin --no-tui plugin plan <来源> --json`，核对包的来源、摘要、正文权限、回调和凭据槽。计划预览不运行候选代码。
3. 执行 `codex-mixin --no-tui plugin status --json`，检查安装的 `enabled`、`activation.accepted` 和 `unavailable_optional`。能力可用还需要实际授权、运行时和触发条件。
4. 用下面列出的端到端用例验证实际效果。接口表相等只能验证协商映射。对有副作用的调用，应检查上游次数、客户端可见内容和最终持久化状态。

`mixin.gateway.onAttempt` 是作者在 `serve({mixin:{gateway:{onAttempt}}})` 中提供的处理器，`gateway.on_attempt` 是 SDK 发给宿主的实现声明，`gateway.on_attempt@1` 是用户批准的权限标识。三个名字对应同一个能力。处理器内的 `mixin.gateway.retry()` 返回决策，由宿主重发。旧的 `handlers` 入口仍受支持，重复注册同一方法会报错。

## 按 Magpie 功能核查

“已验证”指至少一个对应的端到端路径通过。“有差异”列出调用者切实会遇到的限制。完整接口表另按唯一权限标识排列。

| 第三方功能 | Mixin 入口与验证依据 | 有差异的地方 |
| --- | --- | --- |
| [加载和插件入口](https://github.com/yetone/magpie/blob/65dc718/internal/plugin/host.js#L1775-L1944) | Node stdio、宿主声明式规则、市场 SDK 的 Magpie gateway、OpenCode v1 与 Pi 适配（`sdk/COMPATIBILITY.md`）。市场测试实装两类厂商工具包和下列四个原版社区中间件。 | 适配器要求明确入口与权限，需可由 Node 加载的 JS。Bun shell、任意 Pi 扩展事件、未经转换的 TS 和任意 npm 依赖不直接执行。 |
| [安装、更新和撤销](https://github.com/yetone/magpie/blob/65dc718/internal/plugin/store.go) | [插件来源](plugin-sources.md)、`tests/native_plugins/plan.rs`。支持目录、市场、归档、精确 npm 和固定 GitHub 提交。仅有新版的包使用 `negotiated_plugins`。 | 不在安装时执行 npm 生命周期脚本。不自动合并第三方市场或无人确认地更新权限。 |
| [登录与续期](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/provider-plugins.md) | [账号契约](plugin-checkin.md)、`interactive_auth.rs`、`auth_transactions.rs`。浏览器、依赖提示、校验、设备码、手动码、取消、导入、显式安装厂商 CLI 及进度。 | 文件导入按已选文件和槽位执行。供应商是否支持回调、导入和安装取决于包本身。 |
| 多账号与负载隔离 | `account_pool.rs`、`reports.rs`。命名档案并发选择，仅为所选档案续签，路由只见安装隔离的引用。 | 路由对象是 Mixin 已配置目标及显式授权的账号，不含 Magpie 特有的订阅分池、自动权重和私有成本估算。 |
| 额度、签到与账号卡片 | `checkin.rs`、`interactive_auth.rs`、`panel_interaction.rs`。网关按日运行，支持 IANA 时刻、逐账号暂停、额度窗口、钱包、积分、动态动作与站外调用查询。 | 后台签到按激活档案运行。跨日历史、所有供应商的实际活动和资格不由通用接口推断。 |
| 注册、目录和模型属性 | `provider.listModels`、`plugin models ID --json`、`plugin sync`、`fetch.rs`。每模型协议、路径、图像、工具、价格、模态、变体、采样。 | 每个安装声明一个 provider。目录可查看的字段不全会影响模型路由，例如何时采用长上下文和服务等级由具体转换器决定。 |
| 自管网络与凭据准备 | [网关回调](plugin-gateway-hooks.md)、`fetch.rs`、`selected_credential.rs`。Rust 发送与插件返回原生 `Response` 两条路径，具备背压、取消、限时、续签和探测。 | Node 进程需要信任。URL 检查约束宿主提供的请求，外部程序自行发起的连接不属于系统沙箱。 |
| [请求和每候选中间件](https://github.com/yetone/magpie/blob/65dc718/internal/middleware/run.go) | `request_hook.rs`。本轮开始、候选排序、账号、供应商、头、流事件、整包、终态。支持候选之间传递安装隔离的状态。 | 规范化为 Responses 后进入回调，敏感头不开放。可单独授权同供应商模型映射与受限参数改写。跨供应商只能重排已配置的故障转移候选。不能安全转换的原生 Messages 负载在强制策略下拒绝。 |
| [异步请求生命周期](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/gateway-request-hooks.md) | `onBegin` 和 `onFinish` 按内部请求轮关联，提供客户端协议、来源、密钥标签、查询、工作目录和主从会话引用。完成回调不阻塞客户端。登录即将过期和失效走独立通知。 | 内部上下文循环可能包含多轮。工作目录只可作为请求上下文数据，不能据此访问任意本机文件。 |
| [路由排序与用量](https://github.com/yetone/magpie/blob/65dc718/internal/middleware/points.go) | `strategies`、`onRoute`、`onAccount`、`onUsage`。队列有上限，策略只能重排已配置候选。 | 不开放客户端密钥、原文、会话标识和未过滤的错误文本。观察回调不可用作精确计费。 |
| [工具和搜索](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/plugin-tools.md) | [工具契约](plugin-tools.md)、`tools.rs`。MCP stdio、HTTP、命名工具、查询、网页读取、回退、会话取消、预算和模型循环。 | 工具使用封闭 JSON Schema。MCP 权限和额度按插件设置。系统搜索需显式选择，普通原生 hosted search 保留提供商处理。 |
| [隐私模型和规则](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/plugin-runtime.md#L302-L303) | [隐私检测](plugin-privacy.md)、`privacy.rs`、[声明式规则](plugin-extensions.md)。本地检测范围经宿主验证后替换、恢复。 | 按供应商显式启用，模型运行时由用户部署。测试使用本机协议服务，未下载厂商模型权重。 |
| [Agent 配置与启动](https://github.com/yetone/magpie/blob/65dc718/internal/plugin/agent.go) | [Agent 插件](plugin-agents.md)、`agent.rs`、`tests/native_plugins.rs`。别名、模型与推理档、用户配置投影、配置变更日志、启动和资料导入撤销。 | 显式运行命令，禁止自动注入 shell。库支持已声明的 instructions、单个技能和已适配 MCP 文件格式。 |
| [页面、面板和服务](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/plugin-runtime.md#L312-L334) | [页面契约](plugin-pages.md)、`page.rs`、`panel_interaction.rs`。主题、三种读取、资源、选项、导航、复制保存、面板、替换、页面服务及通知。 | 页面服务按授权方法走 RPC，不能任意代理本地 HTTP。可替换页面以 Mixin 的实际导航为准。非 UTC 日期依赖保留明细，人民币汇率由调用者提供。 |
| [模型切换时的重试](https://github.com/magpie-community/plugins/blob/93faba4957195665fac4b986369d57ec1d551708/packages/empty-reply/empty-reply.middleware.js#L1-L9) | `reported_model_guard_retries_before_delivery_and_caps_replay` 验证交付前丢弃、重发、上限、同一网络块包含两个模型名及成功回复。 | 原版 Magpie 空回复示例通过不发送结束事件影响客户端，未证实群聊中具体使用的插件。Mixin 可以直接在网关内重试。没有及时报告模型名或两个渠道同名时无法按名称区分。 |

文中仅写文件名的 Rust 用例均在 [tests/native_plugins](../tests/native_plugins) 下。脚本、SDK 和正式市场包位于 [codex-mixin-plugins](https://github.com/Edward-lyz/codex-mixin-plugins)。

## Mixin 唯一授权表

本次宿主发现结果包括 **73 个授权标识、50 个回调方法、11 个宿主服务**。每个授权在下表只列一次。有些授权是静态注册或修饰条件，另一些可以对应多个回调，例如交互式登录的五个步骤。回调数包含 SDK 管理的流读取和仅升级时执行的状态迁移。不能把这三个数字相加，也不能据此换算 Magpie 覆盖率。

| 安装授权 | 作者接口或声明位置 | 授权效果 |
| --- | --- | --- |
| `agent.base@1` | `agent.base` 的标量白名单 | 读取明确获准的 Agent 公开设置 |
| `agent.own@1` | `mixin.agent.own` | 提供厂商原生模型选项 |
| `agent.patches@1` | `mixin.agent.connect` | 更新 Agent 配置中由宿主管理的字段 |
| `auth.actions@1` | `mixin.auth.action` · `mixin.auth.actions` | 执行用户选定的账号操作 |
| `auth.browser@1` | `mixin.auth.begin` · `mixin.auth.complete` | 通过获准的浏览器地址登录 |
| `auth.calls@1` | `mixin.auth.calls` | 使用另行授权的凭据查询订阅用量 |
| `auth.checkin@1` | `mixin.auth.checkin` | 使用另行授权的账号凭据签到 |
| `auth.import@1` | `mixin.auth.import` | 导入用户提供的账号凭据 |
| `auth.interactive@1` | `mixin.auth.authorize` · `mixin.auth.callback` · `mixin.auth.cancelAuthorization` · `mixin.auth.prompt` · `mixin.auth.validate` | 完成交互式账号授权 |
| `auth.refresh@1` | `mixin.auth.refresh` | 续期已授权的账号会话 |
| `auth.vendor_cli@1` | `mixin.auth.cliInstall` · `mixin.auth.cliInstalled` | 提供厂商 CLI 安装入口 |
| `context.hint@1` | `context_hint@1` | 提供模型上下文窗口限制 |
| `declarative.rules@1` | `declarative` | 由网关执行声明的规则 |
| `extensions.plan@1` | `extensions` | 安装经核对的扩展项 |
| `gateway.model_map@1` | `mixin.gateway.onBegin` 中的 `body.model` | 在同一供应商内改用其他已启用模型，可能改变费用 |
| `gateway.on_account@1` | `mixin.gateway.onAccount` | 选择或跳过已授权账号，使用不透明的账号标识 |
| `gateway.on_attempt@1` | `mixin.gateway.onAttempt` | 交付前检查上游模型名，可重发、切换目标或拒绝响应。重发可能再次计费 |
| `gateway.on_begin@1` | `mixin.gateway.onBegin` | 选择候选前读取或改写请求正文 |
| `gateway.on_event@1` | `mixin.gateway.onEvent` | 读取、改写或丢弃流式事件 |
| `gateway.on_finish@1` | `mixin.gateway.onFinish` | 在请求结束时读取请求正文与回复 |
| `gateway.on_headers@1` | `mixin.gateway.onHeaders` | 向上游请求添加限定的 x-mixin 元数据头 |
| `gateway.on_provider@1` | `mixin.gateway.onProvider` | 查看本次选中的供应商，读取、改写或拒绝其请求 |
| `gateway.on_request@1` | `mixin.gateway.onRequest` | 读取、改写或拒绝准备发送的请求 |
| `gateway.on_response@1` | `mixin.gateway.onResponse` | 读取和改写完整响应快照 |
| `gateway.on_route@1` | `mixin.gateway.onRoute` | 调整上游路由选择 |
| `gateway.on_sign_in@1` | `mixin.gateway.onSignIn` | 接收登录事件 |
| `gateway.on_usage@1` | `mixin.gateway.onUsage` | 接收每次请求的模型、用量、耗时与费用 |
| `gateway.request_options@1` | `mixin.gateway.onBegin` · `mixin.gateway.onProvider` | 调整采样、推理、输出及服务档位或规范化工具参数，可能改变费用 |
| `health.suggest@1` | `health_suggestion` | 提交影响后续故障转移的健康建议 |
| `host.auth.lock@1` | `mixin.auth.lock` | 更新期间锁定已授权的会话 |
| `host.auth.remove@1` | `mixin.auth.remove` | 移除已授权的会话 |
| `host.auth.set@1` | `mixin.auth.set` | 替换已授权的会话 |
| `host.credentials.status@1` | `mixin.credentials.status` | 检查获准凭据是否已配置以及过期时间 |
| `host.log@1` | `mixin.app.log` | 记录受限诊断代码 |
| `host.models.load@1` | `mixin.load` | 上报本供应商各模型的负载 |
| `host.models.tag@1` | `mixin.tag` | 更新模型标签 |
| `host.read.providers_list@1` | `页面 providers:list` | 读取供应商名称、标识和内置图标 |
| `host.read.usage_day@1` | `页面 usage:day` | 读取按日期汇总的用量 |
| `host.read.usage_summary@1` | `mixin.read` · `页面 usage:summary` | 读取汇总用量 |
| `host.reports.accounts@1` | `mixin.account` · `mixin.accounts` | 按获准的账号档案分别上报数据 |
| `host.toast@1` | `mixin.tui.showToast` | 显示应用内通知 |
| `host.usage.report@1` | `mixin.usage` | 上报插件在网关之外产生的用量 |
| `metrics.own@1` | `counter@1` · `ratio@1` | 汇总本插件已获准的指标 |
| `observe.attempt@1` | `mixin.extension.attempt` | 每次上游尝试结束后接收获准的摘要字段 |
| `observe.reported_model@1` | `订阅字段 reported_model` | 读取上游实际报告的模型名 |
| `observe.turn@1` | `mixin.extension.turn` | 一轮结束时接收获准的摘要字段 |
| `observer.health@1` | `mixin.observer.onTurnFinished` | 读取请求摘要并提供供应商健康建议 |
| `operation.bind@1` | `action@1` | 执行已声明的插件记录管理操作 |
| `privacy.detect@1` | `mixin.privacy.detect` | 将指定供应商的请求文本交给本机隐私检测插件 |
| `probe.active@1` | `mixin.probe.analyze` · `mixin.probe.plan` | 主动发送探测请求，会消耗供应商额度 |
| `provider.account_pool@1` | `mixin.account` · `onAccount 席位` | 允许按请求选择授权范围内的多个账号档案 |
| `provider.fetch@1` | `mixin.provider.fetch` · `SDK 内部读取` | 允许插件读取请求正文、自行调用上游并返回响应 |
| `provider.http@1` | `mixin.provider.fetchQuota` · `mixin.provider.listModels` · `mixin.provider.prepareRequest` | 发现模型、准备供应商请求和查询额度 |
| `provider.selected_credential@1` | `prepareRequest 返回 uses_refresh_credential` | 标识本次请求实际使用的凭据以便续期 |
| `provider.wire_policy@1` | `listModels 返回 wire` | 按模型指定协议和相对接口路径 |
| `request.policy@1` | `transform@1` | 对请求正文应用声明的策略 |
| `route.hint@1` | `route_hint@1` | 建议优先尝试的备用目标 |
| `search.list@1` | `mixin.search.list` | 公开可用搜索来源 |
| `search.query@1` | `mixin.search.query` | 通过插件执行搜索 |
| `search.read@1` | `mixin.search.read` | 读取插件搜索来源的结果 |
| `service.read@1` | `interval@1 的 fetch_json` | 从已授权的固定地址读取快照 |
| `state.own@1` | `mixin.extension.migrate` | 保存和迁移本插件自己的状态 |
| `stream.policy@1` | `stream_filter` | 按声明规则处理响应流 |
| `task.interval@1` | `mixin.extension.tick` | 定期执行已登记的回调 |
| `tool.call@1` | `mixin.tool.call` | 允许获准的客户端执行插件工具 |
| `tool.list@1` | `mixin.tool.list` | 向获准的客户端公开插件工具列表 |
| `ui.action@1` | `mixin.action.run` | 提供由用户触发的插件操作 |
| `ui.page.options@1` | `页面 options.get` · `options.set` | 从页面编辑本插件的非密钥设置 |
| `ui.page.replace@1` | `ui.page.replaces` | 从指定的内置入口打开插件页面 |
| `ui.page.service@1` | `mixin.page.service` | 允许插件页面调用已声明的后台方法 |
| `ui.page@1` | `ui.page` · `ui.panels` | 在隔离框架中显示插件页面或面板 |
| `ui.target@1` | `模型行与目标动作` | 将插件操作限定到选定的模型 |
| `ui.view@1` | `mixin.ui.render` | 在应用内显示插件提供的结构化内容 |

## 原版社区中间件的实测结果

验证对象是 [magpie-community/plugins 93faba4](https://github.com/magpie-community/plugins/tree/93faba4957195665fac4b986369d57ec1d551708/packages) 中的四份 JavaScript。市场测试按 SHA-256 核对原文件，复制到隔离安装，并由 `sdk/magpie-gateway.mjs` 把原导出注册为 Mixin 回调。网关和 Node 子进程使用实际构建，推理与计费响应来自本地夹具。

| 原包 | 检查点 | 结果 |
| --- | --- | --- |
| [empty-reply](https://github.com/magpie-community/plugins/blob/93faba4/packages/empty-reply/empty-reply.middleware.js) | 有无中间件，空回复和正常回复，流式和整包 | 空回复变成显式失败，正常内容保留。5 次调用只请求了 5 次上游。 |
| [model-map](https://github.com/magpie-community/plugins/blob/93faba4/packages/model-map/model-map.middleware.js) | 映射同供应商两个已选模型 | 实际请求 `m2`，SSE 和整包向客户端保留原名 `m1-plugin-workbuddy`。 |
| [service-tier](https://github.com/magpie-community/plugins/blob/93faba4/packages/service-tier/service-tier.middleware.js) | 按供应商指定服务档位 | 上游收到 `service_tier: "priority"`。 |
| [required-array](https://github.com/magpie-community/plugins/blob/93faba4/packages/required-array/required-array.middleware.js) | 无参数函数工具 | 上游收到 `parameters.required: []`，工具名和既有约束均保持。 |

启用同一组外部夹具时，将 `MIXIN_TEST_MAGPIE_PACKAGES` 指向前述提交的 `packages` 目录，运行下方市场的 `check_workbuddy_credentials.py`。脚本不下载或执行未经核对的模块。普通的离线测试不依赖第三方源码。

## 验证路径

从 Mixin 仓库根运行，检查实际构建。下列命令读取真实接口并运行本机集成测试。需要 Node 18 或以上，主动指纹测试另需 Node 22 或以上。

```sh
cargo build --locked
target/debug/codex-mixin --no-tui interface --json | jq '.plugin_platform'
cargo test --locked --test native_plugins --test panel_interaction
cargo test --locked --test gateway_http --test websocket_proxy
```

从市场仓库根运行，`MIXIN_TEST_HOST` 指向上面同一个二进制。`MIXIN_TEST_OLD_NODE` 可指向 Node 18 以验证低版本的行为。所有测试使用隔离配置与离线夹具。

```sh
python3 scripts/build_market.py --check
MIXIN_TEST_HOST=/path/to/codex-mixin MIXIN_TEST_OLD_NODE=/path/to/node18 node --test scripts/test_*.mjs
python3 scripts/check_workbuddy_hosts.py --host /path/to/codex-mixin
python3 scripts/check_workbuddy_credentials.py --host /path/to/codex-mixin
```

SDK 的发现测试逐项比对实际 CLI 和 SDK 的回调字典、反向调用清单、权限协商结果。若旧宿主缺少发现字段，该项会显示跳过。未报告的上游事实、未安装的第三方插件及需联网授权的实际权益应分别验证。
