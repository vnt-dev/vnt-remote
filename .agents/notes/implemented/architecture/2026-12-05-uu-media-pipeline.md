# Agent Note: Windows D3D11 媒体链路与厂商编码

Status: implemented

MF 运行时码率的可修改查询、真实回读和 GPU 输入池复用见[媒体预算修复](../bug-fix/2026-12-09-windows-media-budget.md)。不支持热更的驱动仍须明确公告重配。1080p30 桌面的 MF HEVC 编码速度与画质取舍见[画质档位](../bug-fix/2026-12-10-mf-hevc-desktop-quality.md)。

DXGI 报告系统光标可能进入像素时，共享采集按[单光标修复](../bug-fix/2026-12-10-absolute-cursor-source.md)切换到可排除系统指针的后端。

Windows duplication 原地恢复、QSV 码率 Reset 与转发容量唤醒见[画面恢复修复](../bug-fix/2026-12-08-windows-stream-recovery.md)，真实桌面切换与配置公告约束继续有效。

Mac 的逐帧权限阻塞、编码器恢复与本机 uulan 对照由[主机吞吐修复](../bug-fix/2026-12-08-macos-host-throughput.md)持有；它不改变实际显示计时与 Windows GPU 租约约束。

独立色度、HDR 像素转换与高帧率参数由[色度与 HDR 契约](2026-12-08-independent-chroma-hdr.md)扩展；资源租约和无常态 CPU 回读约束继续适用。

macOS 原生采集、编码与 Metal 显示见[原生后端笔记](../../proposed/architecture/2026-12-05-native-metal-cleanup.md)；两端共用下述模块边界、生命周期和统计约束。

macOS 的呈现回调等待由 [Metal 提交修复](../bug-fix/2026-12-06-metal-present-pacing.md)调整，GPU 租约和共享统计语义继续遵循本篇。

macOS 系统 drawable 配置由[三表面交接](../bug-fix/2026-12-06-metal-drawable-pool.md)持有，异步关闭的线程与资源顺序由[窗口关闭生命周期](../bug-fix/2026-12-06-macos-window-close.md)持有。

开源 uulan 的采集/编码调度差异与待验证候选由[源码研究](2026-12-08-uulan-research.md)持有。

用户批准的协议 v4、Mac 异步媒体、文件剪贴板和 4:4:4 接入由 [uulan v4 实施](2026-12-08-uulan-v4-integration.md) 持有；本篇未被替代的约束继续有效。

## Problem

桌面交互需要采集、编码和显示共同控制排队延迟；逐帧 CPU 回读、编码器频繁重建和输入等待显示刷新都会影响交互。用户批准以 UU 静态分析报告的机制为参考，保留 Tauri/Vue 与现有网络，实现原生低延迟主链路。

Windows 会话构造曾先创建 MF，默认适配器初始化失败时也会先进入 MF，采集适配器要到编码时才得到尝试。编码过程中切换实例后，新关键帧仍沿用旧流代次，查看端也只显示握手阶段的能力名称。

## Decision

Windows 使用 D3D11VA 和 D3D11，macOS 使用 VideoToolbox 和 Metal。独立四槽 GPU 展示纹理池隔离解码参考帧。两端将视频与控件提交到同一 GPUI 窗口表面。缺少显示时间戳时实际显示项为空。硬解失败保留同格式软解。窗口与视口归属见 [GPUI 远控窗口](2026-12-10-gpui-remote-windows.md)。

DXGI 优先，WGC/GDI 仅在启动时按能力兜底。会话保持已选 DXGI 后端；DXGI 指针已嵌入帧时通过帧标记避免重复叠加，不为分离指针而运行时切换到较慢采集路径，见 [DXGI 原生采集优先](../bug-fix/2026-12-17-windows-dxgi-capture-priority.md)。GPU 完成裁剪、缩放和 NV12 转换。Windows 会话在首帧配置时按采集适配器尝试 NVENC/AMF/QSV，随后尝试默认适配器。原生创建或配置失败后才创建 MF，再回退同格式软件。启动只对原生样本未验证通过的格式探测 MF。HDR 与 4:4:4 使用上层的带原因格式降级。重配区分热应用与重建，全部候选失败时保留原实例与已应用的参数。采集率与提交率分离。

