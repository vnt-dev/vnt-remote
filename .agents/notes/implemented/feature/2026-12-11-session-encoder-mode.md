# Agent Note: 主控按会话选择被控端编码方式

Status: implemented

## Problem

主控可以选择编解码格式和本机硬件解码。被控编码器由被控端全局开关和能力协商决定，主控无法让个别连接使用软件编码，也无法要求会话使用硬件编码。远端驱动异常或软硬编对照测试因此需要改动被控端的共享设置。

## Decision

主控的「被控端编码」随新连接发送，设备预设可独立保存该选项。未指定时跟随被控端，沿用现有能力排序和回退。仅软件在协商时只保留软件编码器，并在构造和重建时走软件后端。仅硬件要求被控端允许硬件编码且选定格式存在可用的硬件编码器。Windows 的原生后端和 Media Foundation 均须满足硬件约束，运行中持续失败的屏幕进入现有恢复流程。软件编码下可独立开启主控硬件解码，视频格式按现有规则协商为 SDR 4:2:0。

Windows 的软件编码仅支持 H.264；HEVC 与 AV1 只能使用通过探测的硬件编码器。软件模式明确选择 AV1 时，服务端拒绝连接并提示启用硬件编码或选择 H.264。[AV1 软件编码移除](../simplification/2026-12-12-remove-av1-software-encoder.md)

`Hello.encoder_mode` 使用 tag 24，`Welcome.encoder_mode` 使用 tag 25，默认值 0 表示跟随被控端。旧设备预设缺少该字段时使用默认值。主控收到显式选项的握手确认后才接受会话，同时检查已就绪屏幕的编码器标志。旧被控端可以继续处理默认选项，显式选项需要支持确认字段的被控端。Windows 服务代理、免安装端和多屏工作流都携带同一选项，屏幕重建沿用它。实际编码器继续由按流代次发送的 `StatsReport.encoder` 报告。

## 关联笔记审计

- 媒体链路笔记持有同格式回退和实际编码器上报契约。本篇定义会话级约束。[媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)
- Windows 的 H.264 软件能力由独立 x264 进程提供。HEVC 与 AV1 需要硬件编码。[按需下载 x264](../architecture/2026-12-11-downloadable-x264-worker.md)
- 视频格式能力与降级路径继续适用。仅软件进一步限制协商候选。[独立色度采样与 HDR](../architecture/2026-12-08-independent-chroma-hdr.md)
- 协议实施笔记持有可选运行时遥测字段。编码方式的握手确认由本篇定义。[uulan v4 实施](../architecture/2026-12-08-uulan-v4-integration.md)
- 媒体预算、帧率、QoS、测试与构建记录的约束独立适用。当前没有需要吸收或废弃的同类提案。

## Alternatives considered

- 提供「硬件优先」以保留故障时的连续画面。当前自动协商已有回退，显式档采用仅硬件，方便确定测试或会话实际使用的编码方式。
- 由主控直接修改或覆盖被控端的全局开关，可以跨后续会话生效。会话级请求可以并存，且由被控端保有允许使用硬件编码的权限。

## Testing

`cargo test -p vnt-proto -p vnt-client --lib --locked` 验证握手可选字段、旧参数默认值和显式模式确认，共 119 项通过。`cargo test -p vnt-host -p vnt-codec --lib --locked -- --test-threads=1` 在 Windows 通过 219 项，跳过 13 项标记为忽略的用例。合成源走完整 TCP 会话，验证被控端允许硬编时仅软件仍发送 OpenH264 画面与实际软件编码状态，并验证禁用硬编时拒绝仅硬件。注入 Windows 编码器故障覆盖创建、重配和恢复三条路径。

`cargo check -p vnt-remote --tests --locked` 通过。`cargo test -p vnt-remote --lib --locked -- --test-threads=1` 通过 41 项，跳过 1 项交互桌面用例。IP 与主机名连接均验证主控发送仅软件请求并接收确认。

`npm test` 164 项通过，`npm run lint` 和 `npm run build` 通过。Edge 使用本地页面及模拟 Tauri 调用，验证旧设备默认值、软件模式提交，以及设备预设保存、重开和硬件模式提交。实机验收待覆盖不同 GPU 驱动上的仅硬件模式与 macOS 会话。

## Consequences

同一被控端的不同会话可以独立选择编码方式，连接和设备预设都可用于复现。仅硬件可能在驱动或尺寸不受支持时拒绝连接或令屏幕暂不可用，主控可选默认档重连以恢复自动回退。可选握手字段支持旧端继续按默认档连接，显式档要求被控端确认支持。
