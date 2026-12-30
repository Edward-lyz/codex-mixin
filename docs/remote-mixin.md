# Remote Mixin 远程共享

## 在桌面和 Web 面板分享模型

打开桌面端 **设置 → 远程共享** 或 Web 面板 **访问密钥 → 远程共享**，启动分享端的本地网关。选择 **Cloudflare 加密中转**，设置可用模型、并发和用量上限，填写设备名称并生成短链。在接收端 **服务商 → 添加服务商 → Remote Mixin** 粘贴短链。两端都须使用支持 `mixin+e2e://` 的版本，旧版需先更新。

- **加密中转**。两端都主动连接 `mixin.edwardlyz.top`。短链中包含分享端证书指纹和一次性凭据。请通过可信渠道私下发送，10 分钟内有效，限兑换一次。中继可以观察 IP、公开指纹、连接时间和流量大小。配对凭据、设备密钥及对话通过设备间的 TLS 1.3 通道传输。分享者和上游仍能看到交给他们的请求。详见[开源中继及隐私说明](../cloudflare/relay/README.md)。
- **局域网直连**。在可信私有网络中选择网卡 IP，或选择已有网关地址。HTTP 会明文传输凭据和对话。
- **授权**。桌面默认每台设备并发 1 个请求。点击「模型与额度」，先选服务商，再勾选一个或多个模型。为每个服务商分别选官方窗口与分配比例，或设每日、每月请求数。选「跟随所有已发布模型」会清除分组限制并跟随后续发布。设置只应用于新签发的短链。分享者本机网关执行配额检查。
- **停止**。撤销授权仅影响指定设备。停止分享会断开本次中转或额外的局域网监听并撤销其所有授权。原网关地址签发的独立授权需单独撤销。保持分享端在线，重启后会恢复未停止的分享。

已有运行中的网关时，可在分享者电脑上运行以下命令。

```sh
codex-mixin remote share --via community --name laptop --max-concurrent 2 \
  --limits-json '{"budgets":[{"source":"custom","period":"day","unit":"requests","total":50,"percent":100}]}'
codex-mixin remote devices --json
```

使用 `codex-mixin remote unshare` 停止分享。两端强制使用 TLS 1.3 的 X25519MLKEM768 混合后量子密钥交换，证书签名仍为传统算法。

### 公共中继灰测

- **流式回复**。首段立即发送，后面的小片段最多合并 40 毫秒或 8 KiB，再交给加密通道。流结束时送出剩余内容。无需重新配对。
- **模型同步**。开启自动刷新后，新版接收端启动时同步一次。同一条加密连接上，分享端配置变化只发失效通知，接收端重新鉴权后读取目录。约 10 分钟无业务活动后暂停订阅，下一次实际使用时再校验。若分享端较旧，刷新间隔用作有请求时的冷却时间，不会单凭定时器发请求。旧接收端仍按原有方式查询。若要立刻获取新增模型，可在服务商页面刷新或运行 `codex-mixin providers discover <服务商ID>`。
- **用量与额度**。打开用量页或手动刷新时会查询中转服务商。用量页可见或菜单栏固定远程额度时，桌面端沿用本地用量计数，发现该中转服务商有新请求再自动更新。其他设备单独产生的消耗可在需要时手动刷新查看。分享端对官方额度的本地采样不受影响。
- **用完中继预算**。新连接会收到 HTTP 429 和 `Retry-After`，已连接设备用完预留消息后会断开。每日北京时间 08:00 重置，期间仍能使用本机模型和独立的直连网关。中继用量和分享者分配的模型额度分别计算。详见[中继预算和隐私](../cloudflare/relay/README.md)。

### 仅给加密中转配置出站代理

如果所在网络要求通过公司代理访问公网，可在分享端或接收端的配置文件旁设置 `config.json.relay-proxy`（自定义配置文件名时追加 `.relay-proxy`）。文件中只放一行 HTTPS 代理地址，例如 `https://proxy.example.com:8443`，也可使用无需认证的 HTTP CONNECT 代理。macOS 和 Linux 下请设置权限为 `600`，Windows 下 Mixin 会在读取前收紧文件访问权限。若地址含认证信息，请将整个文件视为密钥，不要提交或分享。

