# Agent Note: Windows 按需下载 x264 并独立编码

Status: implemented

## Problem

Windows 的 H.264 软件编码在低码率滚动桌面时有跳帧和文字损失。用户接受外置 x264 实测的管道开销，要求移除 HEVC 软件编码，并让被控端自动取得 x264。首次连接需要在现有安装版采集代理的握手内完成准备。

## Decision

Windows 在经过认证的会话协商到 H.264 软件编码后，从 MSYS2 清华镜像获取固定版本的 x264 r3222 运行库，失败时再尝试 MSYS2 自动选源。两个来源使用同一份 SHA-256。归档及提取出的 DLL 分别校验，运行库原子写入 `LOCALAPPDATA/VntRemote/codecs` 的版本目录。后续会话验证并复用该文件。下载失败时向主控返回被控端准备失败的原因，用户可以重连。显式请求 HEVC 软件编码时提示启用硬件编码或选择 H.264。

安装包提供独立的 `vnt-x264-worker.exe` 及其对应源码和 GPL 许可。被控主程序与服务通过管道传输 YUV4MPEG2 帧及带长度的 Annex B 输出。编码进程以 `veryfast` 和 `zerolatency` 工作，每帧输出后立即刷新。IDR 请求随帧输入，现有进程即能响应。编码进程及其管道线程随编码器生命周期回收。下载的 DLL 由独立进程加载，主程序和服务的构建移除 x265 桥接及静态库依赖。[编码进程](../../../../tools/x264-worker/README.md)

安装后的程序优先从主程序旁加载 worker。Cargo 将测试可执行文件放在 `OUT_DIR` 时，开发运行时沿 Cargo 的 debug/release profile 查找 `vnt-x264-worker.exe`，涵盖 profile 根目录和 `deps`。构建脚本将 worker 暂存到这两个位置，不依赖具体 crate fingerprint 或 Cargo 输出层级。

链路继续下发目标和峰值预算。预算改变需要重新配置时，发送端先等待新进程就绪，再切换到新 IDR。接收端保留最近一次有效画面，等新代次输出。[码率预算](2026-12-10-bounded-desktop-rate-control.md) · [流重置画面](../bug-fix/2026-12-11-stream-reset-picture.md)

## Testing

原型在同一台 i7-10700 复用 300 帧 1080p30 桌面素材，正反顺序各跑一轮。三组的实际平均码率约 1.66 Mbps，滚动段百分位按出帧样本计算。外置计时覆盖管道收发和分包。原始结果和重跑脚本位于 `.cache/external-encoders/`。

| 路径        |   滚动段 P95 |  解码帧数 | 滚动文字亮度 SSIM |
| ----------- | -----------: | --------: | ----------------: |
| OpenH264    | 13.2–14.8 ms | 290 / 300 |          0.977056 |
| 进程内 x264 |   7.5–7.9 ms | 300 / 300 | 0.997354–0.997367 |
| 外置 x264   |  9.9–12.4 ms | 300 / 300 | 0.997358–0.997365 |

本机用新编译的独立进程接收 64×64 静止画面，输入保持打开时即可解码三帧，首帧和指定帧为 IDR。`screen_transport_budget_reaches_the_encoder_through_the_service_relay` 从空缓存自动下载，实际协商到 x264，收到首帧后将预算从 8 Mbps 调到 3 Mbps 并观察到流代次推进。`software_only_session_uses_software_with_host_hardware_enabled` 在代理无法访问网络时复用已校验缓存，并检查 HEVC 软件后端拒绝创建。两项测试用 `cargo test --locked -p vnt-host --lib` 的对应名称筛选。

依赖解析器的编码流回归始终验证软件 H.264，并根据 `probe_caps` 实际报告的硬件格式选择硬件样本。AV1 软件编码器不存在；AV1 码流样本仅在硬件编码器通过探测后验证。无编码器的 CI runner 不假定存在 HEVC 或 AV1 硬件，HEVC 与 AV1 软件拒绝路径由会话编码模式测试覆盖。

`full_loop_software_h264_video_over_ws_bridge` 在隔离的本地应用数据目录中分别验证空缓存自动下载及后续离线复用。每次都走 TCP 和混合传输。模拟首选源返回 HTTP 403 时观察到向备用源发出请求。两个来源都拒绝时，主控收到错误，缓存目录中没有写入 DLL。

`x264_runtime` 路径回归分别验证安装程序旁 worker 优先，以及 Cargo `OUT_DIR` 测试程序回退到 `debug/deps`。GitHub Windows workspace 检查运行 codec 单测时使用了该 `OUT_DIR` 布局。

## Alternatives considered

- 直接下载 VideoLAN 的 Windows `x264.exe` 可省去独立包装进程。实测 r3222 的裸流、FLV 和 MKV 输出在输入仍打开时都没有交付十帧 64×64 静止画面。缓冲结束后才交付的帧会延误静止桌面和重配恢复。[官方命令行程序](https://artifacts.videolan.org/x264/release-win64/)
- OpenH264 已集成，首次连接无需下载。相近实测码率下，滚动段的编码耗时更长，输出 290 帧，已编码帧的文字 SSIM 较低。
- 进程内 x264 有更低的延迟。连同 GPL 版编码库分发组合二进制时须履行 GPL 的分发条件。已验证的外置进程符合本次接受的性能范围。[x264 授权](https://www.videolan.org/developers/x264.html)
- 继续提供软件 HEVC 可服务只解码 HEVC 的旧配置。用户选择移除 HEVC 软件后端，自动协商可在有共同解码能力的情况下选择其他格式。
- 使用 SVT-AV1 作为 Windows 软件编码回退。它可以在没有 AV1 硬件编码器的机器上提供 AV1，但维护额外的原生源码、构建步骤和实时 CPU 编码路径；AV1 软件编码被单独移除，解码仍由接收端提供。

## Consequences

启用 H.264 软编的机器在首次连接时需要取回约 0.8 MiB，缓存校验成功后可离线启动编码。切换编码预算的握手复用现有视频代次。原型的耗时统计覆盖编码环节，双机持续采集、弱网重配和输入到显示延迟仍需实测。