重配替换后端时明确返回 `Rebuilt`。逐帧编码内部替换实例时，编码器丢弃旧实例输出，并通过一次性信号通知主机。主机先公告 `StreamReset`、重建帧依赖跟踪，再用新 epoch 交付替换实例的首个关键帧，保留本次提交的发送许可与阶段计时。同一套公告逻辑也处理尺寸变化和预算重配。Windows 服务将已公告的源 epoch 映射到会话 epoch，屏幕路由器只为匹配当前配置的帧附加当前流代次。控制公告先于旧媒体队列排空时，迟到帧因此被丢弃。

会话通过可选的 `StatsReport.encoder` 按流代次报告实际编码器名称、硬件状态及回退原因。各代次首次统计到达前以协商能力名作为临时显示。字段兼容契约见 [uulan v4 实施](2026-12-08-uulan-v4-integration.md)。

主控可请求仅硬件或仅软件编码，各后端的同格式回退还须遵守会话约束。[会话编码方式](../feature/2026-12-11-session-encoder-mode.md)

新增阶段延迟分位和有界统计，跨端时间带偏差误差估计。工作区修改前快照及原便携包位于 `.cache/uu-low-latency/baseline-20261205-164335/`，不覆盖上一轮未提交修改。

服务启动在采集源创建前初始化单调时钟。非 Windows 的时钟原点由首次调用确定，若延后到首帧编码才建立，回推采集时刻会饱和为零，违反 FrameTiming 的非零约束。独立进程回归与 CI 调度边界见[吞吐测试隔离](../testing/2026-12-07-keyframe-throughput.md)。

Windows HEVC 和 AV1 编码只上报通过探测的硬件路径；H.264 软件编码由独立进程处理。[按需下载 x264](2026-12-11-downloadable-x264-worker.md)；SVT-AV1 软件编码和其原生构建依赖已移除，[原因与边界](../simplification/2026-12-12-remove-av1-software-encoder.md)。接收端 H.264、HEVC、AV1 软件解码保持独立。

Windows SDK 的编译器和 shell 工具归属由[构建工具顺序](../bug-fix/2026-12-07-windows-sdk-tool-order.md)约束，防止 MSYS2 的 GNU `link.exe` 遮蔽 MSVC 链接器。

Windows 开发与测试的 DLL 同时放入各 crate 的 OUT_DIR 以及 profile 和 deps 目录；Cargo 路径层数不作为固定契约，见[运行库目录修复](../bug-fix/2026-12-07-windows-cargo-runtime.md)。

便携包先在独立暂存目录完整压缩，再替换下载文件；旧 ZIP 无法替换时保留旧包并输出带 UTC 时间标识的新包，日志明确报告实际路径。禁止先删除或截断旧包来规避占用错误。安装包和便携包同时携带 FFmpeg、VPL Dispatcher、MSVC 运行库及许可证。

采集与编码使用同一适配器上的独立 D3D11 设备，利用 NT 共享纹理和 keyed mutex 同步。采集池创建并持有共享句柄，编码器直接打开四槽纹理，避免在编码线程调用采集上下文再次复制。驱动不能提供共享纹理时仍有经过探测的共享搬运和显式 CPU 回退。MF 和 CPU 回读同样必须取得 keyed mutex；WAIT_TIMEOUT 不能当作成功。解码器与显示器继续共享另一台设备和受保护上下文。

UHD 630 上共用采集设备时，GPU 预处理提交和 QSV 等待呈 16ms 周期阻塞。独立编码设备和直接打开采集池后，1200 帧测试的 H.264/HEVC 提交帧率分别为 59.48/59.43，全部 1180 个稳态帧的采集到提交 P95 为 29.05/30.27ms、P99 为 35.05/39.11ms，稳态订阅丢弃为 0。结果是同机采集、编码、解码、提交测试，不能替代双机或实际显示验收。`EncodeStages` 分开记录搬运、预处理提交、编码等待的 CPU 观测时间，不冒充 GPU 时间戳。

