# 插件页面

在 schema 2 插件清单的 `requires` 中声明 `ui.page@1`，并将插件 API 范围包含 1.1。面板从已启用插件的详情打开页面。HTML、CSS 和 JS 路径相对包根，页面启动资源合计最多 256 KiB。

```json
{
  "ui": {
    "page": {
      "title": "Usage",
      "html": "page/index.html",
      "styles": ["page/style.css"],
      "scripts": ["page/app.js"],
      "assets": ["page/strings.json"]
    }
  },
  "requires": ["ui.page@1"],
  "optional": [
    "host.read.usage_summary@1",
    "host.read.usage_day@1",
    "host.read.providers_list@1",
    "ui.page.options@1"
  ]
}
```

页面运行于只允许脚本的独立沙箱。桌面版插件详情中的“打开页面”会启动本机地址上的面板，并在默认浏览器显示当前插件页面。宿主通过专属消息通道发送资源和数据。宿主 API、凭据和网络连接均在沙箱外。打开页面后等待 `await mixin.ready`，读取 `mixin.theme` 或注册 `mixin.onTheme(fn)`。主题提供 `dark`、`lang`、`locale`、`tokens` 和 `wall`，当前面板的 `wall` 为 false。色值也可通过 `--magpie-<token>` CSS 变量使用。通过 `mixin.visible` 和 `mixin.onVisibility(fn)` 跟踪页面可见状态。

## 宿主数据

给插件授予所需读取权限后，使用 `mixin.read(name, params)`。面板和 CLI 均检查读取权限，CLI 会在读取前后检查页面版本。

| 读取 | 所需权限 | 参数和返回值 |
| --- | --- | --- |
| `providers:list` | `host.read.providers_list@1` | 返回已配置供应商的 `id`、`name`，以及存在内置图标时的 `icon.src`。 |
| `usage:summary` | `host.read.usage_summary@1` | `period` 接受 `today`、`7d`、`30d`，默认 `today`。返回 UTC 聚合总量和按模型分组的用量。 |
| `usage:day` | `host.read.usage_day@1` | `date` 和 `from` 接受 `YYYY-MM-DD`。`date` 默认为指定时区的今天，`from` 默认为 `date`，也可用 `all`。`tz` 接受 IANA 时区，默认为 `UTC`。 |

`usage:day` 返回所选日期范围的总量、代理及模型分组（各最多 12 项）、以及截止所选日期最近 53 周的有调用日期。UTC 读取持久聚合，保留的调用明细用于归属代理，较早的数据归入未归属代理。非 UTC 日期按保留的调用时间分桶，返回 `retainedTurnsOnly: true`。响应的 `retainedFrom` 是所查范围内最早的保留调用日期。`icons` 提供内置图标的 data URL。费用以 USD 计。需用人民币展示时传入 `{currency: "CNY", rate: 7.2}` 这种显示参数，用返回的每美元汇率乘以 USD 费用。汇率由调用方传入，计算可离线完成。

## 设置、资源和动作

- `mixin.options.get()` 读取当前插件声明的非密钥设置。`mixin.options.set({...})` 需要 `ui.page.options@1`，仅非供应商插件可用。传 `null` 恢复字段默认值。凭据选择器和声明式策略绑定由宿主管理。面板允许每秒写一次。选项 JSON 超过 64 KiB 时返回 `options_too_large`。
- `mixin.asset("page/strings.json")` 返回 `{ type, data }`，其中 `data` 为 ArrayBuffer。文件必须显式列在 `ui.page.assets` 中并下载自插件安装包，单个文件最多 256 KiB。宿主拒绝绝对路径、目录穿越和符号链接。
- `mixin.plugin.open("plugin-id")` 在当前页面上方打开已安装或市场插件的详情，返回 `{ opened: true }`。详情可以由用户进一步操作。可见页面每 1.5 秒可发起一次。现有 `mixin.openPlugin(id)` 仍返回布尔值。
- `mixin.open(url)` 打开外部 HTTP(S) 页面。`mixin.copy(text)` 和 `mixin.text.copy(text)` 将文字写入剪贴板。`mixin.image.copy(png)` 写入 PNG，`mixin.image.save(png, name)` 通过浏览器下载 PNG。操作由当前可见页面上的用户交互发起，并在宿主面板中确认。图片为最多 16 MiB 的 PNG Blob。图片剪贴板需要支持 Clipboard API 的浏览器环境。浏览器下载返回 `{ path: "" }`。