该设置仅用于新建的 Cloudflare 中转连接，包括注册、接入和推理隧道。它不会改变模型上游、局域网直连或其他进程的代理设置。配置错误时连接失败，不会绕开指定代理。删除文件后，新中转连接恢复直连。

## 已有 VPS 的直接连接

在 VPS 登录服务商、选模型、配置[模型路由](model-routing.md)。每台电脑只需配对一次，之后继续使用本机的 Mixin 配置 Codex、Claude Code 等客户端。本机发给云端模型的请求会经过 VPS，供应商密钥和 OAuth 登录留在 VPS。

## 1. 在 VPS 启动

两端都运行 `codex-mixin interface --json`，确认 `capabilities.remote_mixin` 为 `true`。要在客户端查看云端总量，两端还需支持 `capabilities.remote_usage`。服务端和管理命令使用同一个系统用户和配置目录。先添加服务商并选择要发布的模型。

```sh
codex-mixin providers list --json
codex-mixin models --json
codex-mixin serve --remote-only --bind 127.0.0.1:8317
```

最后一条命令在前台运行，可交给进程管理器托管。它只挂载 `/mixin/` 和用于存活检查的 `/healthz`，会重读保存的配置。已有普通 Mixin 网关也提供配对接口，使用原端口时只需运行一个网关。

**可信内网直连**时，把上面的启动命令换成下面第一条，在另一个终端执行第二条。两处 IP 都换成客户端能访问的服务器私有 IP。客户端对该 HTTP 网关直连，跳过环境变量和系统代理。HTTP 会明文传输配对凭据、设备密钥、请求和响应。仅在可信网络使用，并限制可访问该端口的来源。

```sh
codex-mixin serve --remote-only --bind 10.0.0.8:8317
codex-mixin remote invite --name laptop --url http://10.0.0.8:8317
```

**有域名时**，让 HTTPS 反向代理把 `https://ai.example.com/mixin/*` 原路径转发到 `http://127.0.0.1:8317/mixin/*`，保留认证头，关闭流式响应缓冲。普通网关按连接来源判断本机和内网访问，反向代理只应公开 `/mixin/`。管理面板保持私有。

**仅使用 SSH 时**，在客户端保持下面的隧道。选用空闲的本机端口，以便本机网关仍能监听 8317。

```sh
ssh -NT -L 127.0.0.1:18317:127.0.0.1:8317 user@your-vps
```

## 2. 生成短链并在另一台电脑接入

在 VPS 的另一个终端中为每台电脑单独生成一个链接。将示例地址换成网关根地址。使用 SSH 隧道时填 `http://127.0.0.1:18317`。

```sh
codex-mixin remote invite --name laptop --url https://ai.example.com
```

也可在服务端 Web 面板的 **访问密钥 → 远程 Mixin** 点击地址候选项，自动填入协议、IP 和实际监听端口，再填写设备名称。选择客户端能访问的地址。更换网卡或重启网关后可点「刷新」。使用 HTTPS 反向代理或 SSH 隧道时，可手动填写网关根地址。

链接由网关自行生成，10 分钟内有效，首次兑换后失效。把它交给自己的设备即可，无需第三方短链服务。

在另一台电脑的桌面应用或 Web 面板打开 **新增服务商 → Remote Mixin**，粘贴短链。名称可留空。若使用 CLI，运行以下命令后按提示粘贴，终端会隐藏输入。

```sh
codex-mixin remote join --id vps --display-name "My VPS"
codex-mixin remote status vps --json
codex-mixin quota --provider vps --json
```

也可以直接通过 SSH 传递一次性短链。下列命令在客户端运行，用于首次配对。

```sh
ssh user@your-vps 'codex-mixin remote invite --name laptop --url https://ai.example.com' |
  codex-mixin --no-tui remote join --id vps --json
```

域名和公网 IP 需要 HTTPS。HTTP 接受回环 IP、私有 IPv4（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）和 IPv6 ULA（`fc00::/7`）。对应的短链以 `mixin://` 或 `mixin+http://` 开头。短链只用于配对，推理使用独立的设备密钥。

