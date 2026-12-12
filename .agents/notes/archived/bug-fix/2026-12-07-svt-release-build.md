# Agent Note: SVT 固定使用 Release 原生构建

Status: implemented
Archived: 2026-12-12

## Problem

PR #5 的 Windows Checks 在 `node scripts/build-service.mjs --debug` 编译 SVT-AV1 时失败。Cargo 的 Debug 配置传给 CMake 后，SVT 为 Win64 汇编启用 `-gcv8`。runner 安装的 NASM 3.02 在 `highbd_intrapred_sse2_.asm` 和 `aom_subpixel_8t_ssse3.asm` 上异常退出，MSBuild 报 `MSB3721`、退出码 2816；后续 Rust 检查因此未运行。

使用 NASM 3.02 源码在 macOS 编译汇编器，再以相同的 Win64 输出格式、宏定义及两份源文件复现：带 `-gcv8` 均收到 SIGSEGV，退出码为 -11；去掉该参数均成功生成 COFF 对象。这将失败定位到汇编调试信息路径，不归因于 Rust 编译或 MSVC 链接器。

## Decision

`crates/vnt-codec/build.rs` 为 SVT 显式设置 CMake `Release` 配置。实时软件编码库保持优化，避免在应用 Debug 构建中进入 NASM 的 CodeView 生成路径。Rust 应用自身按 Cargo 请求的配置构建。SVT 静态链接动态 Release CRT，关闭 AVX512，并隔离每个 OUT_DIR 的输出。

这项设置位于共享构建脚本中，同时覆盖服务构建、Clippy、测试和发布入口。现有 Windows CI 的 Debug 服务构建保留，继续验证应用 Debug 配置能够构建这些原生依赖。

## 关联笔记审计

- [媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)：部分重叠，持有 SVT 输出隔离与原生依赖边界；本篇补充构建配置与汇编器失败的原因，互链保留。
- [Windows SDK 工具顺序](2026-12-07-windows-sdk-tool-order.md)：相关但独立，修复 GNU linker 遮蔽 MSVC 的问题；本次 SDK 已成功构建，失败发生在后续 SVT 汇编，不改变其 PATH 决定。
- [Metal 原生后端](../../proposed/architecture/2026-12-05-native-metal-cleanup.md)：不改变 macOS 运行实现或其待验收范围，保留。
- 其余活跃笔记持有媒体调度、输入和窗口生命周期，没有相同构建配置决定；没有相关 rejected 或 archived 记录。

## Alternatives considered

- 在 CI 固定旧 NASM：能保留 SVT 原生 Debug 符号，但本地安装新汇编器或其他构建入口仍会失败，还需要维护包版本来源；不作为这次修复。
- 修改 vendor 中的 CodeView 参数或修补 NASM，可以保留 C 代码的 Debug 配置。使用 Release 配置可以复用当时的依赖构建策略，并为实时软件编码启用优化。

## Testing

原始 CI 为 [Checks 47731018177](https://github.com/vnt-dev/vnt-remote/actions/runs/47731018177)，macOS 任务成功、Windows 在 Debug 服务构建失败。原始失败日志、NASM 3.02 构建日志、相同 Win64 汇编命令的对照结果保存在 `target/pr5-windows-ci-20261207/`。两份失败源文件在关闭 CodeView 后均生成非空对象，随后与构建配置一致地关闭 AVX512，21 份 SVT 汇编源文件全部成功生成 Win64 对象；没有改变源文件、宏定义或忽略汇编失败。

Rust 格式、编码库全目标 Clippy、16 项编码库测试、Prettier 和 10 篇笔记的门禁通过。macOS 运行的 Win64 汇编对照不等于 MSVC 全量构建，最终 Windows 结果以修复提交对应的 PR Checks 为准。

自有仓库的 [Checks 47828314754](https://github.com/mc373906408/vnt-remote/actions/runs/47828314754) 在 NASM 3.02 环境通过完整 Windows Debug 服务构建与全工作区 Clippy，确认已越过原始汇编失败。后续测试程序启动时的 DLL 缺失由[Cargo 运行库目录修复](2026-12-07-windows-cargo-runtime.md)持有，不能将本轮报告为全部测试通过。

## Consequences

Debug 应用可以继续构建优化的 SVT 软件编码兜底，绕开已复现的 NASM CodeView 崩溃；代价是无法像普通 Debug 库那样单步追踪 SVT 内部的原生变量。需要调试 SVT 本身时，应先确认汇编器的 CodeView 缺陷已修复，再在独立构建中启用原生 Debug 配置，不把调试需要扩散到默认实时链路。
