# 公益加密中转主线路

分享端和接收端主动发起 WSS 连接。该服务只转发 [v2 二进制帧](../../cloudflare/relay/README.md)，配对凭据和模型请求在两端的 TLS 1.3 通道内传输。服务能看到来源 IP、公开指纹、连接时间和流量大小。房间和槽号只保存在内存中。此服务不处理 v1 短链的旧版连接协议。

## 部署

适用于使用 systemd、nftables、Node.js 22 或更新版本、jq 和 Certbot standalone 的 Linux 主机。在仓库根目录运行。示例使用公网网卡 `enp0s6` 和已有的 `oracle.edwardlyz.top` 证书。安装前确认网卡、证书和端口与实际部署一致。443 已有其他服务，故使用 TCP 80 提供 TLS，不能用明文 HTTP 访问。Certbot 在执行 HTTP-01 时临时停用中继，结束后只恢复原本在运行的服务。

```sh
cd oracle/relay
npm ci --ignore-scripts
id mixin-relay || sudo useradd --system --user-group --home-dir /nonexistent --shell /usr/sbin/nologin mixin-relay
sudo install -d -m 0755 /opt/mixin-relay
sudo install -m 0644 server.cjs budget.sh package*.json /opt/mixin-relay/
sudo cp -R node_modules /opt/mixin-relay/
sudo install -m 0644 mixin-relay*.service mixin-relay*.timer /etc/systemd/system/
sudo install -m 0755 certbot-pre /etc/letsencrypt/renewal-hooks/pre/50-mixin-relay
sudo install -m 0755 certbot-post /etc/letsencrypt/renewal-hooks/post/50-mixin-relay
sudo systemctl daemon-reload
sudo systemctl enable --now mixin-relay-budget.timer
sudo systemctl start mixin-relay-budget.service
sudo systemctl enable --now mixin-relay.service
curl -fsS -o /dev/null -w '%{http_code}\n' https://oracle.edwardlyz.top:80/_mixin/health
```

健康检查成功返回 204。网关内置主备地址，不接受短链指定任意中继。分享端并行注册两条线路，接收端在发送请求之前完成线路选择和对端指纹验证。主线路不可用时，备用线路须已部署 v2 Worker 才能接管。发布新版网关后再单独部署该 Worker。停止本服务可用 `sudo systemctl disable --now mixin-relay.service`，保留预算计量以便当天恢复。

## 出站流量

通过 `journalctl -u mixin-relay.service -g 'relay handshakes'` 查看握手统计。每 30 秒汇总一次，有事件才输出。`host` 和 `client` 分别统计成功连接的分享端和接收端，重连重新计数。`409` 表示重复注册，`offline503` 表示分享端离线，`meter503` 表示预算状态不可用，`capacity503` 表示分享端名额已满。`capacity429` 为房间已满，`budget429` 为当日额度耗尽。日志不记录 IP、指纹或设备标识。

每个房间最多同时连接 16 个接收端。单个慢连接最多积压 4 MiB，所有待写数据合计上限 256 MiB，给 TLS、入站帧和进程本身预留内存。超出时关闭积压连接，避免在同一条 TLS 流中悄悄丢弃数据。

每个 UTC 日独立计量，1 GB 按十亿字节计算。首次安装预扣 60 GB 给整机已发生的流量，安装时应先核实当天用量不超过该值。后续跨日按 4 Gbit/s 网卡上限补计午夜与轮转之间的时间。定时器每 10 秒读取公网网卡发送字节和内核配额。中继达到 230 GB 或整机达到 270 GB 时断开中继并对新连接返回 429。新连接按 `Retry-After` 等待，不占用另一条线路的预算。

独立的 `inet mixin_relay` 表在中继 240 GB 或整机 280 GB 时仅丢弃 `mixin-relay` 用户的公网出站包。10 GB 缓冲用于连接关闭及计量延迟。其他服务不受此规则限制，整机流量仍可因其他进程增长。该计数不能替代云厂商的租户账单。

```sh
systemctl is-active mixin-relay.service mixin-relay-budget.timer
cat /run/mixin-relay-budget/status
sudo nft list table inet mixin_relay
journalctl -u mixin-relay-budget.service -u mixin-relay.service --since today
```

状态文件依次为 Unix 秒、`open` 或 `spent`、整机累计字节、中继累计字节。超过 30 秒读不到有效状态时停止转发并返回 503。同日重启中继进程保留两项计数。整机重启或手动清空 nftables 可能导致内核账本丢失。此时当日拒绝中转，下一 UTC 日重建配额，避免重复发放。不要通过清除状态目录来恢复额度。

## 验证

在仓库根目录执行 `npm ci --ignore-scripts --prefix oracle/relay` 和 `node --test tests/oracle_relay.mjs`。该用例使用临时证书和回环地址，检查多客户端帧路由、重复注册保护、耗尽断开和响应头。两条线路的实际配对和切换由 `cargo test --locked --test gateway_startup encrypted_share::live_catalog_and_batched_stream -- --exact` 验证。
