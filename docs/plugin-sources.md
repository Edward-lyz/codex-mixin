# 插件来源与固定版本更新

本地安装可直接填写插件目录或 ZIP 文件路径。ZIP 支持未压缩和 Deflate，`mixin-plugin.json` 应位于根目录或唯一一层外包装目录内。在压缩包所在目录运行 `codex-mixin --no-tui plugin plan ./plugin.zip --json` 预览权限，安装时使用同一路径。更新会重新读取该文件，请保留原路径。其他本地压缩格式请先解压，再选择含清单的目录。

Mixin 可以从配置的市场、目录、tar.gz 直链、npm 精确版本或 GitHub 固定提交安装原生插件。npm 和 GitHub 模式要求包根目录含 schema 2 的 `mixin-plugin.json`。包可以有一层外包装目录。原生 Node 插件需要事先打包其依赖。宿主只下载、校验和解包，授权后才运行 Mixin 的 sidecar 握手。npm 生命周期脚本、Git 钩子和第三方包的兼容入口不会作为安装过程执行。

市场有三种选包方式。普通 `plugins` 记录保留兼容包，`negotiated` 提供协商版。需要新宿主才能解析的清单可声明 `capability_upgrade`，只有所列能力全部存在且包版本更高才会作为协商候选。没有旧版实现的新插件放在 `negotiated_plugins`，旧宿主会忽略该字段。所有包仍要核对摘要和身份，安装时独立授权。

市场索引和直链默认访问 `raw.githubusercontent.com`。该主机不可达时，宿主会对同一仓库和固定引用改用 GitHub API 拉取索引与包内容；大文件经 Git blob API 获取，仍按市场清单中的 SHA-256 校验。默认 API origin 为 `https://api.github.com`，可用环境变量 `CODEX_MIXIN_PLUGIN_GITHUB_API_ORIGIN` 指定可信镜像；值只接受 HTTPS origin 或数值环回 HTTP origin。

## 预览和安装

以下命令在任意工作目录运行。示例的包名、仓库、版本和提交是占位值，替换为实际存在并由你信任的原生 Mixin 插件。

```sh
codex-mixin --no-tui plugin plan 'npm:@example/mixin-plugin@1.2.3' --json
codex-mixin --no-tui plugin plan 'github:owner/repo@0123456789012345678901234567890123456789' --json
codex-mixin --no-tui plugin install 'npm:@example/mixin-plugin@1.2.3' --approve-plan PLAN_DIGEST --json
```

从预览中复制 `plan_digest`，并按预览的权限补充所需 `--grant`、`--grant-origin`、`--grant-credential` 和 `--grant-scope`。审批同时绑定来源、包内容和已有安装修订。下载内容或审批范围改变时，需要重新预览。

同一 ID 只能安装一份插件。换用其他目录、市场索引或下载地址时，如果来源不同或无法确认相同，直接安装会在替换前停止，保留原包、设置和启停状态。用 `plugin source ID --json` 查看现有来源，用 `plugin plan SOURCE --json` 核对候选包。确定要替换时，执行 `plugin install SOURCE --approve-plan PLAN_DIGEST` 并按计划单独授权。换源后保留启停选择，原设置和授权不会转给新来源。原安装含已保存的插件凭据时，审批也不能直接换源。

npm 工件必须由同一注册表域返回，包名、精确版本、SHA-512 完整性和 Mixin 清单版本都需匹配。GitHub 使用完整的 40 位十六进制提交，下载地址采用 codeload 的固定提交归档。两种来源均拒绝 HTTP 重定向。宿主记录实际工件 SHA-256 和解包内容摘要。

## 查找已停用的缺包插件

在任意目录运行 `codex-mixin --no-tui plugin status`。停用的插件如果整个安装目录已丢失，状态列表会显示其 ID、停用状态和下一步操作。查询只读本地状态，保留现有授权和启停选择。

自动化可读取 `plugin status --json` 的可选字段 `missing_disabled_plugins`。它将插件 ID 映射到建议动作，空时省略。原有 `plugins` 数组继续提供有清单的插件摘要。

- `update` 表示有原审批回执。运行 `codex-mixin --no-tui plugin update ID`，宿主会在恢复时核验原来源和包内容。
- `review_source` 表示缺少审批回执。找到可信的原始来源后，先运行 `codex-mixin --no-tui plugin plan SOURCE --json` 审查，再决定是否重新安装。

## 检查与更新

```sh
codex-mixin --no-tui plugin source my-plugin --json
codex-mixin --no-tui plugin update-check my-plugin --json
codex-mixin --no-tui plugin update-check my-plugin --source 'npm:@example/mixin-plugin@1.3.0' --json
codex-mixin --no-tui plugin plan --update my-plugin --source 'npm:@example/mixin-plugin@1.3.0' --json
codex-mixin --no-tui plugin update my-plugin --source 'npm:@example/mixin-plugin@1.3.0' --approve-plan PLAN_DIGEST --json
```

`source` 只读安装记录和签发时绑定的来源。npm 的 `update-check` 查询 `latest` 标签，只有更新的版本才会下载并生成候选计划。GitHub 的 `update-check` 默认显示 `pinned`；传入新的固定提交才检查候选。检查不会执行插件或改动安装。实际更新必须显式指定固定版本或提交，并提交该候选的审批摘要。包名或仓库和注册表来源须与原安装同一身份。旧市场、目录和直链沿用原更新方式。

从目录或直链安装的旧版插件（`schema_version: 1`）可能没有审批回执。此时 `plugin update-check ID --json` 会比对来源和完整包内容。一致时显示 `current`，即使版本号没变，只要包内文件有变化也会显示 `candidate`。检查不会补发回执或授予权限。

默认来源分别为 `https://registry.npmjs.org` 和 `https://codeload.github.com`。可信镜像可使用环境变量 `CODEX_MIXIN_PLUGIN_NPM_REGISTRY` 或 `CODEX_MIXIN_PLUGIN_GITHUB_ARCHIVE_ORIGIN` 显式指定。镜像值只接受 HTTPS origin 或数值环回 HTTP origin。镜像是审批身份的一部分，切换镜像后已有审批和固定来源的更新授权不会沿用。

如果下载失败，错误会指出失败的是 npm 版本信息、npm 包还是 GitHub 归档，并显示来源主机和对应的环境变量。连接中断或超时时，先核对网络、代理和镜像设置。遇到 HTTP 404 时，核对包名、版本或提交。已有安装可用 `plugin source ID --json` 核对来源与审批回执。

查询 npm 版本或暂存外部包失败时，`--json-errors` 返回 `before_commit` 和 `committed: false`。原有安装和授权保持不变。服务恢复后可重试原命令，宿主仍会核验审批摘要。

## 恢复丢失的插件包

如果 `plugin status` 提示安装目录丢失，且原安装记录和审批回执仍在，可在任意目录用插件 ID 恢复原包。将 `my-plugin` 换成提示中的 ID。

```sh
codex-mixin --no-tui --json-errors plugin update my-plugin --json
codex-mixin --no-tui plugin status --json
```

恢复时省略 `--source` 和所有审批参数。宿主从原来源取回包，核验来源身份、完整包摘要和授权记录后恢复文件。原有设置、授权、启停状态和固定版本保持不变。恢复过程不执行插件代码。可通过 `plugin logs my-plugin --json` 查看 `restored` 事件。

如果来源或包内容变化，命令会拒绝恢复。请核对原来源，或用 `plugin plan SOURCE --json` 重新审查候选包。已有目录中的文件损坏仍会报告校验错误。正常安装的插件继续按上面的更新流程处理。
