# RFC 0001: Codex Mixin 插件平台长期架构与兼容性契约

- **状态**: Draft
- **基线提交**: `6e478ba`（`main`）
- **适用范围**: `codex-mixin` 插件平台 L0–L5 全栈（`core/plugin`、`infra/plugin_host`、`infra/clients/frameworks`、`runtime/plugin_pipeline`、`runtime/upstream`、`runtime/gateway`、`app/native_plugins`、`cli/commands/native_plugin`、`panel`、`desktop`）
- **目标读者**: 宿主维护者、官方与第三方插件作者、CLI/GUI 消费方
- **兼容承诺周期（提案）**: API 1.0 正式承诺起至少 **36 个月**；若未来发布 API 2，至少提供 **12 个月** 双 Major 并行期（二者取较晚者）

---

## 1. 动机与核心目标

`codex-mixin` 已在 L0–L5 落地了一套可用的原生插件机制，覆盖 `declarative`（纯 Rust 零子进程热路径）与 `node_stdio`（隔离 NDJSON JSON-RPC 2.0 池）两种运行时，并支撑了 Provider 接入、Agent 配置注入、声明式脱敏/流过滤、被动观测与主动探测。

但随着外部插件生态增长，当前实现暴露出四类会直接破坏长期兼容性的结构隐患：

1. **缺少显式版本与能力协商**：目前仅校验 `manifest.schema_version == 1`，普通未知字段会被 Serde 静默忽略，而新增闭合枚举值会直接导致旧宿主解析失败。
2. **契约声明与真实执行面不对称**：`fast_path_http = false`、`supports_auth_login`、`HookStage::{BeforeRequest, OnStreamEvent}`、`permissions.{net_hosts, read_body, mutate_body, fs_data}`、`UiSlot::{ProviderBadge, DashboardCard}` 已进入 Manifest Schema，但尚未在所有执行面闭环；Anthropic 直连 `/v1/messages` 路径整体绕过了 `PluginPipeline`。
3. **宿主中存在插件 ID 特判**：`workbuddy-proxy` 的 `browser_login` / `auth.refresh`、`model-fingerprint` 的 SHA-256 原生观测快路径以及 `action_id == "refresh_models"` 副作用直接硬编码在宿主层。
4. **边界未冻结**：缺少“哪些内部结构永不暴露”的红线，以及可预测的错误码、重试基线、撤销/修订与权限模型。

本 RFC 的目标是在 **API Major 1（`1.0 legacy` + `1.1+ negotiated`）** 框架内，确立一份可支撑未来 2–3 年平滑演进的稳定契约，避免推倒重来。

---

## 2. 现状兼容基线（API 1.0 Legacy）

在任何新能力落地前，先将当前已发布且可工作的行为锁定为 **API 1.0 Legacy 基线**，由新宿主的兼容适配层持续承接。

### 2.1 现有能力与代码真源

