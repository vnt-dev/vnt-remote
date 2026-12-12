# Agent Note: 移除 AV1 软件编码

Status: implemented

## Problem

Windows 曾将 SVT-AV1 作为无硬件 AV1 时的编码回退并上报给协商。产品不需要 AV1 软件编码，但接收端仍须支持 H.264、HEVC 和 AV1 软件解码。编码能力与解码能力必须分别保留，不能因删除发送端 AV1 编码器而收窄接收端解码器。

## Decision

Windows 编码能力只在原生驱动或 Media Foundation 的 AV1 硬件编码器通过样本验证后上报。`EncoderMode::Software` 对 AV1 返回 `Unsupported`，服务端拒绝显式 AV1 软件编码请求并说明需要硬件编码。协商器忽略 `hardware=false` 的 AV1 编码能力，避免旧能力或错误能力进入会话。

移除 SVT-AV1 Rust 编码器、FFI、CMake 构建步骤和 742 个已跟踪的上游源码文件。Windows H.264 软件编码仍由按需下载的 x264 worker 提供；HEVC 与 AV1 使用硬件编码。

接收端的软件解码构建保持原样：FFmpeg 启用 H.264、HEVC、AV1 解码器及 dav1d，AV1 软件解码路径使用 dav1d。内置 H.264、HEVC、AV1 码流仍分别参与软件解码探测。[原生视频构建说明](../../../../docs/native-video.md)

## 关联笔记审计

- [按需下载 x264](../architecture/2026-12-11-downloadable-x264-worker.md)：部分重叠，继续持有 Windows H.264 软件编码实现；编码流解析测试只验证软件 H.264，并按能力探测加入硬件样本。
- [会话编码方式](../feature/2026-12-11-session-encoder-mode.md)：补充 AV1 仅硬件编码及软件模式的拒绝行为。
- [媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)：更新 Windows 编码后端现状；接收端解码支持仍独立。
- [SVT 原生构建历史快照](../../archived/bug-fix/2026-12-07-svt-release-build.md)：保留 NASM 3.02 CodeView 故障与历史修复证据。SVT 依赖退出当前构建后，该修复不再约束现行代码。
- [Windows Cargo 运行库目录](../bug-fix/2026-12-07-windows-cargo-runtime.md)和[手动 Checks](../process/2026-12-07-manual-checks.md)：原有 SVT 构建故障链接改为历史快照；各自的运行库与 CI 触发决定继续有效。
- 没有发现相关的 proposed 或 rejected AV1 软件编码决定。

## Alternatives considered

- 保留 SVT 源码和编码器，只从 `probe_caps` 移除软件能力。机器上仍保留 24.5 MB 无运行时调用方的原生实现和 CMake 步骤，且调用方仍可能直接创建它；不保留。
- 只删除 SVT 创建路径，保留通用协商器对软件 AV1 的排序。实现更少，但陈旧或错误上报的能力仍可被选择，形成无法创建的会话；同时在工厂和协商器拒绝软件 AV1。

## Testing

`cargo test --workspace --exclude vnt-remote --exclude vnt-host --locked` 通过（531 项通过、40 项忽略），`cargo test -p vnt-host --locked -- --test-threads=1` 通过（162 项通过、7 项忽略）。针对 AV1 的软件编码拒绝测试通过；在本机 D3D11/GPU 导入探测中，内置 H.264、HEVC、AV1 码流的软件解码结果全部为真，AV1 硬件解码未通过探测。`cargo clippy -p vnt-codec -p vnt-proto -p vnt-host --tests --locked -- -D warnings`、`cargo fmt --all -- --check`、构建脚本 Python 回归（8 项）和 Write Notes 的树、格式、归档门禁（34 篇笔记）均通过。

## Consequences

AV1 编码仅在硬件路径通过探测时可用；不具备 AV1 编码硬件的主机不能再用 AV1 软件编码，自动模式按共有能力选择其他格式。移除的 SVT 源码与构建工作不再参与 Windows 编译，H.264、HEVC、AV1 软件解码维持原能力。

只有在产品明确重新要求 AV1 软件编码并接受实时 CPU 编码成本后，才重新评估引入编码器；解码器存在或 AV1 码流可解析本身不能作为恢复软件编码的条件。
