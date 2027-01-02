# Agent Note: uulan 机制接入与协议 v4

Status: implemented

协议 5 的桌面会话、区域能力和编解码选择由[桌面视频策略](2026-12-23-uulan-region-video.md)接管。

Mac 便携主机重建回调、实时编码偏好及启动权限策略由[主机吞吐修复](../bug-fix/2026-12-08-macos-host-throughput.md)补足；本篇的有界池、协议和异步生命周期约束继续适用。

Windows 运行时编码器选择、MF 按需回退和编码状态上报由[原生媒体链路](2026-12-05-uu-media-pipeline.md)持有；本篇补充其可选统计字段的 wire 兼容边界。

独立色度采样与 HDR 的后续决定由 [色度与 HDR 契约](2026-12-08-independent-chroma-hdr.md) 持有，取代本篇清晰模式绑定 4:4:4 与仅 8-bit 的范围。

## Problem

研究基线中，Mac 每帧强制完成 VideoToolbox 编码，尾包或静止前整帧丢失缺少发送完成信号，Mac 文件剪贴板为空实现，编解码能力只区分 codec。用户批准依次优化这四处，并明确无需保留 v3 兼容；Windows 测试机为 10.1.1.104。

`0.4.2-preview.1` 的 Mac 崩溃报告记录主线程 `SIGABRT`。原包 UUID 与报告一致；从 ARM64 panic 调用中的位置数据可还原到 `PreparedFileDrop::send` 的发布锁 `unwrap()`。图片编码线程直接调用 `tokio::spawn`，先触发缺少运行时的 panic 并污染发布锁，后续文件拖入再次 panic。

## Decision

沿用 Rust/Tauri、VNT/QUIC、多屏与现有输入租约。媒体链路使用有界异步编码与帧尾恢复，Mac 文件提供按需读取，HEVC 增加完整色度能力。协议使用 v4 和 VN4D 封套，旧端明确拒绝。清晰模式在双方真实探测成功时优先 HEVC 8-bit 4:4:4，失败可靠切换至 4:2:0。

Mac 编码最多两个未消费任务，采集只保留最新原始帧；编码完成必须唤醒管线，静止尾帧不等待下一次采集。回调状态独立于编码实例，重配旧结果不得进入新 epoch。资源池保持四槽，提交前保留网络背压，压缩参考帧不可任意丢弃。H.264 低延迟能力失败回退普通实时路径，私有 ThroughputMode 不采用。

帧尾信号绑定 session、stream、generation、epoch 和 frame_id，保留 5ms 乱序宽限、20–50ms 恢复期限、32MiB/16 pending 与 RTX/FEC 预算。重复标记不续期，标记不独立建立新 epoch。

文件使用已有清单和按需读取协议。Mac 延迟提供文件 URL，单批 1GiB 内直接粘贴；另存为覆盖大批次。缓存按清单复用，替换/断开/取消撤销提供器并清理未完成文件。文本、图片和会话权限继续生效。

访达拖入的文件只授权给接收手势的连接。`PreparedFileDrop` 在后台枚举目录，提交时复查连接、剪贴板代次和通道状态。排队成功后才替换该连接的来源。普通复制继续同步到已启用的连接。文件通道恢复时只重发普通复制的清单，拖放需要用户重新发起。[GPUI 窗口输入归属](2026-12-10-gpui-remote-windows.md)

图片分片通过注册连接时保存的 Tokio 句柄启动。原生剪贴板通知和图片编码使用普通线程，不能依赖调用线程已有运行时上下文；文件通道恢复时重发缓存图片也使用同一个入口。文件拖入提交遇到异常锁时返回重启提示，不恢复可能只更新了一半的剪贴板状态，也不把后台异常升级为主线程 panic。

双方协商 `CAP_FILES` 和 `CAP_FILE_PASTE` 后，活动屏幕的 `ClipboardPaste.files` 携带清单，文本为空。接收端沿用粘贴指令的权限、时限、去重和回执。Windows 的 OLE 线程发布对象并检查当前所有权，Mac 发布延迟文件 URL 并核对 `changeCount`，随后才触发本机粘贴。只支持 `CAP_FILES` 的对端收到普通清单，用户在远端手动粘贴。文件内容仍由接收应用按需读取。