| 层级 | 模块落点 | API 1.0 已生效能力 | 必须保留的历史兼容行为 |
|---|---|---|---|
| **L0 `core`** | `src/core/plugin/{manifest,contract,redaction}.rs` | `PluginManifest` v1、6 种 `PluginKind`、2 种 `PluginRuntimeKind`、声明式脱敏（HMAC-SHA256 + 64B `StreamRestoreFsm`）/`param_overrides`/`stream_filter`/`health_observer`、RPC DTO、7 种 `UiBlock` | 协议字段别名（`chat_completions`/`responses`/`anthropic`/`gemini`）；非空 `version` 字符串；`rule_<id>`/`reversible`/`custom_patterns`/`providers_include`/`providers_exclude` 等隐式设置键名 |
| **L1 `infra`** | `src/infra/plugin_host/{sidecar,store,declarative,market}.rs`、`src/infra/clients/frameworks/plugin_agent.rs` | 独立代码目录与 `MIXIN_PLUGIN_DATA_DIR`（owner-only）；按插件 ID 隔离的 AES-256-GCM 加密 Secrets；Node.js 18+ 多路复用 NDJSON Sidecar 池（15s 空闲门槛 + 10s 回收）；市场 SHA-256 校验安装；`frameworks::engine` 事务化 Agent 补丁与 `{{api_key}}` 延迟物化 | `node_stdio` 首帧无握手，直接接收 `{plugin_id, settings, secrets, payload}`；Agent 同时接受旧单文件字段（`config_format`+`relative_config_path`+`managed_fields`）与新 `files` 数组 |
| **L2 `runtime`** | `src/runtime/plugin_pipeline/{mod,stream,telemetry,health}.rs`、`src/runtime/{upstream,gateway}/` | `provider.prepare_request`（fast-path + 内存 TTL 缓存 + 401 `force_refresh`）；共享 Provider 路径的声明式 `before_request`/`wrap_response_stream`；异步 `TelemetryHub`（256 槽）-> `observer.on_turn_finished` -> `HealthStore` -> Failover 降权；1s `generation` 热重载 | `body_patch` 顶层字段覆盖语义；会话亲和头同会话稳定、独立调用隔离语义 |
| **L3 `app`** | `src/app/native_plugins/{mod,probe,workbuddy_login}.rs` | 市场搜索/安装/启停/卸载/配置；`provider.list_models`/`fetch_quota`；预算受控 `probe.plan`/`probe.analyze`（最多 5 挑战、单挑战上限 4096 tokens）；`ui.render`/`action.run`；`agent.render_patches` | `provider.list_models` 同时接受裸数组与 `{models}`；`provider.fetch_quota` 同时接受裸数组与 `{windows}`；`agent.render_patches` 不传真实网关 API Key |
| **L4 `cli`** | `src/cli/commands/native_plugin.rs`、`connect/agents.rs`、`status/quota.rs` | `plugin` 下 13 个直接子命令 / 14 个可执行叶子（含 `config get\|set`、`@env:VAR`）及 `plugin native` 兼容别名；全部支持 `--json`；Provider/Agent 自动融入主命令 | 既有 JSON stdout 字段与退出码语义 |
| **L5 `panel/desktop`** | `panel/{api,actions}.rs`、`panel/assets/app.js`、`desktop/src/pages/plugins/native.rs` | 插件市场/详情、Schema 自动表单、7 种 `UiBlock` 渲染、`UiActionSpec` 按钮与目标模型选择；Desktop 挂 `plugin_detail` + `quota_wall`，Web Panel 挂 `plugin_detail` | 旧消费方持续收到 7 种基础 `UiBlock` 或宿主降级视图 |

### 2.2 当前数据面覆盖矩阵（已知缺口登记）

| 请求路径 | `provider.prepare_request` | 声明式 `before_request`（改写/脱敏） | 声明式流过滤 / 脱敏还原 | 被动 `TurnTelemetry` & `HealthStore` |
|---|---|---|---|---|
| 共享 Provider 路径（`gateway/provider.rs`） | 已接入 | 已接入 | 已接入 | 已接入 |
| Anthropic `/v1/messages` 兼容/直连路径（`server/messages_http.rs`） | 已接入（经 `UpstreamAccess`） | **未接入**（API 1.1 补齐） | **未接入**（API 1.1 补齐） | **未接入**（API 1.1 补齐） |
| 官方直通路径（`gateway/executor.rs`） | 不适用 | 未接入 | 未接入 | 未接入 |
| 主动 Probe（`app/native_plugins/probe.rs`） | 独立实现（待统一校验） | 不适用 | 不适用（非流式） | 经 `probe.analyze` 写入 |

---

## 3. 版本演进、能力协商与兼容性规则

### 3.1 四条独立版本轴

| 版本轴 | 作用 | 演进规则 |
|---|---|---|
| **包版本 `version`** | 标识插件发布物 | API 1.0 保留非空字符串；`schema_version >= 2` 要求 SemVer。仅用于升级与展示，不用于能力判定 |
| **清单版本 `schema_version`** | 控制 Manifest 解析器 | `1` 固定为 API 1.0 Legacy 解析器；**引入 `2` 承载 API 1.1+**。现有旧宿主会因 `schema_version != 1` 在安装阶段直接拒绝 `schema_version = 2`，天然避免“忽略关键新字段后误启用” |
| **插件 API `plugin_api`** | 协议语义与方法集版本 | 形状为 `{ major, min_minor, max_minor }`。无该字段的 `schema_version = 1` 包按 `1.0 legacy` 运行；`schema_version = 2` 必须显式声明 |
| **能力语义版本 `cap@N`** | 单项能力的独立契约版本 | 如 `provider.http@1`、`auth.browser@1`、`ui.view@1`。新能力可独立于 `major` 加性引入，无需每次破坏全局协议 |

