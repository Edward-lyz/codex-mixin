# 扩展指南

如何在不破坏架构边界的前提下扩展 codex-mixin。

## 在本地开发和安装原生插件

本地插件无需上架。准备一个目录，在目录根放置 `mixin-plugin.json`。`declarative` 适用于 Mixin 已提供的脱敏、流式守护和健康观测规则，无需 Node.js。`node_stdio` 适用于需要执行 JavaScript 的插件，例如自定义供应商、模型探测和插件操作。桌面安装包内置 Node.js，单独安装的 CLI 会从 `PATH` 查找 Node.js 18 或更新版本。

下面的示例在插件详情中显示一个按钮，点按后返回一条消息。新建 `hello-mixin` 目录，将这两个文件放入其中。

`mixin-plugin.json`

```json
{
  "schema_version": 1,
  "id": "hello-mixin",
  "name": "Hello Mixin",
  "version": "0.1.0",
  "description": "A local plugin with one action.",
  "description_zh": "带有一个操作的本地插件。",
  "kinds": ["tools"],
  "runtime": { "kind": "node_stdio", "entry": "index.mjs" },
  "ui": {
    "actions": [{ "id": "hello", "label": "打招呼", "primary": true }]
  }
}
```

`index.mjs`

```js
import { createInterface } from "node:readline";

const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of lines) {
  const { id, method, params } = JSON.parse(line);
  const response = { jsonrpc: "2.0", id };
  if (method === "action.run" && params?.payload?.action_id === "hello") {
    response.result = {
      plugin_id: "hello-mixin",
      action_id: "hello",
      ok: true,
      message: "你好，Mixin！",
    };
  } else {
    response.error = { code: -32601, message: "Method not found" };
  }
  process.stdout.write(`${JSON.stringify(response)}\n`);
}
```

从 `hello-mixin` 的父目录运行以下命令。第二条命令返回 `ok: true` 和 `你好，Mixin！`。

```sh
codex-mixin --no-tui plugin install --source ./hello-mixin --json
codex-mixin --no-tui plugin action --id hello-mixin --action hello --json
```

也可以在 Desktop 打开 **插件 → 从来源安装**，粘贴 `hello-mixin` 的绝对目录路径。安装后，从 **已安装 → Hello Mixin** 打开详情。Mixin 会复制源码，编辑后再次执行安装命令即可更新同 ID 的插件并保留其设置。依赖请打包进插件，安装时会跳过 `node_modules`，含符号链接的源码目录会被拒绝。

`node_stdio` 使用按行分隔的 JSON-RPC，标准输出留给协议，诊断写到标准错误。需要在详情页显示卡片或表格时，声明 `ui.slots` 并处理 `ui.render`。供应商、探测和响应结构见 [插件清单](../src/core/plugin/manifest.rs) 和 [RPC 数据结构](../src/core/plugin/contract.rs)。可参考市场中的 [WorkBuddy 供应商](https://github.com/Edward-lyz/codex-mixin-plugins/tree/main/plugins/workbuddy-proxy) 与 [声明式健康观测插件](https://github.com/Edward-lyz/codex-mixin-plugins/tree/main/plugins/model-health-observer)。只安装信任的 JavaScript 插件，插件子进程使用当前系统用户权限运行。

## 新增一个 provider 协议

1. 在 `provider` 定义协议枚举与路由元数据（纯规则）。
2. 在 `protocol` 新增请求转换与上游事件映射（纯数据，不发送网络）。
3. 在 `gateway::GatewayExecutor::stream_provider`（或 `provider.rs` 的
   发送分支）接线到 `upstream::UpstreamAccess` 发送。
4. 保持 stream 不整体 buffer，复用现有 `bytes` / `memchr` / SSE 解码模式。

## 新增一个编码客户端集成

1. 在 `clients` 实现配置渲染、原子写入与权限规则；CLI 保留用户提示，业务
   步骤走 `application` 用例。
2. 客户端密钥只通过既有存储路径流转，绝不写入日志或打印。
3. 服务启动与明确修复流程是密钥同步的合法触发点；不要把它放回全局命令分发。

## 修改网关热路径

- 请求转换、SSE 编解码是热路径：不要整体 buffer 响应、不要每请求重建
  client、不要引入热路径锁。

## 维护架构检查

`scripts/check_arch.sh` 的规则应与本文档的模块职责保持一致；新增模块后
如涉及边界，先更新脚本再提交。

## 提交流程

`cargo fmt --all -- --check`、`scripts/check_arch.sh`、
`cargo test --locked --tests` 必须通过；涉及 prompt cache 时跑
`./scripts/e2e_prompt_cache.sh`，涉及多 provider 时跑
`./scripts/e2e_multi_provider.sh`。
