# 本地隐私模型插件

本地模型在选定的供应商路由上识别个人信息。插件只返回检测范围。Mixin 在请求发往供应商前用会话级占位符替换命中的原文，并在流式回复里恢复。相同会话中相同类型和原文生成稳定占位符，以保留上游提示词缓存前缀。

## 配置 Presidio

宿主需支持插件 API 1.1，并有 Node.js 18 或更新版本。运行 Presidio Analyzer 容器时，将端口绑定到环回。生产环境可将下例的镜像标签替换成固定的发行版本。

```sh
docker run --rm -p 127.0.0.1:5002:3000 ghcr.io/data-privacy-stack/presidio-analyzer:latest
```

从已检出的官方 market 仓库根目录安装，并将 `example-provider` 替换为实际供应商 ID。

```sh
codex-mixin --no-tui plugin install ./examples/presidio-privacy --grant privacy.detect@1 --json
codex-mixin --no-tui plugin config set --id presidio-privacy \
  --values-json '{"providers_include":["example-provider"]}' --json
```

`providers_include` 默认为空。`analyzer_url` 默认 `http://127.0.0.1:5002`，允许数值环回地址。接口固定为 `POST /analyze` 并拒绝重定向。`language` 默认为 `en`，实际可用语言由本地模型决定。`min_score` 默认为 0.5，可设为 0–1。分析器失败或返回无效检测位置时，网关拦截请求并返回通用 403 错误消息。受保护的主路由只会回退到满足相同检测器要求的供应商。

在 `plugin status --json` 中检查 `activation_stage`。插件启用但供应商列表为空时会显示 `needs_configuration`，此时没有受保护的路由。配置供应商后显示 `active`。这项状态只描述配置，分析器是否能正常处理文本由实际请求验证。

## 检测契约

API 1.1 Node 插件声明并获批 `privacy.detect@1`，清单使用 `permissions.read_body: true`，密钥读取和修改请求体权限均关闭。插件声明 `providers_include` 字符串列表选项。宿主调用 `privacy.detect`，输入为 `{provider_id,texts:[string]}`。文本从请求及适用的原始回放投影提取，重复文本合并。模型和工具 ID、结构字段及加密内容不交给检测器。

返回 `{detections:[{index,start,end,label}]}`。索引按 `texts` 从零开始，偏移采用 UTF-8 字节且结束点不包含在范围内。标签为 1–16 个大写 ASCII 字母、数字或下划线。宿主验证偏移边界并合并模型内部的重叠范围。Presidio 使用 Unicode 码点偏移，插件在回传前负责转换。

每次识别最多 128 个不同字符串、共 512 KiB 文本，所有检测器合计最多 512 个检测结果。识别阶段限时 20 秒。该接口检测文本，模型识别效果取决于本地权重、配置和阈值。

与 Magpie 一样，用户准备模型运行环境，宿主处理检测范围和占位符。Mixin 通过协商后的 Node sidecar 连接本地 Analyzer。 [Presidio 安装说明](https://microsoft.github.io/presidio/installation/) · [Magpie 插件运行时](https://github.com/yetone/magpie/blob/65dc718/docs/subsystems/plugin-runtime.md)
