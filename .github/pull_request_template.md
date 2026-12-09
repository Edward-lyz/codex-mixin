## 变更摘要

说明这个 PR 解决了什么问题，以及主要实现方式。

## 修改层级与理由

<!-- 代码改动按实际触及的层填写：L0 core、L1 infra、L2 runtime、L3 app。每层一条，说明为什么这项改动属于该层。
示例：L2 runtime · src/runtime/gateway：备用模型在请求执行时选择；保存路由配置的 L1 infra 不决定单次请求发给谁。
跨层时，写明接口及依赖方向（调用方 → 被调用方），解释为什么只改一层不够。
CLI、桌面、Web 面板、平台适配等矩阵外代码写实际组件。仅改文档、测试或 CI 时写“不涉及库层”并说明范围。 -->
- 层级（或组件）及模块/路径：改在这里的理由。

## 关联 issue

Fixes #

## 测试

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --locked`
- [ ] `./macos/build_app.sh`（仅 macOS 变更需要）
- [ ] 手工验证内容和结果

## 检查清单

- [ ] 没有混入与本次变更无关的修改
- [ ] 没有隐藏 fallback、mock 或静默降级
- [ ] 没有提交 API Key、Token、Cookie 等敏感信息
- [ ] 新增或修改的行为有对应验证