> CLI `protocol_version`、市场索引 `schema_version` 与 UI `supported_blocks` 各自独立演进，不与 `plugin_api` 强绑定。

### 3.2 宿主 × 插件兼容矩阵

| 宿主 \ 插件包 | `schema_version = 1`（API 1.0） | `schema_version = 2`（API 1.1+） | 未支持的 `major` / `runtime` |
|---|---|---|---|
| **旧宿主（当前已发布）** | 保持既有全部行为 | 安装阶段直接拒绝（保留既有同 ID 安装） | 安装阶段拒绝 |
| **新宿主（支持 1.0 + 1.1）** | 走 `API 1.0 legacy` 适配器：首帧直接发旧业务方法，无握手探测 | 先执行 `plugin.handshake` 选最高共同 minor；`requires` 缺失或未获授权时拒绝激活并返回结构化原因；`optional` 仅在双方确认后调用 | 停在兼容检查阶段；升级失败保留旧发布物与配置 |

### 3.3 同一 Major 内的兼容性不变量

在 API Major 1 生命周期内，宿主**承诺不破坏**：
- 已发布的方法名、字段类型、缺省值、计量单位、`null` 与字段省略的区分；
- 已发布的匹配与合并顺序（例如 `param_overrides` 先于 `redaction_rules`、`body_patch` 顶层覆盖语义）；
- 已发布的可观察副作用与错误类别。

以下变更**必须经能力门控（Capability Gating）**，不得直接修改默认行为：
- 新增必填字段或收紧已有输入范围；
- 新增闭合枚举/标签分支（例如第 8 种 `UiBlock` 仅发送给声明支持该 block 的消费方）；
- 引入新副作用或扩大插件可读取的数据面范围。

**安全修正例外**：用于阻断越权、未批准数据暴露或无限资源增长的收紧措施可在 Minor/Patch 落地，但必须在变更说明中列出影响范围、错误码与迁移路径。

### 3.4 握手与授权模型（协商一次，校验每次）

```mermaid
sequenceDiagram
    participant Host as PluginHost (L1/L2)
    participant Plugin as NodeStdio Plugin (schema_version=2)

    Note over Host,Plugin: 仅 schema_version >= 2 触发；schema_version=1 跳过握手直达旧业务方法
    Host->>Plugin: plugin.handshake({ api, offered, grants, limits })
    Note right of Host: 不传任何 Secrets，不触发副作用
    Plugin-->>Host: { api, accepted }
    alt accepted 未覆盖 requires 或协议错误/超时
        Host-->>Host: 拒绝激活 (unsupported_version / missing_capability / permission_denied / runtime_unavailable)
        Note right of Host: 禁止隐式降级到 API 1.0 legacy
    else 握手通过
        Note over Host: 绑定 (install_revision, grant_revision)
        Host->>Plugin: 业务 RPC ({ call_id, input, settings, credentials? })
        Plugin-->>Host: 业务 Result
        Note over Host: 写入副作用前再次校验 revision 未变更
    end
```

---

## 4. 冻结不暴露的内部边界（Non-Goals / Red Lines）

为防止插件耦合到 `codex-mixin` 内部实现，以下四类边界**永久冻结为私有实现**，禁止以任何形式进入插件契约：

