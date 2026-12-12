# Agent Note: 自有仓库可手动运行完整 Checks

Status: implemented

## Problem

上游 PR 的 fork 工作流需要维护者批准，`action_required` 状态没有启动任何检查任务。自有仓库已启用 Actions，但 Checks 只监听 `pull_request`，推送修复不能在那里直接启动同一套检查，导致 Windows 原生构建结果依赖上游审批。

## Decision

Checks 同时监听 `pull_request` 和 `workflow_dispatch`。手动入口复用同一份工作流的 Windows 与 macOS 任务，在自有仓库的默认分支提供 Run workflow，也可指定分支运行：

```sh
gh workflow run check.yml --repo mc373906408/vnt-remote --ref master
```

每次运行以实际 `headSha` 标识待验证代码。手动运行检查、测试和 macOS 便携产物构建，不调用 Release 工作流。自有仓库的结果用于验证同一提交；上游 PR 的检查仍由上游自己的事件与权限控制。

## 关联笔记审计

- [Windows SDK 工具顺序](../bug-fix/2026-12-07-windows-sdk-tool-order.md)、[SVT 原生构建历史快照](../../archived/bug-fix/2026-12-07-svt-release-build.md)：部分重叠，保留各自构建失败证据；SVT 的当前移除边界见[AV1 软件编码移除](../simplification/2026-12-12-remove-av1-software-encoder.md)。本篇只持有 Checks 的触发与结果归属。
- [原生后端](../../proposed/architecture/2026-12-05-native-metal-cleanup.md)：部分重叠，继续持有硬件测试与普通 CI 的边界；增加触发方式不增加设备验收范围。
- [macOS DMG 打包](2026-12-09-macos-dmg.md)记录 macOS 任务收集的 DMG 和 ZIP 附件。
- 其余活跃笔记持有运行时行为，没有相同触发策略；没有相关 rejected 或 archived 记录。

## Alternatives considered

- 在自有仓库另开 PR：无需修改触发器，但为了验证当前默认分支需要额外维护分支和 PR，日后每次重复验证也增加操作。
- 每次 push 自动检查：省去手动启动，但完整原生依赖编译和双平台构建会在每次推送时运行；当前按需验证使用手动入口，已有 PR 自动检查继续有效。

## Testing

工作流仅增加 `workflow_dispatch` 事件，不修改任务和命令。Prettier 与笔记结构、状态、链接、归档门禁检查配置；真正可运行性通过推送后向自有仓库发起 dispatch 并核对 `event`、`headSha` 和双平台任务验证。构建是否通过以该次 Actions 结果为准。

首次手动运行 [Checks 47828314754](https://github.com/mc373906408/vnt-remote/actions/runs/47828314754) 对应提交 `8972d115552dd1c5363bd479ae0b5cdfe35d0023`，事件为 `workflow_dispatch`。Windows 执行到工作区测试，暴露的 [DLL 加载问题](../bug-fix/2026-12-07-windows-cargo-runtime.md)独立修复；macOS 未分配到 runner，15 分钟后取消，注释明确报告 arm64 容量不足。这些结果证明手动触发有效，不代表双平台已通过。

## Consequences

自有仓库可以先验证修复，减少对上游审批时间的依赖，并在同一个 Checks 入口查看日志和产物。代价是手动运行需要用户选择分支，且结果不会自动替代上游 PR 的检查；引用通过结果时必须保留仓库、运行链接与提交身份。