### 给一台电脑或一把密钥分配额度

在服务端 Web 面板打开 **访问密钥**。在 **远程 Mixin** 或 **生成访问密钥** 下展开 **访问限制**，可以同时设置以下三项。留空会保留原来的完整访问权限。先用 `codex-mixin interface --json` 确认签发端和运行中的网关均支持 `capabilities.remote_access_limits`。

| 设置 | 生效方式 |
|---|---|
| 最大并发请求数 | 同一个网关进程按授权分别计数，流式请求到结束或断开才释放名额。目录和额度查询不占名额 |
| 可见模型 | 选择全部会跟随网关新发布的模型。指定模型时使用服务端的完整模型 ID。虚拟路由须同时授权路由和全部成员，直接请求也不能转到未授权的备用模型 |
| 添加预算 | 每个服务商可配置一个份额，同一服务商的模型共享。还可设置所有服务商合计的上限。两个限制同时生效，未列出的服务商只受总上限和模型范围约束 |

#### 按官方额度变化分摊

例如，给一台电脑分享两个 Gemini 模型，允许它使用 AGY 的 Gemini 7d 总额度的 50%。在「模型与额度」中选择 AGY，勾选模型，选择 Gemini 7d，输入 50 后应用。Web 面板中选「指定模型」，在「添加预算」中选择服务商和「分摊官方窗口用量」。CLI 使用 `quota --provider agy --json` 返回的 `quota_id`，模型使用 `models --json` 返回的完整 ID。

```sh
codex-mixin remote share --name laptop --max-concurrent 1 \
  --limits-json '{"models":["gemini-4-hydrogen-agy","gemini-4-neon-agy"],"budgets":[{"provider_id":"agy","source":"sampled","unit":"percent","quota_id":"gemini-weekly","percent":50}]}'
codex-mixin remote devices --json
```

- 50% 对应本次授权在整个官方周期内累计可用的 50 个百分点。签发前的消耗不计入这条短链，其他客户端仍会消耗同一账号的可用余额。
- 以金额或积分计量的窗口按**已用量的增量 ÷ 当前总额度**结算。例如已用/总额由 80/100 变为 100/200，本次真实消费 20，分摊 10 个百分点。只调整总额度不计消费；退款后先恢复可用余额，相同的已用量不会再次扣给设备。 从未记录金额单位的旧版升级时，已扣的份额保留；首次读数建立同单位的基线，此后的消费继续分摊。
- 活跃时每 10 秒按服务商读取一次官方额度，以本机网关记录的实际服务商、模型、授权和逐次美元标价估算进行分摊。Gemini 与第三方模型分别统计，5 小时与 7 天窗口分别比较。同一窗口只出现一条短链时全额归它；当官方下降 1 个百分点，本机和该短链的成本比为 3∶1 时，短链计 0.25 个百分点。美元只作权重，不按它向接收者收费。
- 以已完成、已入账的请求为准。额度暂未变化时，同一官方窗口内的请求留在账本中等待下一次变化。观察不到匹配请求时，变化列为未归因。绕过 Mixin 的请求、尚未完成的请求和上游延迟可能影响估计。达到限额后拒绝后续请求，不能撤销已经发出的请求。
- 采样失败、读数过期或混合用量缺少可靠价格时暂停受影响的预算。空闲约两分钟停止定时查询，下次请求前补查。官方窗口到期后等待新窗口确认，网关重启不会清空已用份额。
- 分享者可在 `remote devices --json` 的 `meters` 查看 `used`、`limit`、`sample_status`、`unattributed` 及 `last_allocation`。最近一次分摊保留本设备最后 12 笔的行号、模型和成本，不记录提示词。接收者只能看到自己的额度，不会收到其他设备或本机的分摊明细。

#### 按固定总量限制

例如，将 `work` 的份额设为 20%，`private` 的份额设为 5%。当 `work` 的官方窗口总量为 500 次请求时，这台电脑最多可用 100 次。以下命令在 VPS 上运行，模型 ID 和服务商 ID 请替换为 `models --json` 与 `providers list --json` 中的实际值。

