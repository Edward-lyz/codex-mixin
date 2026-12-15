# 轻量模式内存横评 · 2026-12-15

Apple M2 · 16 GiB · macOS 27.2.1 (26B131) · 三款产品在同一台 Mac 上同时回放相同请求。单位 MiB，按产品进程组汇总 `phys_footprint`。

| 每款并发流数 | Codex Mixin 1.0.6 | CC Switch 4.0.55 | Magpie 0.1.6553 |
| ---: | ---: | ---: | ---: |
| 0 | 4.1 | 31.6 | 48.6 |
| 10 | 6.2 | 177.8 | 259.1 |
| 20 | 13.6 | 57.6 | 388.5 |
| 40 | 13.2 | 140.4 | 501.2 |

40 路时，Mixin 的内存占用比 CC Switch 低 90.6%，比 Magpie 低 97.4%。百分比用未取整的窗口统计值计算：`1 − Mixin / 对比产品`。40 路时三款各自的窗口均值范围为 13.1–13.2、140.4–140.4、497.8–579.0 MiB。

## 测量方法

- 使用[回放说明](../2026-11-24-desktop-resource-curves/REPLAY.md)中的默认计时和[合成语料](../2026-11-06-mixin-magpie-1m/)。每条请求 558 条消息、100 万文本 token 和两张 PNG；本地上游每 250 ms 发出 128 个 ASCII 字符。
- 三个独立进程组依次经历空闲、10、20、40 路。预热 20 秒，每档稳定 10 秒后连续采样三个 20 秒窗口，档间等待 5 秒。表中为三个窗口均值的中位数，不是峰值。各档是一次升压中的不同时间段，内存会回落，例如 CC Switch 从 10 路的 177.8 降至 20 路的 57.6 MiB。
- Mixin 退出桌面端，独立运行网关（`serve --no-client-sync`，`MallocSpaceEfficient=1`）。本轮测量涵盖持续运行的网关；另一次[单进程启动测量](../2026-12-15-gateway-memory.md)在就绪后取样，空闲为 3.6 MiB。
- CC Switch 使用 `lightweightMode`、`silentStartup` 和 Codex 代理；Magpie 使用 `tray` 和 `lightweight`。两者均为临时副本，使用单独的应用标识、临时签名和独立配置目录。计入各自进程组中的辅助进程，包括 CC Switch 的 WebKit Networking 和 85 个快照中的 WebKit GPU。Magpie 在回放前四次检查和回放全程均未出现 WebContent 或 GPU。
- [回放结果](results.json)包含版本无关的测试参数、语料哈希、逐窗口数据和校验记录。三款各完成 70 条请求，合计 210/210，错误列表为空，最终活跃流数均为零。[原始采样](samples.jsonl.gz)共 1,194 个快照，三个进程组全程独立。

## 发布包

| 产品 | 文件 | SHA-256 |
| --- | --- | --- |
| [Codex Mixin 1.0.6](https://github.com/Edward-lyz/codex-mixin/releases/tag/v1.0.6) | `codex-mixin-cli-1.0.6-aarch64-apple-darwin.tar.gz` | `f17daa14fb6d7edefc3dcb9ac969cffad96cdfd5897902d76689959b945e690d` |
| [CC Switch 4.0.55](https://github.com/farion1231/cc-switch/releases/tag/v4.0.55) | `CC-Switch-v4.0.55-macOS.zip` | `126e5930feb423780ea43c1a9e2698ef4f2fe60fe0369340e5c13b0293a19c51` |
| [Magpie 0.1.6553](https://github.com/yetone/magpie/releases/tag/v0.1.6553) | `magpie-darwin-arm64.zip` | `9697bb0695c97f12543745d62a10d55aa37881c0804c0032cdd902d566822236` |