颜色判断保持原有 24 级容差。一次最终帧的桌面平坦点超限后增加 17×17 源图邻域诊断，复跑未复现；失败日志 `release-bench-v40.log` 与通过日志 `release-bench-v41.log` 一并保留。确定性 NV12 和解码/渲染颜色夹具独立验证转换正确性，当前通过结果不替代其他场景的有损色差验收。

性能原始结果必须标注 UU 并发状态。2026-12-05 用户停用 UU 前后结果均保留；停用后旧实现仍出现停顿，不能将瓶颈归因于 UU。UU 对照、同机管线、双机端到端和实际扫描显示时间分别记录。

## 模块与生命周期

`crates/vnt-render` 管理进程内 FFmpeg 解码和 GPU 绘制。`src-tauri/src/video.rs` 管理有界媒体队列，`gpui_viewer.rs` 管理窗口、流归属和输入。设备管理通过 Tauri 命令打开远控窗口，GPU 句柄与 AVFrame 保持在 Rust 原生链路内。Android 使用原生媒体实现，`dragFullWindows` 默认 false。

Android 的 MediaCodec 错误按 renderer revision 隔离：Surface 销毁或替换后，旧实例返回的错误必须在状态锁内确认归属，过期结果不修改新代次的队列、失败标记或停滞次数。当前代次的真实错误继续按原规则恢复，不能在每次队列恢复重建时清零计数，否则连续三次停滞的回退失效。`abandoned_surface_error_cannot_fail_the_replacement_or_spend_its_retry` 回归覆盖旧错误隔离与当前错误恢复。

`vnt-audio` 的桌面 PCM 转换、重采样与 `Player` 仅在 Windows、macOS 或单元测试中编译。Android 使用自身的 AudioTrack 输出，不编译未调用的桌面播放器；Opus 与抖动缓冲仍为共用模块。测试构建继续覆盖重采样、时钟漂移和队列代次。

每流独立维护压缩队列、代次和关键帧等待；超过 8 帧或 100ms 的积压使参考链作废并请求关键帧。待显示槽只保留最新帧，已提交的 GPU 租约另行等待完成；四槽池满时丢弃展示候选并继续解码参考链。硬解初始化失败采用同格式软解，输出后发生错误先重建一次再降级。设备丢失重建设备和显示面，并让所有流等待新的关键帧。

Agent 的 Desktop 通知记录发布时的采集代次，接收时可能已过期；恢复测试按线上公告、配置和关键帧的代次顺序判定，不能要求每条历史通知等于实时快照，见[持久会话恢复回归](../testing/2026-12-07-agent-epoch-recovery.md)。

采集按可取消的绝对截止时间等待，停顿后不产生追赶突发。仅对低速订阅降采样，最高速订阅不重复限帧。编码提交前最多保留一个原始帧，不能以任意丢弃压缩参考帧代替限帧。编码请求低延迟、零 B 帧和小缓冲；输入顺序及独立通道由[输入笔记](../feature/2026-12-05-uu-input-cursor.md)持有，预算由[网络笔记](2026-12-05-uu-network-control.md)持有。

合成源复用相同的 `FramePacer`，不再逐帧从实际唤醒时刻重新计算相对等待，避免把 macOS 定时唤醒的延迟累积到后续帧。`android_fixture` 默认静音并优先使用硬件编码，输出现有的视频发送诊断；协商参数和实际发送、解码、提交率分别验证。60 fps 的逐帧测量方法及结果由[macOS 本机验证](../../../../docs/macos-validation-20261206.md)持有；合成源结果不代表 ScreenCaptureKit 采集或物理屏幕刷新率。

## Alternatives considered