1. **Rust 内部类型与磁盘布局**：Rust `pub` API、模块路径、`ProviderRuntime`、`ProviderAdapter`、`WirePolicy` 内部结构、`RequestPlan`、`AppState`、`MapperState` 流式状态机、`generation` 轮询文件、磁盘 `TelemetryStore` 原始结构、加密密钥文件与 Agent journal 物理格式。
2. **数据面与传输所有权**：端点解析、HTTP/2、TLS、ECH 建连、协议转换、SSE/WS 编解码、会话标识生成算法、计费账本、路由决策与重试状态机属于宿主。原始请求头、网关客户端密钥、完整对话正文、脱敏映射表及未经批准的工具参数**不得**进入通用插件上下文。
3. **非受控系统能力**：任意文件系统路径读写、通用 Shell/子进程启动、宿主主配置直写、全局文件锁、任意 URL 浏览器打开、Web/Desktop 任意 HTML/JS 代码注入，均列为永久 Non-Goal。
4. **内部时序与调优参数**：1s 热重载轮询间隔、15s Sidecar 空闲回收阈值、内存缓存命中率、256 槽观测队列容量与内部健康评分权重不进入 ABI；插件必须随时能从持久化状态重建进程内状态。

---

## 5. L0–L5 稳定能力面与演进分层

```mermaid
flowchart LR
    subgraph L0["L0 core (纯契约)"]
        C0["Manifest v1/v2 · 能力目录 · 声明式规则原语 · RPC DTO"]
    end
    subgraph L1["L1 infra (宿主隔离)"]
        C1["安装/签名校验 · 加密Secrets · Sidecar传输 · frameworks::engine"]
    end
    subgraph L2["L2 runtime (在线数据面)"]
        C2["prepare_request · 声明式管线 · HealthStore联动 · 统一出站校验"]
    end
    subgraph L3["L3 app (管理用例)"]
        C3["sync/quota · probe · ui/action · 通用auth.browser · agent编排"]
    end
    subgraph L4["L4 cli (稳定JSON契约)"]
        C4["interface能力公告 · plugin子命令 · provider/agent/quota融合"]
    end
    subgraph L5["L5 panel/desktop (语义UI)"]
        C5["Schema表单 · UiView渲染 · Slot挂载 · 危险动作确认"]
    end
    L5 --> L4 --> L3 --> L2 --> L1 --> L0
```

| 层级 | API 1.0（兼容基线） | API 1.1+（加性演进，不破兼容） | API 2 / 远期（需独立立项） |
|---|---|---|---|
| **L0 `core`** | Manifest v1、6 种 `kinds`、现有声明式规则、RPC DTO | Manifest v2（`plugin_api` / `requires` / `optional`）；显式规则-设置绑定；`provider.wire_policy@1`（通用 WirePolicy 字段与模型级协议分流）；通用 `auth.browser@1` / `auth.refresh@1` 声明；稳定错误目录 | 改变现有字段含义、规则组合顺序或 Wire Envelope 时另开 Major |
| **L1 `infra`** | 本地/市场安装、可信 Node NDJSON、自有数据与 Secrets 命名空间、`frameworks::engine` | 安装前兼容校验；`install_revision` / `grant_revision`；按方法作用域注入凭证；`host.kv.compare_exchange`（按需）；传输层与宿主服务执行器解耦 | 经验证的受限沙箱 Runtime（如 Wasm / 受限 Isolate），与可信 Node 明确分级 |
| **L2 `runtime`** | Fast-path Provider HTTP；共享路径声明式改写/脱敏/流过滤；`observer.on_turn_finished` -> `HealthStore` | 统一 Provider 与 Probe 的出站 URL/受保护头校验；401 重试固定基于同一原始请求快照；补齐 `/v1/messages` 直连路径的策略挂点；健康反馈改为宿主绑定目标与时间戳的 `health_suggestion` | `node_stdio` 同步 `before_request` / 逐 SSE 事件 Hook；`fast_path_http = false` 自定义流传输；Context Engine / 自定义路由打分扩展 |
| **L3 `app`** | 生命周期管理、`list_models`/`fetch_quota`、`probe.plan`/`analyze`、`ui.render`/`action.run`、`agent.render_patches` | 泛化 `auth.browser@1` 登录与 `auth.refresh@1` 轮换（消除 WorkBuddy 特判）；显式 Action 副作用绑定（消除 `refresh_models` 字符串特判）；清晰的分阶段提交结果；`doctor` 插件诊断项 | 插件周期性后台调度器（需先定义状态版本、取消、授权与唤醒语义） |
| **L4 `cli`** | 13 子命令 / 14 叶子（`--json`）与主命令融合 | `interface --json` 公布宿主支持的 `manifest_schemas`/`plugin_apis`/`runtimes`；`plugin status --json` 输出每插件有效能力、缺失原因与提交阶段；新增 `plugin validate` / `plugin update` / `plugin logs` | CLI `protocol_version` 独立演进 |
| **L5 `panel/desktop`** | Schema 表单、7 种基础 `UiBlock`、`plugin_detail`（双端）、`quota_wall`（Desktop） | 逐消费方挂载 `provider_badge` 与 `dashboard_card`；`ui.render` 传入 `supported_blocks`；统一落实 `dangerous` 确认与 Action 输入参数 Schema | 永久禁止插件前端代码注入；复杂交互均通过语义化 Block + Action Schema 演进 |