```sh
codex-mixin remote invite --name laptop --url https://ai.example.com \
  --max-concurrent 2 --model code-work --model chat-private \
  --limits-json '{"budgets":[
    {"provider_id":"work","percent":20,"source":"auto","total":500,"unit":"requests","period":"day"},
    {"provider_id":"private","percent":5,"source":"custom","total":1000000,"unit":"tokens","period":"month"}
  ]}'
```

不使用 Mixin 客户端的应用可以直接使用受限密钥。下例允许一个并发请求，每天最多 50 次上游执行，所有服务商合计。只在可信终端查看一次性显示的密钥。外部应用以 `https://ai.example.com/mixin/v1` 为 API 根地址，使用 Bearer 或 `x-api-key` 认证。对外只发布 `/mixin/`，或者使用 `serve --remote-only`。普通网关仍保留本机和局域网的免密路径。

```sh
codex-mixin config keys create --name notebook --max-concurrent 1 \
  --limits-json '{"budgets":[{"source":"custom","total":50,"unit":"requests","period":"day","percent":100}]}'
codex-mixin config keys list --json
codex-mixin config keys revoke KEY_ID
```

**额度来源和周期**

- `auto` 在签发时优先使用可计量的官方窗口。例如服务商额度接口提供 `{"unit":"requests","limit":500,"used":100,"reset_at":"2030-01-01T00:00:00Z"}`。需要唯一的请求数或 Token 总量、明确单位和未来的重置时间。无法归因的余额、账号百分比和多重窗口使用填写的自定预算。缺少可用的总量时签发失败。
- `official` 仅使用官方窗口。已采用官方额度的授权到期后须取得同单位的新窗口才能继续，查询失败时不会再发一份自定额度。其他服务商的有效预算仍可用。
- `custom` 使用自定的 `total`，单位为 `requests` 或 `tokens`，每天或每月 UTC 零点重置。省略 `provider_id` 表示设置总上限。比例为 1 至 100 的整数，按总量向下取整。每份授权独立设上限，多个上限可以重叠，不会预留或保证上游余额。

请求数按实际发往模型的执行尝试计，重试、故障转移和多模型协作可能占多次。Token 先按估算输入和输出上限预占，余额不足会收紧输出上限。完成后按上游报告的输入、缓存读写和输出结算。估算可能与上游不同，若本次结算超过上限，会按实际用量记录并阻止后续请求。中断、缺少完整用量回执时保留预占。原生压缩不支持输出上限，Token 受限时拒绝该调用。

网关在发送前检查剩余额度。本地校验失败和 OPTIONS 协商不扣请求数，上游拒绝后的再次发送需要新的份额。Token 预占和结算使用配置文件旁的私有回执，账本写入失败时，下一次读取或扣费会按原授权和窗口补记。进程异常退出导致回执缺失或损坏时，受影响的 Token 窗口会暂停准入，重置后恢复。迁移运行目录时请保留未结算的回执。

使用 `previous_response_id` 续接时，网关需要能在当前设备的上下文中验证并展开该记录。未启用上下文管理时，请发送完整历史。旧版只记录为 `official` 的用量保留在本机，不会随当前默认账号发布给远端。

未授权模型返回 HTTP 403。超出并发或预算返回 HTTP 429，错误码分别为 `concurrency_limit` 和 `budget_exhausted`。管理页的授权列表显示实际采用的来源、已用、上限和重置时间。若需更换权限，吊销旧授权并重新签发。

## 3. 选模型、用路由、查额度

假设服务端在 `work` 服务商上发布了 `code`，并配置了 `auto/backup`，本机给网关取的 ID 为 `vps`。

| 客户端入口 | 看到的内容 |
|---|---|
| 本机 `/v1/models`、模型选择器 | `code-work-vps` 和 `vps/auto/backup`。使用后者时由 VPS 执行路由 |
| `codex-mixin remote status vps --json` | 网关版本、服务商状态、实时发布的模型、本机选中状态、来源和参考单价、上下文和工具能力、额度窗口 |
| `codex-mixin quota --provider vps/work --json` | 单个服务商的已用、剩余、单位和可用的重置时间 |
| 桌面额度、菜单栏与 Web 概览 | 带来源名称的额度窗口。某个窗口可置顶到菜单栏 |

