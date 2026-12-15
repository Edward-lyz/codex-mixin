# Mixin 1.0.6 · macOS 网关内存

2026-12-15，在 Apple M2（16 GiB，macOS 27.2.1，arm64）上用 release 构建测量网关进程的 `vmmap` physical footprint。使用与 [macOS 后台服务](../../crates/platform/src/startup_service/definition.rs)及[桌面应用](../../desktop/macos/Info.plist)相同的 `MallocSpaceEfficient=1`。不计桌面进程、测试客户端和本地上游。

| 阶段 | 第一次（字节） | 第二次（字节） | 第三次（字节） | 中位数 |
| --- | ---: | ---: | ---: | ---: |
| 网关就绪，尚未发起推理请求 | 3,686,400 | 3,735,552 | 3,948,544 | **3.6 MiB** |
| 一路 HTTP 流等待后续事件 | 4,440,064 | 4,390,912 | 4,603,904 | **4.2 MiB** |
| 响应结束 500 ms 后 | 4,423,680 | 4,308,992 | 4,538,368 | **4.2 MiB** |

每轮重启网关，开启上下文引擎。向一个本地 Responses 上游发送 1,002 条合成文本消息，输入数组序列化后为 3,988,976 字节。上游发送 `response.created` 后保持连接；脚本采样五次，每次间隔约 200 ms，取五次中最大的当前占用。表中各阶段再分别取三轮中位数，除以 1,048,576 并四舍五入到一位小数。流保持阶段的数值不含此前解析请求时的瞬时峰值。

分配器设置影响读数：在同一台机器上直接运行前台 CLI、未设置 `MallocSpaceEfficient` 时，三次就绪读数为 18.4、18.5、18.4 MiB。[1.0.0 的并发横评](2026-11-24-desktop-resource-repeat/README.md)按进程组长时间采样，负载和统计方法不同，不能据此计算版本间降幅。

## 复现

在仓库根目录使用 1.0.6 源码、Rust 工具链、Node.js 和 macOS `vmmap`。本次使用 Cargo 1.100.0、Node.js 26.13.1。仓库的[测量脚本](../../scripts/measure_context_memory.mjs)自行创建临时配置、本地上游和隔离网关，退出时清理。

```sh
cargo build --locked --release --bin codex-mixin
MallocSpaceEfficient=1 MEMORY_CONCURRENCY=1,1,1 node scripts/measure_context_memory.mjs
```

成功时 JSON 的 `results` 包含三轮，分别查看 `idle.footprint_bytes`、`active.footprint_bytes` 和 `post.footprint_bytes`。如脚本非零退出或样本不全，先检查本机 `vmmap` 权限、构建产物和回环连接，再重新采样。