AppKit 交付最后一个 URL 就可能调用 `pasteboardFinishedWithDataProvider:`，此时访达仍需打开 URL 指向的文件。该回调只释放项目列表。有效性检查持有提供器和 Rust 临时目录，直到粘贴板所有权变化或清单失效。访达单批超过 1 GiB 时，自动粘贴返回分批提示。[AppKit 数据提供器回调](https://developer.apple.com/documentation/appkit/nspasteboarditemdataprovider/pasteboardfinishedwithdataprovider%28_%3A%29)

v4 的 `StatsReport` 可选增加 `EncoderStatus` 字段（tag 10），包含实际运行实例名称、硬件标志及回退原因；缺省字段表示旧版状态，未识别字段按 protobuf 兼容规则忽略。客户端将状态连同 stream generation 转发并过滤过时代次，协商能力名只作为首个运行时统计前的临时显示。

会话编码方式通过握手确认，实际运行实例继续由 `StatsReport.encoder` 上报。[会话编码方式](../feature/2026-12-11-session-encoder-mode.md)

4:4:4 必须验证编码输出、硬解和 GPU 导入三个环节。Mac 完整色度采集、Windows NVENC/AYUV、FFmpeg 解码 profile、颜色与依赖分析共同扩展，失败后本次连接保持 4:2:0，避免振荡。

## 关联笔记审计

- [uulan 研究](2026-12-08-uulan-research.md)：部分重叠，持有固定源码与测量证据；本篇接管已批准的实施约束。
- [媒体链路](../../implemented/architecture/2026-12-05-uu-media-pipeline.md)：部分重叠，保留 GPU 租约/计时/参考链决定，本次扩展此前排除的 4:4:4。
- [网络控制](../../implemented/architecture/2026-12-05-uu-network-control.md)：部分重叠，保留预算和期限，本次增加帧尾并升级协议。
- [Mac 原生后端](../../proposed/architecture/2026-12-05-native-metal-cleanup.md)：部分重叠，本次替换逐帧强制等待，但保留资源和主线程生命周期。
- 输入、Metal 呈现/关闭修复及构建/恢复测试笔记：无关，约束仍有效，无需吸收、删除或归档。

## Alternatives considered

- 保留 v3 并增加可选能力位：便于渐进升级，但用户明确选择双方升级；使用 v4 简化实际格式和恢复契约。
- 单帧同步完成编码：生命周期简单，但阻止 HEVC 流水化；改为有界异步，普通 H.264 保留必要的完成等待。
- 文件复制立即下载：实现简单，但复制就占用带宽和磁盘；选择延迟读取，并为大批次提供显式保存。
- 直接调用 `offer_paths` 可以复用普通复制的整个流程，但会把拖入一个窗口的文件名和读取权限发给其他连接。
- 对异常锁调用 `into_inner()` 可以继续执行，但无法确认前一次发布是否只更新了一部分状态。文件拖入返回错误，图片分片改用注册时的运行时句柄，避免首次异常；不绕过互斥锁的异常标记。
- 发送清单后由主控模拟粘贴键可以兼容旧被控端，但 OLE 异步发布可能晚于按键，造成远端粘贴上一份内容。由被控端在发布成功后执行一次粘贴可以校验对象归属。
- 只增加 4:4:4 UI 开关：表面改动小，不能证明像素和硬解支持；端到端探测后才声明能力。

## Testing

Apple Silicon 的 `native_image_workers_keep_the_clipboard_available_for_file_drops` 从没有 Tokio 上下文的普通线程发送多分片 PNG，再恢复文件通道并提交文件。原代码在图片发送时报 `there is no reactor running`；修复后两次图片的字节与原 PNG 完全一致，文件只提交一次。`file_drop_reports_poisoned_publication_without_sending` 模拟已异常的发布锁，确认提交返回错误且不调用发布回调。Mac 的 `cargo test --release --locked -p vnt-host --lib clipboard::` 共 10 项通过，包含现有文件流传输、仅观看与关闭同步的限制、清单失效及粘贴回执。

Mac NV12/面积缩放、有界异步输出与独立唤醒已接入；真实 VideoToolbox H.264/HEVC 合成像素测试通过尾帧、双在途和立即关闭。低延迟 H.264 创建成功但 UsingHardware 属性返回 -12900 时回退普通实时硬件会话，不把不可确认能力上报为可用。

协议现为 v4/VN4D。固定 39 字节帧尾标记带完整路由与编码 epoch；修复缓存只重复已发送完成帧，每 10ms 重复至 150ms 缓存到期，仍使用共享 wire 预算且不增加冗余额度。UDP 集成测试将丢包、FEC、屏幕路由与静止尾帧组合放在一个测试任务内顺序执行，恢复窗口采用协议允许的 50ms 上限，避免并行套件争抢本机回环 socket 时把调度延迟误判成恢复失败。

运行时编码状态通过 v4 可选 tag 10 往返，缺省状态和已知状态均有协议/客户端测试；旧版 v4 的其他字段编号不变。Windows 端 host/client/proto 单测通过，浏览器端按流代次接纳编码器状态并通过 264 项前端测试。具体 Windows 原生 QSV 选择结果见[媒体链路](2026-12-05-uu-media-pipeline.md)。

Mac 来源使用 dev/ino/mtime/size 校验与逐组件 no-follow 读取。接收在私有临时目录完成，另存为以独占 rename 避免覆盖。`scripts/test-macos-native.sh` 在独立粘贴板上取完两个文件 URL 后验证缓存仍存活，换主后验证释放一次。修复前，最后一个 URL 交付时提供器已经销毁，接收应用读取两个路径均得到 ENOENT。`clipboard::macos_tests` 覆盖多会话隔离、按需读取、旧端手动粘贴和通道代次失效。

4:4:4 已贯通能力探测、协商、采集、编码、解码、GPU 导入及可靠降级。真实 Mac 硬件测试验证 SPS 的 4:4:4/8-bit、软硬解颜色一致、旧 epoch 请求无效、新 epoch 重建为 4:2:0；接收端对错误像素格式仅发送一次带路由和 epoch 的降级请求，收到新配置后恢复。采集 EOF 仍保留队列中的末帧，并等待在途编码输出；取消立即退出。

本机工作区（Tauri 与单独吞吐用例除外）545 项测试、Tauri 26 项测试、前端 257 项测试以及 Clippy、前端构建通过。独立关键帧吞吐回归基线 30.5fps、重复关键帧请求期间 29.5fps。合成画面收流测试在本机先验证 H.264/HEVC × TCP/UDP/UDP+FEC 六种组合，逐帧核对路由、配置与关键帧 SPS。上述结果不代表与旧版相比的性能增益，也不代表真实屏幕显示延迟。

Windows 10.1.1.104 为 Windows 10 IoT LTSC 19044、Intel Iris Plus 655。隔离用户目录内的 Rust 1.100.1、VS 18.9.2 和标准 Windows SDK 成功编译全部工作区测试目标；FFmpeg 的 HEVC Range Extensions 补丁参与实际构建。交互桌面运行工作区（Tauri 与单独吞吐用例除外）675 项、Tauri 44 项测试通过，单独吞吐回归为 11.5fps/12fps。SSH 非交互桌面不能替代 DXGI/窗口测试，后者通过一次性手动任务运行；任务不含周期触发器。

Windows 真实探测确认 H.264/HEVC 4:2:0 硬解与 GPU 导入可用，HEVC 4:4:4 硬解不可用。错误 4:4:4 配置仅触发一次对应 epoch 的降级，新 4:2:0 配置恢复；D3D11 呈现、缩放、暂停/释放测试通过。没有 NVIDIA 设备，因此 NVENC 4:4:4 和 Windows HEVC 4:4:4 硬解只完成编译与不支持时的回退验证，不能标为设备验收通过。

`src-tauri/tests/lan_video.rs` 是显式忽略的双机测试：使用合成像素和空剪贴板写入器，仅收流、不注入输入；由 `VNT_LAN_HOST`、`VNT_LAN_PORT`、`VNT_LAN_PASSWORD` 指定一次性测试端，主机最多存活 120 秒。Mac（10.1.1.109）与 Windows 双向 H.264/HEVC × TCP/UDP/UDP+FEC 共 12 种组合均通过，每种至少接收 30 帧且含关键帧，验证配置先于视频、路由/代次、载荷长度和 HEVC SPS 格式。双方最终协商 4:2:0；Mac 本机六组合另验证可用的 4:4:4。此测试不测网络画面的原生显示延迟。

首轮 Mac→Windows HEVC+FEC 在并行构建时超时；结束重负载后按原 12 秒上限复跑通过，原因尚未唯一定位。Windows 初次编译耗尽磁盘，清理本次测试的增量缓存和调试符号后恢复；吞吐初测 9.5fps 的基线未达断言，单独复跑通过，未放宽门槛。Windows 剪贴板测试收集器原本把新增 offer 事件误当传输进度，已按事件名过滤后验证；生产事件保持完整。

主要复现入口：`cargo test --workspace --exclude vnt-remote --locked -- --skip server::managed_session_tests::keyframe_refresh_preserves_single_screen_throughput`、`cargo test -p vnt-remote --lib --locked`、`cargo test -p vnt-remote --test lan_video -- --ignored --exact lan_negotiation_and_video --nocapture`。Mac 日志保留在 `/tmp/vnt-uulan-*.log`，Windows 日志保留在 `C:\Users\waken\codex-tests\vnt-remote-20261208`；前端测试、格式、静态分析与构建、Rust Clippy（所有目标、拒绝警告）、笔记三项门禁通过。

## Consequences

拖放只更新用户选择的连接。粘贴回执确认系统已收到粘贴动作，文件通道另行报告读取结果。接收应用开始读取的时间由系统决定，Mac 在清单有效期内为重复粘贴保留已下载的临时文件。

异步输出允许编码完成独立推进，帧尾信号覆盖静止画面丢包，文件按需下载减少无用传输，4:4:4 仅在真实能力满足时启用。协议 v4 要求控制与被控两端同时升级，v3 被明确拒绝。

异步回调、GPU 池和剪贴板提供器增加生命周期维护面；硬件能力不能按系统名推断。Mac 4:4:4 profile 使用运行时探测，失败回退。Finder 直接粘贴单批限制 1GiB，大批次走另存为；多根另存为逐根提交，后续根失败时保留已完成目标，未完成临时内容清理。

当前证据没有覆盖 NVIDIA 4:4:4 硬件、跨公网长时间会话和物理屏幕延迟，不能宣称达到 uulan 的公开性能数据。后续新增硬件或系统版本时，重新运行真实格式/导入/降级测试；性能比较须在相同设备和场景保留分阶段原始测量。
