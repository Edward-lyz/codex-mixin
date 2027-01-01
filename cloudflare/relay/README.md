# Codex Mixin Relay

[MIT](LICENSE) · [Worker 源码](src/index.js) · [部署配置](cloudflare.config.ts) · [线上版本](https://mixin.edwardlyz.top/_mixin/version)

这个目录是可独立部署的 Cloudflare Workers 中继，采用 MIT 许可。仓库其余部分沿用各自的许可。服务只负责连接两端的 WebSocket。分享端和接收端都主动发起出站连接，无需开放公网端口。

**v2 是不兼容升级。请先发布支持 v2 的网关，再部署此 Worker，并让分享端和接收端都升级。** 旧版 `/_mixin/{host,client,accept}/…` 请求直接收到 HTTP 426 和 `X-Relay-Min-Protocol: 2`，不会访问 Durable Object（DO）。继续使用原来的 `Relay` 类、`ROOMS` 绑定和路由，无需迁移 DO 命名空间。

## 谁能看到什么

| 参与方 | 可见信息 |
| --- | --- |
| Cloudflare | IP、连接时间和流量大小、每次分享的公开证书指纹、连接代次和槽号、公开证书及加密流量。连接元数据可以关联同一次分享。 |
| 分享者 | 自己的设备授权、请求和模型响应。其本地网关的日志、上下文与插件设置照常生效。 |
| 上游服务商 | 执行所选模型需要的请求。 |
| 接收者 | 授权允许的模型、用量、请求及响应。上游账号凭据保留在分享者设备上。 |

**私下发送完整短链。** 持有未兑换短链的人可以先行兑换。接收者须信任分享者及其上游。中继可以阻断连接，无法替代客户端对分享者身份的校验。切换到 HTTP 直连时不再有这层端到端保护。

分片 SQLite 表 `room_usage(day, pin, used, epoch)` 保存 UTC 日期、公开指纹、计费额度和分享端代次。离线查询不会创建房间记录。分片跨日首次处理事件时按写入预算清理以前的记录，空闲分片会保留到下次访问。休眠 WebSocket 的附件保存角色、指纹、代次和槽号等路由信息。调度额度的请求只携带日期、分片名和序号。中继不存储消息内容，部署配置禁用 Worker 日志和追踪。Cloudflare 平台自身的网络、安全和用量记录仍适用。

## 协议和审计入口

1. 每次开始新分享时，发布端生成独立证书和私钥，私钥以仅机主可读的文件保存在本机。邀请格式为 `mixin+e2e://mixin.edwardlyz.top/<指纹>#<一次性凭据>`。指纹为证书 DER 的 SHA-256，以无填充 Base64URL 编码。凭据不进入 WebSocket URL。
2. 分享端连接 `/_mixin/v2/host/<指纹>`。接收端连接 `/_mixin/v2/client/<指纹>`。两端都用 GET 升级 WebSocket，禁止查询参数、Origin 和 Authorization。分享端的一条连接可承载同一房间的 16 个接收端，无需额外的 accept 连接。重复注册返回 409，已有分享端保持在线。
3. 分享端先发公开证书。接收端比对短链指纹，以这张证书为唯一信任根校验证书、主机名和密钥持有证明。内层 TLS 1.3 只允许 [X25519MLKEM768](https://docs.rs/rustls/0.23.49/rustls/crypto/aws_lc_rs/kx_group/static.X25519MLKEM768.html)，混合 X25519 和 [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final)。两端先检查协商结果，再传输 HTTP/2 请求、配对凭据与设备密钥。握手失败会断开连接。后量子保护覆盖密钥交换，证书身份签名仍为传统算法。外层 WSS 与上游连接各自独立协商。
4. 可审阅 [接收端 TLS 与连接池](../../src/core/provider/tunnel/mod.rs)、[分享端 TLS 与流式合包](../../src/runtime/server/relay/encrypted/mux.rs)、[设备授权](../../src/infra/config/devices/mod.rs)。中继自身不解析 TLS，也不验证应用的授权策略。

## v2 二进制协议

所有整数使用大端序。每次注册分配递增的 u32 代次 `epoch`。同一代中，槽号 `slot` 从 1 递增到 65535 后回绕，跳过占用中的槽号。中继以指纹、代次和槽号定位接收端，忽略刚关闭的槽号。日常心跳只用 WebSocket Ping/Pong。

重复注册时，若旧分享端至少 60 秒没有发来业务帧，分片向它发送一个没有接收端的 `OPEN`，并对新连接返回 409。正常网关在 15 秒握手超时后回复 `CLOSE`，任何分享端有效回包都可确认在线。如果再过 60 秒仍无回包，下次注册才会关闭旧代并重新分配代次。没有冲突时不发探测，不建定时任务。探测回复按普通入站消息计费。

| 方向 | 帧 | 含义 |
|---|---|---|
| DO → 分享端 | `03 u32:epoch` | READY，注册成功 |
| DO → 分享端 | `01 u16:slot` | OPEN，新接收端上线 |
| 双向 | `02 u16:slot` | CLOSE，关闭指定连接 |
| 双向 | `00 u16:slot payload` | DATA，转发非空数据 |
| 分享端 → DO | `10 (u16:slot u32:len payload)…` | BATCH_DATA，1 至 64 条。长度 `0xffffffff` 表示关闭该槽，不带数据 |

接收端只收发原始二进制数据。两端发往 DO 的单条消息最多 1 MiB。DO 给接收端数据加上 3 字节的 DATA 头再发往分享端，最大 1,048,579 字节。中继先校验整批数据，再用原缓冲区的视图逐条转发。空数据、文本、超长或格式错误会触发 1008。分享端协议错误会断开同一代的全部接收端。

## 免费套餐灰测预算

每天 UTC 00:00（北京时间 08:00）重置。每个证书对应一个房间，多个设备和多条短链共用额度。Worker 根据 `FNV-1a-32(pin) % 16` 直接连接 `shard-00` 至 `shard-15`。每条入站 WebSocket 消息计 1 点，每次建连或成功调度额度的 DO 请求计 20 点。一次批量发送只计 1 条入站消息。按 [Durable Objects 计费规则](https://developers.cloudflare.com/durable-objects/platform/pricing/)，16 个分片加储备池共 1,700,000 点，折合每天 85,000 次 DO 请求。拒绝请求、其他应用和平台开销仍可能耗尽账户的免费额度。

| 环境变量 | 默认额度 | 用途 |
|---|---:|---:|
| `SHARD_CREDITS` | 100,000 | 每个分片的初始额度 |
| `SHARD_WRITES` | 4,500 | 每个分片独立的 SQLite 日写入行数上限 |
| `REBALANCE_CREDITS` | 100,000 | `relay-rebalance-v1` 的共享储备 |
| `REBALANCE_CHUNK_CREDITS` | 10,000 | 单次最多追加的额度 |
| `ROOM_SOFT_CREDITS` | 800 | 优先保护的每房间用量 |

变量只能下调，非法值按 0 处理。同一天重新部署时，分片基础额度与已获批的追加额度分别受原账本和新配置中较低的上限约束。

超过优先份额的房间可以使用分片的富余容量。余量降到 15% 以下后，按消耗这段余量的比例逐步增加预留，目标为每个其他在线房间最多 `ROOM_SOFT_CREDITS`，另加一对新连接的成本（最多 40 点）。预留的下限包含这对连接、触发限流的消息和首次重连的成本，默认共 61 点。其他房间离线或分片获批追加额度后，下一次请求会重新计算。分片只有一个在线房间时只保留上述下限。

达到 90%、剩余额度不足或公平预留挡住请求时，分片按日期、分片名和序号申请追加额度。储备池返回 429 后当天停止申请。网络故障或超时时，额度不足的建连返回 503，下次沿用同一序号重试，避免重复分配。

分片在 SQLite KV 的 `daily` 记录中每次预留 1,000 点，房间每次预留 500 点。分享端断开时结算房间用量，调度时结算分片用量。休眠恢复时按已预留额度计费，未使用的部分可能损失。跨日按需清理。v2 不创建定时任务，只处理旧版已安排的过期房间清理。

SQLite 写入独立计数，包含 KV 写入、房间记录更新和跨日删除的行数。16 个分片每天合计最多写入 72,000 行，储备池另限 2,000 行。每次保存分片账本时最多预留后续 16 次写入，休眠恢复时按预留上界计数。写入名额耗尽的分片返回 429，即使消息额度仍有剩余。下调写入上限后，旧记录按每天可用的清理额度分批删除。

离线返回 503 和 `Retry-After: 5`。每个 Worker 实例最多缓存 2,000 个离线指纹，5 秒后失效，分享端连接时立即清除。公平预留暂时挡住的建连返回 503 和 `Retry-After: 5`。分片额度或写入预算耗尽时返回 429，并在该实例缓存至 UTC 次日。在线连接遇到这些限制时以 1013 关闭。

## 同日回滚

回滚时先断开 v2 连接，恢复 [分片版 v1 Worker](https://github.com/Edward-lyz/codex-mixin/commit/dadd832a046e0341b1be818a9c9de4bc5f35ce4b)，再用 v1 网关重连。保留原有 `ROOMS` 命名空间和当日账本。两版共用 `base`、`cap`、`exhausted`、`pending` 及调拨序号。SQLite 保留 v1 的毫秒区间代次。v2 的 READY 用最大分片额度除以注册成本，每个 UTC 日预留 10,000 个 u32 代次。中断前未结算的预留仍计入当日用量。v1 仍执行每房间 6,000 点日上限，回滚后余额不足以建连的房间会返回 429，等到下一个 UTC 日可重试。

当天的分片账本缺少必要字段或额度不合法时，建连返回 503，并保留原记录。核对账本和版本，避免清空额度重试。日期有效的旧账本在下一个 UTC 日按正常流程重置。

## 复现部署

使用已登录的 Cloudflare CLI，在本目录执行下列命令。版本往返测试从 Git 读取线上分片版 v1 源码，浅克隆需先执行 `git fetch --no-tags --depth=1 origin dadd832a046e0341b1be818a9c9de4bc5f35ce4b`。独立部署时将 `cloudflare.config.ts` 中的 Worker 名、路由和区域改为你管理的值。客户端构建也需同步更新 `COMMUNITY`、`LINK` 和 WebSocket 路径。

```sh
npm ci
node --test ../../tests/relay_budget.mjs
cf dev -- --host 127.0.0.1 --port 58791
```

调试版 CLI 可以将两端的 `MIXIN_LOCAL_WORKER_PORT` 都设为 `58791` 以连接本地模拟器。正式构建忽略此变量。发布前检查路由和绑定。

```sh
cf deploy --dry-run
cf deploy
shasum -a 256 src/index.js
curl -fsS https://mixin.edwardlyz.top/_mixin/version
```

`/_mixin/health` 返回 204。`/_mixin/version` 返回 `protocol: 2`、源码地址、许可和构建时的源码摘要，可用于比对版本。两者都禁止缓存。公共服务受 [Workers Free](https://developers.cloudflare.com/workers/platform/pricing/) 和 [Durable Objects Free](https://developers.cloudflare.com/durable-objects/platform/pricing/) 每日账户额度限制。

## 安全反馈

请通过 [私密安全报告](https://github.com/Edward-lyz/codex-mixin/security/advisories/new) 反馈问题。不要粘贴短链、设备密钥或包含对话的日志。
