# Codex Mixin Relay

[MIT](LICENSE) · [Worker 源码](src/index.js) · [部署配置](cloudflare.config.ts) · [线上版本](https://mixin.edwardlyz.top/_mixin/version)

这个目录是可独立部署的 Cloudflare Workers 中继，采用 MIT 许可。仓库其余部分沿用各自的许可。服务只负责连接两端的 WebSocket。分享端和接收端都主动发起出站连接，无需开放公网端口。

## 谁能看到什么

| 参与方 | 可见信息 |
| --- | --- |
| Cloudflare | IP、连接时间和流量大小、每次分享的公开证书指纹、随机连接标识、公开证书及加密流量。连接元数据可以关联同一次分享。 |
| 分享者 | 自己的设备授权、请求和模型响应。其本地网关的日志、上下文与插件设置照常生效。 |
| 上游服务商 | 执行所选模型需要的请求。 |
| 接收者 | 授权允许的模型、用量、请求及响应。上游账号凭据保留在分享者设备上。 |

**私下发送完整短链。** 持有未兑换短链的人可以先行兑换。接收者须信任分享者及其上游。中继可以阻断连接，无法替代客户端对分享者身份的校验。切换到 HTTP 直连时不再有这层端到端保护。

中继使用 SQLite 型 Durable Object 的内置 KV。全局对象和每个分享对象各保留一条汇总记录，字段只有 UTC 日期、建连计数、预留消息块数。离线查询只消耗全局名额，不创建房间存储。跨日首次使用时覆盖上一条，闲置房间在次日 UTC 首小时分批清理。全局计数请求不携带分享指纹、设备信息或对话。休眠 WebSocket 的附件保存连接角色、随机编号、待接入状态、日期和预留余量，连接关闭即丢弃。未接入 R2、外部数据库或外部日志。部署配置禁用 Worker 日志和追踪。Cloudflare 平台自身的网络、安全和用量记录仍适用。

## 协议和审计入口

1. 每次开始新分享时，发布端生成独立证书和私钥，私钥以仅机主可读的文件保存在本机。邀请格式为 `mixin+e2e://mixin.edwardlyz.top/<指纹>#<一次性凭据>`。指纹为证书 DER 的 SHA-256，以无填充 Base64URL 编码。凭据不进入 WebSocket URL。
2. 分享端连接 `/_mixin/host/<指纹>`。接收端连接 `/_mixin/client/<指纹>`。Worker 将随机连接编号发给分享端，后者连接 `/_mixin/accept/<指纹>/<编号>`。Worker 不接受任意目标地址。
3. 分享端先发公开证书。接收端比对短链指纹，以这张证书为唯一信任根校验证书、主机名和密钥持有证明。内层 TLS 1.3 只允许 [X25519MLKEM768](https://docs.rs/rustls/0.23.49/rustls/crypto/aws_lc_rs/kx_group/static.X25519MLKEM768.html)，混合 X25519 和 [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final)。两端先检查协商结果，再传输 HTTP/2 请求、配对凭据与设备密钥。握手失败会断开连接。后量子保护覆盖密钥交换，证书身份签名仍为传统算法。外层 WSS 与上游连接各自独立协商。
4. 可审阅 [接收端 TLS 与连接池](../../src/core/provider/tunnel.rs)、[分享端 TLS 与流式合包](../../src/runtime/server/relay/encrypted.rs)、[设备授权](../../src/infra/config/devices/mod.rs)。中继自身不解析 TLS，也不验证应用的授权策略。

## 免费套餐灰测预算

每天 UTC 00:00（北京时间 08:00）重置。每个分享证书对应一个房间，多个设备和多条短链共用房间预算。下表为部署默认值，可通过同名环境变量下调。

| 资源 | 全局 | 每个房间 |
|---|---:|---:|
| WebSocket 建连名额 | 8,000（`DAILY_OPENS`） | 800（`ROOM_OPENS`） |
| 双向入站消息预留块 | 4,000（`DAILY_BLOCKS`） | 400（`ROOM_BLOCKS`） |

分享端注册占 1 个名额，接收端建连同时预留双方的 2 个名额，即使分享端离线也会扣全局名额。每块 200 条，活跃连接共享本房间的块。新版用协议级 Ping，旧版文本心跳计入消息块。先扣减再转发，休眠后继续计数，主连接断开时未用完的部分不退回。预算耗尽后新建连接返回 429 和重试间隔，计数服务故障时拒绝新连接。已有连接耗尽预留量且无法续领时以 1013 关闭。

按 [Durable Objects 计费规则](https://developers.cloudflare.com/durable-objects/platform/pricing/)，灰测按每天 `8,000 × 2 + 4,000 × (1 + 200 / 20) + 12,000 = 72,000` 次对象请求估算。每个建连名额预留两次对象调用，每次补充消息块预留一次，另按上一日每个名额和每块都单独产生一次清理任务预留。保留约四分之一的免费请求额度给拒绝请求、平台开销和其他服务。这是应用层保护，无法限制到达 Worker 前已计算的请求、被拒流量、平台活跃时长或账户内其他应用的用量。达到平台免费上限时仍可能停服。

## 复现部署

使用已登录的 Cloudflare CLI，在本目录执行下列命令。独立部署时将 `cloudflare.config.ts` 中的 Worker 名、路由和区域改为你管理的值。客户端构建也需同步更新 `COMMUNITY`、`LINK` 和 WebSocket 路径。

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

版本接口返回构建时的源码摘要，可用于比对版本，不能独立证明服务器实际运行的代码。部署使用 SQLite 型 Durable Objects 的 WebSocket 休眠接口。每个分享最多同时接入 16 条客户端连接，单帧上限 64 KiB。公共服务受 [Workers Free](https://developers.cloudflare.com/workers/platform/pricing/) 和 [Durable Objects Free](https://developers.cloudflare.com/durable-objects/platform/pricing/) 每日账户额度限制，耗尽时可能无法连接。

## 安全反馈

请通过 [私密安全报告](https://github.com/Edward-lyz/codex-mixin/security/advisories/new) 反馈问题。不要粘贴短链、设备密钥或包含对话的日志。