---

## 6. 消除历史特判的通用抽象方案

### 6.1 消除 `workbuddy-proxy` 特判 -> 通用 `auth.browser@1` + `auth.refresh@1`

当前 `src/app/native_plugins/workbuddy_login.rs` 与 `src/infra/plugin_host/sidecar.rs` 按 `plugin.manifest.id == "workbuddy-proxy"` 硬编码了浏览器授权、域名校验与 60s 提前刷新。API 1.1 将其收敛为两条通用能力：

```mermaid
stateDiagram-v2
    [*] --> Unauthenticated
    Unauthenticated --> Authorizing : auth.begin (校验 permissions.auth_origins)
    Authorizing --> Active : auth.complete (expected_revision CAS 写入)
    Active --> Refreshing : 临近过期或上游 401 (跨进程合并刷新)
    Refreshing --> Active : auth.refresh CAS 提交成功或复用新 revision
    Refreshing --> Expired : 刷新失败
    Expired --> Authorizing : 用户重新触发登录 Action
```

- **Manifest 声明**：在 `permissions.auth_origins` 中声明允许的登录域名白名单，在 `ui.actions` 中通过显式 `binding: { kind: "auth_browser", purpose, post_sync_models: true }` 绑定登录行为，不再通过 `action_id == "browser_login"` 或 `"refresh_models"` 猜测语义。
- **凭据安全**：`auth.complete` 与 `auth.refresh` 返回 `{ credential_update: { key, value, expires_at_ms, expected_revision } }`，由宿主校验作用域后加密落盘；凭据明文**绝不**进入 CLI JSON、日志或 UI。
- **提交语义**：登录成功与 `sync_provider_plugin` 拆分为两个明确阶段，模型同步失败时返回“已登录，模型同步待重试”，不回滚已提交凭据。
- **兼容过渡**：旧版 `workbuddy-proxy`（`schema_version = 1`）经兼容适配层映射到同一流程，市场包升级至 `schema_version = 2` 后移除硬编码分支。

### 6.2 消除 `model-fingerprint` 特判 -> 通用异步观测 + 可选声明式聚合原语

当前 `src/runtime/plugin_pipeline/telemetry.rs` 通过校验 `index.mjs` SHA-256 为官方 `model-fingerprint` 开了原生 Rust 快路径，以避免每次 turn 拉起 Node.js 进程。长期演进分两步：
1. **默认路径**：所有脚本 observer 统一走受限异步 `TelemetryHub` + `observer.on_turn_finished`，并提供队列丢弃计数诊断，隔离慢插件。
2. **可选优化（API 1.x 加性能力）**：若低开销被动统计需求普遍存在，发布面向所有插件的声明式聚合原语（如 `declarative.telemetry_rules`：按目标计数、EWMA、阈值、TTL 与自定义模型家族词表），由宿主原生执行，彻底消除按插件 ID/SHA-256 的特判。

---

## 7. Host Services（反向 RPC）的最小边界

**核心原则：API 1.1 首期保持单向 RPC（Host -> Plugin）。** 浏览器登录与 Token 轮换均通过类型化返回值（`authorization_url` / `credential_update`）由宿主代办完成，不要求开放通用反调权限。

当确有跨进程持久化或受控网络需求时，按以下严格顺序独立开放反向能力（每项均为单独的 `cap@1`）：

