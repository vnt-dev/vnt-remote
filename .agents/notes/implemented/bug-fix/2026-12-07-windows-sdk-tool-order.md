# Agent Note: Windows 原生 SDK 的 MSVC 与 MSYS2 工具顺序

Status: implemented

## Problem

PR #5 的 Windows Checks 在构建 dav1d 时失败。`build-video-deps.py` 初始化 MSVC 后把 MSYS2 的 `usr/bin` 插到 PATH 最前面，Meson 因而找到 GNU `link.exe`，并报出 `Found GNU link.exe instead of MSVC link.exe`。本地已有 SDK 缓存时会跳过这段构建，成功打包不能证明干净 runner 的工具选择正确。

## Decision

Windows 原生 SDK 使用当前 `cl.exe` 所在目录优先、MSYS2 `usr/bin` 其次、原有 PATH 最后的顺序。MSVC 的 `cl`、`link`、`lib` 来自同一工具目录；MSYS2 的 Bash、make、awk 等仍优先于 Git Bash。缺少 MSVC 编译器时明确报错，不猜测 Visual Studio 的安装目录。macOS 的工具发现规则保持原有约束。

## 既有笔记审计

- [发布工作流与下载链接加固](../process/2026-12-13-release-workflow-hardening.md)记录 Windows 工作流切换到 UCRT64 的原因，编译器和链接器仍由本篇的路径顺序决定。
- [Windows 媒体链路](../../implemented/architecture/2026-12-05-uu-media-pipeline.md)部分重叠：它持有原生依赖、按 OUT_DIR 隔离和运行库打包约束；本篇补充同名构建工具的搜索顺序，保留并互链。
- [Metal 原生后端](../../proposed/architecture/2026-12-05-native-metal-cleanup.md)部分重叠：它持有 Ninja 可执行文件发现规则；该规则继续适用，本篇只约束 Windows 编译器与 MSYS2 的优先级，保留并互链。
- 其余 implemented 与 proposed 笔记涉及媒体、输入和网络运行时，没有同一工具顺序决定；当前没有 rejected 或 archived 目录下的相关记录。

## Alternatives considered

- 只把 MSYS2 放到 PATH 最后：能保留 MSVC 链接器优先，但原有 Git Bash 的 awk、sed 等可能先于 MSYS2 被找到，重新混用两个 MSYS 运行时。
- 仅在工作流中调整 PATH：能修复当前 runner，却让直接运行同一 SDK 脚本的本地构建继续依赖外部排列；在脚本中统一工具顺序，并复用已有的 MSVC 环境探测。

## Testing

8 项 Python 回归通过，覆盖原始 PATH 中 GNU linker 优先、Git Bash 优先以及 MSVC 缺失的场景。原有 Ninja PATH 测试按路径比较，避免 Windows 将 `.exe` 返回为 `.EXE` 时误报。实际 Windows Meson 在独立空构建目录成功识别 MSVC 编译器和链接器，dav1d 与 FFmpeg 全量编译安装通过；报告保留在 `target/release/bundle/0.2.0-beta.1-verification/clean-sdk-verification.json`。Rust 格式检查、Prettier 检查和 `vnt-core --all-targets` Clippy 通过。线上跨平台门禁以 PR #5 修复提交对应的 Checks 运行记录为准。

## Consequences

SDK 脚本统一保护 MSVC 链接器和 MSYS2 shell 工具的归属，本地与 CI 复用相同规则。代价是显式维护三段 PATH 优先级，不同 Visual Studio 安装仍依赖现有 `msvc_environment()` 初始化。工具优先级测试不替代全量 SDK 构建，也不证明远程桌面会话或干净系统安装验收通过。
