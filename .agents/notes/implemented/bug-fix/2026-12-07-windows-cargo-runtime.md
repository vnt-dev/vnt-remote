# Agent Note: Windows 测试运行库覆盖 Cargo 的 OUT_DIR

Status: implemented

## Problem

自有仓库的 [Checks 47828314754](https://github.com/mc373906408/vnt-remote/actions/runs/47828314754) 通过 Windows Debug 服务构建、格式及全工作区 Clippy 后，编码库测试程序启动即以 `0xc0000135 / STATUS_DLL_NOT_FOUND` 退出，未执行测试用例。实际程序位于 `target/debug/build/vnt-codec/<hash>/out/`，旧脚本按 OUT_DIR 向上固定三层推断 profile，误将 DLL 放进 `target/debug/build/`。

旧布局为 `target/debug/build/vnt-codec-<hash>/out/`，固定三层曾得到正确结果；目录层数不是 Cargo 对构建脚本的承诺。渲染库使用相同推断，也存在 FFmpeg/VPL/CRT 缺失风险。SDK 的绝对路径在 target 目录之外，不能只靠它作为 Cargo 的运行时 DLL 搜索目录。

## Decision

编码库把 VPL Dispatcher 放进自己的 OUT_DIR；渲染库把 SDK bin 与 runtime 中的 DLL 放进自己的 OUT_DIR。`cc::Build` 已输出该目录的 `rustc-link-search`，Cargo 可以在运行测试和依赖程序时将这些 target 内目录加入搜索路径。

保留直接启动开发程序所需的 profile 与 deps 目录副本。profile 通过 OUT_DIR 的 `build` 祖先目录定位，兼容上述两种布局及 target triple 目录，不再按固定父目录层数推断。内容相同时不重写，避免覆盖其他进程已加载的 DLL。发布包仍由现有打包脚本显式携带运行库，不依赖 Cargo 的环境变量。

## 关联笔记审计

- [媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)：部分重叠，持有 OUT_DIR 隔离、发布运行库和开发入口约束；本篇补充测试 DLL 的具体搜索目录，互链保留。
- [SVT 原生构建历史快照](../../archived/bug-fix/2026-12-07-svt-release-build.md)：记录较早的汇编器 CodeView 崩溃；SVT 依赖现由[AV1 软件编码移除](../simplification/2026-12-12-remove-av1-software-encoder.md)取代，Cargo 运行库目录约束仍适用于当前原生依赖。
- [Windows SDK 工具顺序](2026-12-07-windows-sdk-tool-order.md)：不改变 MSVC 与 MSYS2 的选择；本轮 SDK 编译成功，保留原决定。
- [手动 Checks](../process/2026-12-07-manual-checks.md)：继续复用完整双平台任务验证当前提交；macOS 首轮因 runner 容量取消，不归类为代码失败。没有相关 rejected 或 archived 记录。

## Alternatives considered

- 仅在 CI 给 PATH 加 SDK bin：能让当前测试启动，但本地 Cargo 与直接启动的开发程序仍受目录布局影响；运行库放置由各自构建脚本统一处理。
- 把固定三层改为固定四层：当前新布局可用，但旧 Cargo、其他 target 布局或后续变动会再次失效；按 `build` 祖先识别 profile，并直接支持 Cargo 提供的 OUT_DIR。

## Testing

首轮 Windows 测试失败与完整日志保存在 `target/fork-checks-20261207/`。已有 Cargo 工作区测试直接验证 Windows 测试程序能加载 DLL 并执行用例；应用库测试覆盖依赖编码和渲染库的同一运行环境，不跳过加载失败或降低断言。

本地检查包括 Rust 格式、全目标 Clippy、工作区测试和笔记门禁；macOS 本地结果不能证明 Windows 加载成功，最终结果以修复提交对应的自有仓库 Checks 为准。

第二轮 [Checks 47833275035](https://github.com/mc373906408/vnt-remote/actions/runs/47833275035) 中 Windows 编码库测试正常加载并通过，主机库运行 155 项测试，其中 154 项通过；仅吞吐测试因并行基线不足失败，见[独立吞吐回归](../testing/2026-12-07-keyframe-throughput.md)。这证明本轮不再停在 DLL 加载阶段，不代表其后所有测试已通过。

## Consequences

Cargo 测试与开发入口能够在已有两种输出布局下找到原生运行库，不要求全局修改 PATH。代价是每个 crate 的 OUT_DIR 增加 DLL 副本；这些副本随 target 清理。profile 定位仍依赖 Cargo 使用 `build` 目录这一约定，若布局进一步改变，应以 Cargo 提供的输出信息调整，而不是重新写死层数。
