# 用一台 VPS 给自己的电脑提供 Mixin 模型

在 VPS 登录服务商、选模型、配置[模型路由](model-routing.md)。每台电脑只需配对一次，之后继续使用本机的 Mixin 配置 Codex、Claude Code 等客户端。本机发给云端模型的请求会经过 VPS，供应商密钥和 OAuth 登录留在 VPS。

## 1. 在 VPS 启动

两端都运行 `codex-mixin interface --json`，确认 `capabilities.remote_mixin` 为 `true`。要在客户端查看云端总量，两端还需支持 `capabilities.remote_usage`。服务端和管理命令使用同一个系统用户和配置目录。先添加服务商并选择要发布的模型。

```sh
codex-mixin providers list --json
codex-mixin models --json
codex-mixin serve --remote-only --bind 127.0.0.1:8317
```

最后一条命令在前台运行，可交给进程管理器托管。它只挂载 `/mixin/` 和用于存活检查的 `/healthz`，会重读保存的配置。已有普通 Mixin 网关也提供配对接口，使用原端口时只需运行一个网关。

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

也可在服务端 Web 面板的 **访问密钥 → 远程 Mixin** 填写地址和设备名称。链接由网关自行生成，10 分钟内有效，首次兑换后失效。把它交给自己的设备即可，无需第三方短链服务。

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

网关根地址支持 HTTPS。HTTP 仅接受回环 IP，供 SSH 隧道或本机使用。对应的短链以 `mixin://` 或 `mixin+http://` 开头。短链只用于配对，推理使用独立的设备密钥。

## 3. 选模型、用路由、查额度

假设服务端在 `work` 服务商上发布了 `code`，并配置了 `auto/backup`，本机给网关取的 ID 为 `vps`。

| 客户端入口 | 看到的内容 |
|---|---|
| 本机 `/v1/models`、模型选择器 | `code-work-vps` 和 `vps/auto/backup`。使用后者时由 VPS 执行路由 |
| `codex-mixin remote status vps --json` | 网关版本、服务商状态、实时发布的模型、本机选中状态、来源和参考单价、上下文和工具能力、额度窗口 |
| `codex-mixin quota --provider vps/work --json` | 单个服务商的已用、剩余、单位和可用的重置时间 |
| 桌面额度、菜单栏与 Web 概览 | 带来源名称的额度窗口。某个窗口可置顶到菜单栏 |

首次接入默认选中所有已发布的模型。本机网关运行时默认每 30 秒检查一次目录，沿用该服务商设置的自动刷新开关和间隔。服务端增删模型、调整路由后，选择全部的设备会跟随更新，手动选过的设备保留自己的选择。仅价格表或能力缓存变更时，服务端每 15 分钟更新一次目录版本。要立即同步，在客户端运行 `codex-mixin providers discover vps`。用 `providers list --json` 查看本机缓存和最后一次刷新错误。

本机的 Responses、Chat Completions 和 Messages 客户端继续连接本机网关，直接选上表中的模型 ID。模型目录的 `origin` 给出服务商、原始模型 ID、路由类型和可用的美元参考价。VPS 执行自己配置的路由，电脑无需维护同一套路由规则。主模型失败后仍通过同一个路由名调用，实际承接请求的已发布模型可在本机用量明细中查看。即使自动同步已关闭，网关新加的备用模型也能随这次响应传回来源和参考价，不改变电脑上的模型菜单。

额度由 VPS 向上游读取，多台电脑共享 30 秒缓存。未配置额度接口、上游查询失败时会展示对应状态。额度与本机请求用量分开统计。只发布这台网关自己的服务商，避免再转发到另一台远程 Mixin。

设备可以调用已发布的模型及路由，包括使用托管认证的服务商。模型支持的图片输入可以随对话发送。独立的图片生成和编辑接口会另外选择账号，因此保留在本机接口中。

## 4. 分开看本机和云端用量

在桌面应用或 Web 面板的用量页切换来源。**本机用量**包括从这台电脑发出的请求，可查看单次请求和会话。**云端总量**按服务商、模型和日期汇总当前发布的模型，包含所有设备和 VPS 本机对它们的调用。两者有重叠，不能直接相加。云端视图不提供其他设备的会话、请求内容、逐次明细或错误文本。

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

在 VPS 用列表里的 `id` 替换 `DEVICE_ID`，可取消待配对链接或吊销已连接设备。新请求会立即被拒绝，其他设备继续使用。每个已配对设备都可以调用该网关发布的模型、读取服务商额度和已发布模型的汇总用量。管理面板和供应商凭据独立保管。

配对失败时，先检查隧道或 HTTPS 路径，再确认短链是否已使用或过期。若命令报告已保存但模型刷新失败，恢复连接后用 `providers discover` 重试。设备已吊销时，在客户端移除原远程服务商，然后使用新链接配对。
