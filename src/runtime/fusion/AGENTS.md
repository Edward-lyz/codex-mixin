# 多模型编排规范

继承上级规范。这里拥有 profile、自适应路由（Single / Cascade / Critique）、Critic 工具协调与结果整合，普通模型发送复用 gateway。

- profile 校验在执行前完成，成员/轮次/预算使用明确类型和上限；无可用成员不能返回伪造结果。
- 复用单请求执行能力，不另建 provider HTTP/认证栈，不依赖入站服务器状态或 CLI。
- 每轮成员结果、失败和取消可追踪；部分结果策略需明确用户可见语义，不能静默丢掉失败成员。
- 工具执行受 workspace 根、路径穿越、输出大小、扫描数量和进程超时约束；符号链接与取消也覆盖边界。
- prompt、analysis 与 render 各自保持职责，展示不能改变真实执行结果。
- 并发、轮次与 token 开销有界，锁不跨模型请求；取消时收敛全部成员任务和子进程。
- 运行 `cargo test --locked --test gateway_http fusion` 和根级门禁。