| 能力 | 定位 | 严格安全与一致性边界 |
|---|---|---|
| `host.kv.get` / `host.kv.compare_exchange` | **首个可开放的反调原语** | 仅限本插件命名空间；返回 opaque `revision`；限制单键/单值/总条数/总字节配额；`expected_revision: null` 表示仅不存在时创建；携带 `operation_id` 保证幂等；冲突返回当前 `revision`，不暴露全局锁或事务句柄 |
| `host.secrets.status` | 凭据存在性探测 | 仅返回 `{ exists, revision, expires_at_ms? }`，不返回明文；**通用明文 `get/list` 与任意 `put/delete` 不进入 API 1.x** |
| `host.http.fetch` | 受控出站代理（按需） | 仅允许已授权的 `upstream_origins` 与 HTTP method；默认禁止重定向、禁止继承系统隐式凭据；宿主强制校验实际连接地址、响应大小、超时与预算，并统一托管 ECH/代理 |
| `host.notify` | 桌面通知（暂缓） | 需先定义通知权限、展示目标、用户开关与频控后再立项 |

**双向通道架构约束**：开启双向 RPC 时，`sidecar.rs` 需先按消息形态区分 Request/Response 再按方向匹配 `id`；反调必须绑定当前在途的 `call_id`（拒绝握手期反调与重入嵌套调用）；**`infra/plugin_host` 只负责传输与调度，具体能力执行器由拥有语义的上层（`runtime`/`app`）注入**，严格维持 `scripts/check_arch.sh` 的下三角依赖矩阵。

---

## 8. Schema 与 RPC 签名草案（API 1.1）

### 8.1 Manifest v2 最小示例

```json
{
  "schema_version": 2,
  "id": "example-provider",
  "name": "Example Provider",
  "version": "1.4.0",
  "description": "A provider using Mixin-managed HTTP and browser sign-in.",
  "kinds": ["provider"],
  "runtime": { "kind": "node_stdio", "entry": "index.mjs" },
  "plugin_api": { "major": 1, "min_minor": 1, "max_minor": 1 },
  "requires": ["provider.http@1"],
  "optional": ["auth.browser@1", "auth.refresh@1", "ui.view@1"],
  "capabilities": {
    "provider": {
      "provider_id": "example-provider",
      "display_name": "Example Provider",
      "protocol": "openai_chat",
      "base_url": "https://api.example.com",
      "api_path": "/v1/chat/completions",
      "session_affinity_header": "X-Conversation-ID",
      "request_id_headers": ["X-Request-ID"]
    }
  },
  "permissions": {
    "upstream_origins": ["https://api.example.com"],
    "auth_origins": ["https://auth.example.com"]
  },
  "ui": {
    "slots": ["plugin_detail", "quota_wall"],
    "actions": [
      {
        "id": "browser_login",
        "label": "Sign in in browser",
        "primary": true,
        "binding": { "kind": "auth_browser", "purpose": "account", "post_sync_models": true }
      }
    ]
  }
}
```

### 8.2 握手与统一信封（API 1.1）

- **握手**（`Host -> Plugin`，进程启动后首个调用）：
  ```json
  // Request
  {
    "api": { "major": 1, "minor": 1 },
    "offered": ["provider.http@1", "auth.browser@1", "auth.refresh@1", "ui.view@1"],
    "grants": { "upstream_origins": ["https://api.example.com"], "auth_origins": ["https://auth.example.com"] },
    "limits": { "max_frame_bytes": 4194304, "max_in_flight": 16 }
  }
  // Response
  {
    "api": { "major": 1, "minor": 1 },
    "accepted": ["provider.http@1", "auth.browser@1", "auth.refresh@1", "ui.view@1"]
  }
  ```
- **业务请求信封**：API 1.1 改为 `{ call_id, input, settings, credentials? }`，不再在所有 RPC 中广播整份 `secrets`，仅按方法作用域传入必要凭据。
- **结构化错误**：保留标准 JSON-RPC 错误码，业务错误在 `error.data` 提供 `{ code, retryable, committed?, stage? }`，不再丢失错误码。

### 8.3 核心方法签名（API 1.1）

> 以下签名仅适用于 `schema_version = 2` 且经 `plugin.handshake` 协商至 `plugin_api >= 1.1` 的执行路径；`schema_version = 1` 继续由 `API 1.0 legacy` 适配器按既有形状承接，不破坏存量插件。