- 保留 Windows wgpu：平台统一、复用已验证同步；用户选择 D3D11，减少 Windows 多 API 互操作。
- 保留桌面 WebCodecs/Canvas：平台适配少，但无法独立控制 WebView 之外的视频调度；原生显示隔离这部分生命周期。
- 直接展示解码参考纹理：省一次复制，但显示等待会占用参考帧；采用独立纹理池与有界 GPU 租约，避免解码线程逐帧等待复制完成。
- 继续仅用 MF：维护成本小，但运行时控制受各 MFT 限制；用户选择三家原生 API，MF 作为兜底。
- 在原生硬编配置前无条件创建 MF 可以提前验证通用兼容路径。这会在原生会话上增加一次 MFT 初始化，且 MF 创建失败会提前阻断原生尝试。
- 完全移除 MF 可以减少驱动分支和维护成本。仅开放 MF 接口的设备将失去硬编，原生驱动不可用时直接回退到同格式软件。
- 切换编码器时沿用旧 epoch 可以省掉一次 `StreamReset`。新实例的参数集与参考帧独立，旧队列迟到还会使接收端看到交错的参考链。
- 采集与编码完全共用设备：省一次 GPU 复制，但本机 DXGI/QSV 的上下文争用影响提交与等待；采用同适配器独立设备及有界同步共享搬运。分块编码可减少局部更新开销，但当前停顿已能在整帧路径定位，尚不据此更换区域协议。

## Testing

本机 UHD 630 的 QSV H.264/HEVC 样本、GPU NV12 颜色、D3D11VA/同格式软解、光标与透明 WebView、四槽池、暂停、尺寸/代次变化、恢复、反复关闭及采集生命周期测试通过。该机的 QSV 码率变化返回重建成功。便携包启动验证包内 DLL 加载，NSIS 包解包后确认 EXE、服务、DLL 与许可证哈希。原始报告和颜色测试见[实现与验收记录](../../../../docs/low-latency.md)。

确定性工厂测试验证原生成功时只调用原生工厂，原生失败后依次调用 MF 与同格式软件，HDR 失败交由上层处理。运行时测试分别覆盖重配失败返回 `Rebuilt` 和逐帧回退时一次性报告实例替换。主机合成采集回归验证新配置先于提交、首关键帧的依赖 epoch 和计时正确，且后续 `StatsReport` 携带活动编码器与原因。服务 epoch 映射回归覆盖新配置公告前收到新帧、新配置公告后收到旧帧和代理替换。前端 264 项测试、ESLint、类型检查与生产构建通过。

Windows 与 macOS 使用 `cargo test --locked --lib -p vnt-codec -p vnt-host -p vnt-proto -p vnt-client -- --test-threads=1` 运行库回归。104 测试机的 Intel Iris Plus 655 使用 `QSV / VPL D3D11`，在 1920×1080、30fps、8000kbps 配置下产出 HEVC 关键帧。该实机用例使用合成像素，编码器切换由故障注入回归验证。当前轮日志保存在工作树的 `target/stream-stability-20261209/`，文件名前缀为 `native-capture-recovery-`。原录像机器的同时长、同设置对比仍待复测。

## Consequences

Windows 主链路减少 CPU 像素回读与跨 API 互操作，有界资源隔离参考帧和展示生命周期。按需创建 MF 省去原生会话里的 MFT 初始化，厂商 API、驱动缓存和多种回退仍有维护成本。替换实例时查看端需要重建解码状态并等到新关键帧，各代次的界面在首份统计前暂以协商名称表示。NVENC/AMF/双显卡、DWM 合成、锁屏、多屏与混合 DPI、macOS/Android、干净系统安装及长时间内存/显存稳定性仍需对应环境。

1080p60/12Mbps 双机基线目标仍为呈现至少 58fps、采集至提交 P95≤50ms/P99≤80ms、实际输入到显示分位优于基线；当前同机提交结果不能代替此验收。静态分析不能证明 UU 默认策略或参数，虚拟设备/HDR/4:4:4 不在本次范围。若后续真实桌面场景证实整帧处理成为主要瓶颈，再重新评估分块协议。
