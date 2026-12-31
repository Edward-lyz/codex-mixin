# 客户端工具发现与联网搜索

名字很像，执行者不同。Codex 的 `tool_search` 搜已有的本地/MCP 工具，由客户端执行；`web_search` 要从网页取得资料，由支持联网的上游或另行配置的搜索服务执行。一个开关或一次探测不能证明另一项能力。

## 当前行为

| 场景 | Mixin 做什么 |
| --- | --- |
| Codex 读取模型目录 | `supports_search_tool` 表示客户端可开启工具发现。对已确认支持普通函数且缺少原生工具搜索的非官方 Chat、Messages 和 Responses 路由，网关通过普通函数转交客户端搜索。`/v1/models` 中的 `supports_tool_search` 仍保留上游原始声明。读取目录不会发起推理，未知能力也不会触发桥接声明。 |
| 本轮发现并调用 MCP 工具 | 模型请求搜索 → Mixin 还原客户端调用 → 客户端列出匹配工具 → 模型请求调用 → 客户端执行并返回结果。调用 ID、命名空间和当前参数定义一起保留。显式给出延迟目录时，只激活匹配到的当前工具，不激活同组其他工具。直接可见的 MCP 工具不代表完整目录；客户端可以同时保留固定工具，再按本轮搜索结果提供其他工具。目录撤销后，保留的工具输出只是历史。 |
| 原生 Responses 与增量续接 | 官方或能力未知的原生链路保持原样。本地桥无法从不透明的 `previous_response_id` 推出一次客户端搜索；没有对应调用的增量搜索结果须连同匹配的历史重发，网关不会为此再试一次模型。 |
| 联网搜索 | 有网络搜索能力的上游仍可处理自己的搜索；没有原生能力时，Mixin **没有**代搜服务。本 PR 不选择第二个供应商、不把会话交给插件，更不会把普通文本当作搜索结果。启动、热重载与刷新目录均不因为这两项功能向上游发起推理。 |

以上闭环由本机协议客户端和模拟 MCP 服务验证，不等于每个 Codex 桌面版本、每种协议、每个供应商均已实测。旧 Lite 格式仅使用本轮明确的开发者工具声明；不像 Magpie 那样，在本轮未开放发现时仍恢复其他回合的工具。也未实现按厂商猜测支持、遇错自动付费重试或保证跨回合缓存前缀不变。

## 长会话只剩联网搜索时

Codex 0.180.0-alpha.5.1 的 Responses Lite 可以只在窗口开头声明一次本地工具。后续回合通过开发者 `additional_tools` 更新命名空间、函数和参数，用有类型的 `tools.removed_definition` 标记撤回或改为延迟加载的工具。[客户端窗口协议实现](https://github.com/openai/codex/blob/60f833706f78dd3b923817d27484e6c6b1d79684/codex-rs/core/src/context/world_state/top_level_tools.rs#L239-L426)

对需要本地协议转换的请求，Mixin 从已识别的完整窗口读取当前目录，保留同一命名空间里没有变动的函数；显式顶层 `tools`（包括空列表）优先。切换到备用模型时，以实际接手模型的协议决定工具放在顶层还是保留在输入中。用共享凭据在新连接上续聊时，历史消息和工具结果可以恢复；工具目录由新请求声明。如果旧轮次用过 Lite 工具而新连接遗漏当前目录，网关要求重发。新连接成功声明后，可在同一 WebSocket 上沿用和更新该目录。

如果自定义原生 Responses 上游只支持顶层 `tools`，在 Codex 中选择 **Mixin 托管的带供应商后缀的模型**，并确认其在网关 `/v1/codex-model-catalog` 里的 `use_responses_lite` 是 `false`。这种模式由客户端直接提供顶层工具，在普通轮次及压缩后均可用；官方和能力未知的原生 Responses 路由仍按原协议透传。

## 用命名路由时如何判断

在 Codex 目录中看 `auto/<路由名>` 的 `supports_search_tool`。命名故障转移会检查主模型和每个备用模型，按时段切换会检查默认模型和所有时段。全部成员都已明确支持原生工具发现或可用现有网关桥接时，Codex 就可以按需加载工具。成员能力未知、成员已移出当前目录或使用多模型编排时，目录保持关闭。路由名称中写入 `gemini` 不会开启这项能力。

升级后首次启动网关时，Mixin 会按当前启用的模型重新核对托管目录里的路由。即使静态模型列表没有变化，旧目录里误开或误关的工具发现也会自动更正，无需重新接入 Codex。

## 设计依据

- [Codex 注册 MCP 工具](https://github.com/openai/codex/blob/bd7e23d85fa559dd5f9d0017dd03bc2a5f639d1b/codex-rs/core/src/tools/spec_plan.rs#L201-L220)、[直出与延迟 MCP 工具并存](https://github.com/openai/codex/blob/bd7e23d85fa559dd5f9d0017dd03bc2a5f639d1b/codex-rs/core/src/tools/spec_plan.rs#L358-L391)、[工具搜索开关与工具策略](https://github.com/openai/codex/blob/bd7e23d85fa559dd5f9d0017dd03bc2a5f639d1b/codex-rs/core/src/tools/spec_plan.rs#L1109-L1115)：网关能接受请求还不够，客户端必须在其策略允许时从模型目录看到这项能力。
- [Magpie 如何把发现转成普通函数并恢复调用](https://github.com/yetone/magpie/blob/3726139f003a9de91885ab817cada94d6d54379a/internal/gateway/toolsearch.go#L11-L70)、[命名空间和已发现工具的回归](https://github.com/yetone/magpie/blob/3726139f003a9de91885ab817cada94d6d54379a/internal/gateway/lite_found_tools_test.go#L96-L181)、[整数参数回归](https://github.com/yetone/magpie/blob/3726139f003a9de91885ab817cada94d6d54379a/internal/gateway/toolsearch_integral_test.go#L84-L145)。参考的是执行边界与测试，不照搬其特定上游规则。
- [Magpie 的真实联网搜索调度](https://github.com/yetone/magpie/blob/3726139f003a9de91885ab817cada94d6d54379a/internal/gateway/search.go#L913-L984)、[指定后备搜索者的回归](https://github.com/yetone/magpie/blob/3726139f003a9de91885ab817cada94d6d54379a/internal/gateway/search_then_test.go#L11-L52)：它有搜索插件开关、模型或搜索 API，以及无搜索结果/无法服务的分支。Mixin 的[能力探测](../src/infra/web_search/probe.rs)只生成能力证据；[插件能力表](../src/core/plugin/manifest.rs)没有「查询 → 搜索结果与来源」契约。通用模型故障转移可能传递整段对话，不能充当代搜。

## 如果新增代搜（设计，不是已有功能）

单独定义默认关闭的查询接口，由用户显式选定搜索服务、凭证权限和费用上限。在真实用户请求产生联网搜索调用后，仅向该服务发送查询词，不给它对话历史、原模型凭证或工作区。对每次搜索限定次数和超时；分别处理有来源的结果、成功但无匹配、服务失败，保留原模型作答，不伪造引用。验收用两个本机服务计数：未启用、没有真实调用、启动与刷新均零外发；启用后只收到一次查询，失败不伪装成成功。