| 方向与方法 | 输入（`input`） | 输出（`result`） | 关键契约约束 |
|---|---|---|---|
| Host → `provider.prepare_request` | `{ provider_id, model_id, default_url, reason: "request" \| "auth_rejected" }` | `{ url?, headers, body_patch?, cache_ttl_secs? }` | 统一出站 URL/受保护头校验；401 重试始终从原始请求快照重放 |
| Host → `provider.list_models` | `{ provider_id }` | `{ models: PluginModelEntry[] }` | API 1.1 规范化为对象包装；API 1.0 兼容裸数组 |
| Host → `provider.fetch_quota` | `{ provider_id }` | `{ windows: QuotaWindowRow[] }` | API 1.1 规范化为对象包装；API 1.0 兼容裸数组 |
| Host → `observer.on_turn_finished` | `{ event_id, target, outcome, timings, usage }` | `{ health_suggestion?: { status, confidence, ttl_secs, signals } }` | 尽力交付；宿主覆盖绑定 `plugin_id`/`target`/`updated_at_ms` 并限制 TTL 上限 |
| Host → `probe.plan` / `probe.analyze` | `plan({ target, budget })` / `analyze({ target, observations, scoped_health? })` | `{ challenges }` / `{ summary, health_suggestion? }` | 复用统一出站校验；声明配额扣减与取消计费规则 |
| Host → `ui.render` / `action.run` | `render({ slot, target?, supported_blocks })` / `run({ action_id, input, target?, operation_id })` | `UiView` / `{ ok, message, data?, view? }` | 未激活 slot 与未声明 action 一律拒绝；UI Block 仅限 `supported_blocks` 子集 |
| Host → `agent.render_patches` | `{ agent_id, base_url, base_url_v1, provider, client_auth, models }` | `{ files, launch_env, default_model? }` | 仅返回受控路径与 `{{api_key}}` 占位符，由 `frameworks::engine` 校验、物化并记录 journal |
| Host → `auth.begin` / `complete` / `refresh` | `begin({ action_id, purpose })` / `complete({ state })` / `refresh({ purpose, credential_revision, reason })` | `{ authorization_url, state, expires_at_ms }` / `{ credential_update }` | URL 必须命中 `auth_origins`；写回使用 `expected_revision` CAS |
| Plugin → `host.kv.get` / `compare_exchange` | `get({ call_id, key })` / `compare_exchange({ call_id, key, expected_revision, value, operation_id })` | `{ found, value?, revision? }` / `{ revision }` 或 `conflict` | 仅按需启用；禁止握手期与重入调用 |

---

## 9. 分阶段落地与验收门禁

1. **Phase 1：锁定 API 1.0 基线（无破坏性改动）**
   - 建立覆盖 `hello-mixin`、Provider、声明式脱敏/流过滤、Probe、Agent 补丁与 UI 渲染的回归测试套件（Legacy Fixtures）。
   - 在 `interface --json` 与 `plugin status --json` 补齐版本与能力诊断字段。
   - 修复 L2 内部一致性：统一 Provider 与 Probe 出站校验、401 重试基于原始请求快照、补齐 `/v1/messages` 路径的 `PluginPipeline` 挂点。
2. **Phase 2：交付 Manifest v2 与 API 1.1 协商引擎**
   - 落地 `schema_version = 2` 解析、`plugin.handshake`、`install_revision`/`grant_revision` 校验、结构化 `error.data` 与 `health_suggestion` 宿主绑定。
   - 验收门禁：旧宿主拒绝 `schema_version = 2` 且保留旧包；新宿主运行 `schema_version = 1` 首帧不变；未知 `requires` 拒绝激活；`optional` 正确降级；强制脱敏路径无法履行时明确失败。
3. **Phase 3：去特判化与市场包迁移**
   - 落地通用 `auth.browser@1` + `auth.refresh@1` 与显式 Action 绑定，将 `workbuddy-proxy` 迁移至 `schema_version = 2`。
   - 评估 `model-fingerprint` 走通用异步观测或声明式聚合原语的资源开销，完成旧账本平滑迁移后清理 SHA-256 特判。
   - 按实际插件需求逐项启用 `provider_badge`/`dashboard_card` 与 `host.kv.*`。
