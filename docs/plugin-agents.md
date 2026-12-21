# Agent 插件

Agent 插件通过宿主为第三方命令行客户端配置 Mixin。插件清单声明 `kinds: ["agent"]` 与 `capabilities.agent`。Schema 2 插件须声明并获授 `agent.patches@1`。运行时可用声明式配置，也可由 Node 插件通过 `agent.render_patches` 返回补丁。宿主创建并撤销独立的客户端密钥，补丁可用 `{{api_key}}` 占位符。回调接收网关地址和选定的模型目录，真正的密钥由宿主在写入时替换。

```json
{
  "id": "example-agent",
  "name": "Example Agent",
  "aliases": ["example-cli"],
  "user_agents": ["example-agent"],
  "detect_binaries": ["example"],
  "icon": "codex",
  "notice": "Restart Example Agent after changing its model.",
  "free_fields": [["model"]],
  "files": [{
    "root": "home",
    "relative_path": ".example/settings.json",
    "format": "json",
    "fields": [
      {"path": ["model"], "value": "{{default_model}}"},
      {"path": ["endpoint"], "value": "{{base_url_v1}}"},
      {"path": ["api_key"], "value": "{{api_key}}"}
    ]
  }],
  "model": {
    "file": ".example/settings.json",
    "path": ["model"],
    "prefix": "openai/"
  },
  "own_models": [{"value": "vendor-model", "model": "Vendor model", "direct": "OpenAI"}],
  "launch": {
    "model_flag": "--model",
    "config_args": {"--settings": ".example/settings.json"},
    "plain": ["login"]
  },
  "library": {
    "instructions": ".example/AGENTS.md",
    "mcp": ".example/mcp.json",
    "mcp_format": "claude",
    "skills": ".example/skills"
  }
}
```

- `files` 支持 JSON、YAML、TOML 和 dotenv。路径相对声明根目录，宿主拒绝越界、符号链接和受保护路径。多个文件可以分别保存供应商连接和启动模型。选择模型时，`model.file` 和 `model.path` 必须对应宿主管理的文件与字段，字段列入 `free_fields`。同一文件声明了可编辑的 `model.effort_path` 时，`--effort` 可以一并设置该模型支持的推理级别。断开连接用事务日志恢复宿主管理的配置。
- `launch_env` 变量可引用宿主占位符。启动参数按参数数组传递。`config_args` 只引用活动配置日志中已管理的文件。`plain` 匹配用户给出的第一个参数，匹配时按客户端原生方式启动。用户可从 CLI 显式启动。
- CLI 接受别名。内置名优先，冲突别名需要使用唯一 ID。`detect_dir` 可用来检测相对主目录的客户端目录。请求带客户端密钥时，用该密钥归属用量。请求缺少客户端密钥且宿主无法识别内置客户端时，唯一匹配的 `user_agents` 产品词可归属用量。用户代理标签仅用于计量。
- `icon` 可引用宿主内置图标名，`notice` 出现在模型命令的 JSON 响应中。变更宿主模型目录后，刷新客户端模型的命令会重新生成已接入插件的受管配置。`agent sync ID` 也可单独刷新某个已接入插件。重渲染保留用户编辑的自由字段，并继续使用该客户端的独立密钥。
- `library` 声明宿主可导入的本地路径。通过 `agent library ID instructions NAME --source PATH` 添加 Markdown，`skill` 安装一个 `SKILL.md`，`mcp` 接收符合目标客户端格式的单个 JSON MCP 配置对象。用 `--remove` 撤销该项。目标文件的无关内容保留，发生文件漂移时宿主拒绝覆盖。

## 读写模型

在仓库根执行以下命令。前提是安装并启用 Agent 插件。把参数中的示例模型 ID 换成列表返回的实际值。

```sh
codex-mixin --no-tui agent list --json
codex-mixin --no-tui agent connect example-agent
codex-mixin --no-tui agent sync example-agent
codex-mixin --no-tui agent model example-agent --json
codex-mixin --no-tui agent model example-agent --model demo-provider/demo-model --json
codex-mixin --no-tui agent run example-agent -- --help
codex-mixin --no-tui agent model example-agent --own --json
codex-mixin --no-tui agent model example-agent --own --model vendor-model --json
```

网关模型必须在宿主模型目录中。使用 `--own --model` 选择客户端原生模型时，宿主先断开正在管理的网关连接，再写入选定的原生模型。只有声明了模型字段的 Agent 支持宿主写入。

Node API 1.1 可申请 `agent.own@1`。宿主调用 `agent.own` 时发送 `{agent_id, model}` 并读取 `{models: [{value, model, direct}]}`。`model` 仅在当前值与清单中的原生模型匹配时提供，其余情况为 `null`。`value` 是实际写入配置的值。宿主保留本机配置内容，不将其中的认证字段发送给回调。未获得该权限时，读取清单中声明的 `own_models`。

Node API 1.1 可另外申请 `agent.base@1`。清单的 `base` 声明配置文件的 `root`、`relative_path`、`format` 和 `fields: [{key,path,values}]`。宿主仅把命中 `values` 中公开标量的字段投影到 `agent.render_patches` 和 `agent.own` 的 `base` 对象。凭据字段及重叠的受管字段会在清单验证时被拒绝。