### 选择枚举项

清单 2 的 `select` 设置在页面和 `plugin config set` 中都使用 `options[].value`，大小写必须一致。例如 `mode` 选项为 `{"label":"Slow","value":"slow"}` 时，提交 `"slow"`。传入未声明的值会拒绝整次修改，原设置和页面版本保持不变。短选项列表会直接出现在错误提示中。完整列表可在 `plugin status --json` 中查看对应插件的 `manifest.settings_schema`。

已安装的插件若声明了上述 `mode` 选项，在任意目录将 `ID` 换成插件 ID 后运行下面的命令。最后一条清除覆盖值，恢复清单默认值。通过宿主更改设置后，需重新获取页面版本。

```sh
codex-mixin --no-tui plugin config get ID --json
codex-mixin --no-tui --json-errors plugin config set --id ID --values-json '{"mode":"slow"}' --json
codex-mixin --no-tui plugin config set --id ID --values-json '{"mode":null}' --json
```

## 面板、替换和服务

- `ui.panels` 最多声明八个插件面板。每项以 `id`、`slot`、`title`、`html` 声明，可沿用页面的 `styles`、`scripts`、`assets`。槽位为 `agents`（Agent）、`usage`（用量）、`settings`（高级）或 `provider`（供应商详情）。供应商面板的 `mixin.context.provider` 包含显示名称和 ID。页面桥按面板内容调整 iframe，高度不超过 2400 px。
- `ui.page.replaces` 可指定 `context`、`routing` 或 `usage`，需要额外授权 `ui.page.replace@1`。同一入口由最早安装且仍获授权的插件占用，关闭页面仍可回到宿主内置内容。禁用插件会恢复默认入口，撤销授权后重新打开面板以刷新当前页面。
- `ui.page.page_actions` 最多声明八个 `{id, menu, title}`。菜单设为 `agent` 或 `provider` 后，动作出现在相应行或详情上。选择动作会打开页面，并通过 `mixin.onAction` 发送动作 ID 和当前对象的 `{id,name}`。
- Node 插件可通过 `ui.page.service.methods` 声明本页可调用的方法，并单独申请 `ui.page.service@1`。页面可读取 `mixin.service.methods` 并执行 `await mixin.service.call(method, params)`。宿主调用 Node 的 `page.service`，输入为 `{method,params}`。宿主检查当前页面版本、权限和方法名。每次参数最多 16 KiB，且为 JSON 对象。

## CLI 调试

安装并启用插件后，在仓库根目录运行这些命令。示例中的 `ID` 是插件 ID，`REV` 取自第一条命令返回的 `revision`。收到 `stale_revision` 时重新获取页面版本。

```sh
codex-mixin --no-tui plugin page ID --json
codex-mixin --no-tui plugin page-list --json
codex-mixin --no-tui plugin page-panel ID --panel panel-id --json
codex-mixin --no-tui plugin page-service ID --revision REV --method ping --params-json '{}' --json
codex-mixin --no-tui plugin page-read ID --name providers:list --revision REV --json
codex-mixin --no-tui plugin page-read ID --name usage:day --params-json '{"from":"all","tz":"UTC"}' --revision REV --json
codex-mixin --no-tui plugin page-read ID --name usage:summary --period 7d --revision REV --json
codex-mixin --no-tui plugin page-options ID --revision REV --json
codex-mixin --no-tui plugin page-options ID --revision REV --values-json '{"period":"7d"}' --json
codex-mixin --no-tui plugin page-asset ID --path page/strings.json --revision REV --json
```