首次接入默认选中所有已发布的模型。直连网关默认每 30 秒检查一次目录，沿用该服务商设置的自动刷新开关和间隔。加密中转使用上面的通知机制。服务端增删模型、调整路由后，选择全部的设备会跟随更新，手动选过的设备保留自己的选择。仅价格表或能力缓存变更时，服务端每 15 分钟更新一次目录版本，接收端下次校验时读取。要立即同步，在客户端运行 `codex-mixin providers discover vps`。用 `providers list --json` 查看本机缓存和最后一次刷新错误。

本机的 Responses、Chat Completions 和 Messages 客户端继续连接本机网关，直接选上表中的模型 ID。模型目录的 `origin` 给出服务商、原始模型 ID、路由类型和可用的美元参考价。VPS 执行自己配置的路由，电脑无需维护同一套路由规则。主模型失败后仍通过同一个路由名调用，实际承接请求的已发布模型可在本机用量明细中查看。即使自动同步已关闭，网关新加的备用模型也能随这次响应传回来源和参考价，不改变电脑上的模型菜单。

额度由 VPS 向上游读取，多台电脑共享 30 秒缓存。未配置额度接口、上游查询失败时会展示对应状态。额度与本机请求用量分开统计。只发布这台网关自己的服务商，避免再转发到另一台远程 Mixin。

设备可以调用已发布的模型及路由，包括使用托管认证的服务商。模型支持的图片输入可以随对话发送。独立的图片生成和编辑接口会另外选择账号，因此保留在本机接口中。

## 4. 分开看本机和云端用量

在桌面应用或 Web 面板的用量页切换来源。**本机用量**包括从这台电脑发出的请求，可查看单次请求和会话。完整授权的 **云端总量** 汇总当前发布模型在所有设备和 VPS 本机上的调用。受限授权显示 **本授权用量**，只统计服务端保留的该授权记录。预算计数独立保存，不因清理历史明细而恢复。两种来源有重叠，不能直接相加。云端视图不提供其他设备的会话、请求内容、逐次明细或错误文本。

在客户端运行以下命令。第一条只查本机经过 `vps` 的调用，随后三条直接查询 VPS，分别查看 7 天合计、每日用量和最近 24 小时各服务商的分时用量。即使本机网关暂时停用，也可使用已配对的服务商查云端总量。

```sh
codex-mixin usage --turns --provider vps --json
codex-mixin remote usage vps --days 7 --json
codex-mixin remote usage vps --days 7 --daily --json
codex-mixin remote usage vps --series --window 24h --by-provider --json
```

例如，请求 `vps/auto/backup` 后由 `work` 的 `code` 完成，本机记录保留请求名 `catalog_slug`，实际来源为 `provider_id=vps/work`、`upstream_model_id=code`。多模型协作的成员调用以服务端分项统计为准。

费用按请求使用的模型、输入长度档位、缓存和输出 Token 估算。服务商账单和订阅余额以服务商为准。在模型合计和每日统计中，完全缺价时 `estimated_cost_usd` 为 `null`。分时费用只累计有标价的请求，缺价数量见 `unpriced_request_count`。旧版网关仍可提供模型，缺少来源、标价或用量查询时请升级两端并刷新目录。

## 5. 管理设备

```sh
codex-mixin remote devices --json
codex-mixin remote revoke DEVICE_ID
```

在 VPS 用列表里的 `id` 替换 `DEVICE_ID`，可取消待配对链接或吊销已连接设备。新请求会立即被拒绝，其他设备继续使用。列表中的 `limits` 为签发策略，`meters` 为每项预算的有效额度和本期消耗。管理面板和供应商凭据独立保管。

配对失败时，先检查隧道或 HTTPS 路径，再确认短链是否已使用或过期。若命令报告已保存但模型刷新失败，恢复连接后用 `providers discover` 重试。设备已吊销时，在客户端移除原远程服务商，然后使用新链接配对。
