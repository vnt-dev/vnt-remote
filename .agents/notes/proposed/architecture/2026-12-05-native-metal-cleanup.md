# Agent Note: 原生 Metal 媒体链路与双平台旧实现清理

Status: proposed

用户选择的 Mac 启动权限快照与取消运行中锁屏查询见[主机吞吐修复](../../implemented/bug-fix/2026-12-08-macos-host-throughput.md)；原有应用身份、授权提示及采集失败处理继续适用。

用户批准的协议 v4、Mac 异步媒体、文件剪贴板和 4:4:4 接入由 [uulan v4 实施](../../implemented/architecture/2026-12-08-uulan-v4-integration.md) 持有；本篇未被替代的约束继续有效。

## Problem

macOS 采集与编码间的 CPU BGRA 复制和多层纹理导入增加同步成本，两套渲染抽象也增加生命周期和恢复分支。用户要求 macOS 同步 Windows 的低延迟机制，并明确授权删除两端旧实现。

## Proposal

两端共用 Rust 原生渲染接口，Windows 使用 D3D11，macOS 使用 Metal。删除 wgpu、WGSL 和仅服务旧实现的构建补丁；保留同格式软解及 MF 等有效回退，使它们通过同一原生显示接口工作。

Metal 使用四槽独立纹理池隔离解码参考帧，单个未完成展示提交，获得 drawable 后选择最新帧。CAMetalLayer 使用三张 drawable 隔离合成器交接，资源数量不等于允许应用积压多帧。配置决定与双表面对照由[三表面交接](../../implemented/bug-fix/2026-12-06-metal-drawable-pool.md)持有。GPU 完成时间不能报告为屏幕实际显示时间。

ScreenCaptureKit 保存有界原生 CVPixelBuffer 引用，VideoToolbox 接收 GPU 裁剪、缩放和颜色转换结果。重配结果区分热应用和重建，能力探测必须编码样本。共享协议、输入租约、网络预算与音频独立调度继续使用现有实现。

uulan 的直接 NV12 采集、Metal 缩小与 HEVC 异步提交候选由[源码研究](../../implemented/architecture/2026-12-08-uulan-research.md)持有，后续实验需保留本篇资源租约和验收边界。

## 实现状态与验证

macOS 本地验证按显式 `NINJA`、系统 PATH、受管工具目录内可执行文件发现的顺序定位 Ninja，并通过 `NINJA` 传给 Meson；不假定 wheel 的可执行文件安装目录。候选不唯一或显式配置不可执行时直接报错，避免误用工具。macOS Tauri 配置使用 `python3`，与本地构建文档及 CI 一致，不依赖系统存在 `python` 别名。实际构建用于验证这两个入口，原始日志保存在 `target/macos-validation-20261206/`。

Windows SDK 的 MSVC 与 MSYS2 工具优先级由[构建工具顺序](../../implemented/bug-fix/2026-12-07-windows-sdk-tool-order.md)持有，Ninja 发现规则继续适用。

源码已切换为共用 Rust `gpu.rs`、Windows `d3d11.cpp` 和 macOS `metal.mm`。Windows 旧 D3D12/wgpu 接口、Mac wgpu 导入器、WGSL 和仅由旧渲染器使用的 Cargo 依赖已删除。D3D11/Metal 解码导入均释放原解码 AVFrame，复制任务独立保持原图引用直至 GPU 完成。

macOS `media.mm` 接管采集复制和编码。ScreenCaptureKit 系统帧先复制到最多四个应用 CVPixelBuffer，慢消费者占满时丢弃新展示候选；不会无限保留系统缓冲。编码器复用有界 NV12 池和 CPU 兼容上传纹理；帧率调度继续在原始帧侧完成。码率设置返回成功才标为 Applied；画质属性拒绝时能力及 Rebuilt 结果均为 false，不能缓存为已应用。GPU 转换的等待上限为 5 秒，异常实例不再复用。GPU 时间与 CPU 观测时间保持区分。

Windows 全工作区 check/Clippy 通过，前端 254 项测试、lint、构建和格式检查通过。采集 34 项、编码 46 项、主机 154 项批量通过；主机吞吐项批量运行基线不足，独立运行不修改阈值后通过（基线 12.5fps、重复关键帧请求 14fps）。原生渲染 7 项通过；桌面颜色采样项暴露边缘附近小范围平坦判定问题，改为以输出像素为单位检查 17×17 邻域后通过，24 级颜色容差保持不变。失败和复核日志均保留在 `.cache/uu-low-latency/native-cleanup-*.log`。采样修复只改变测试选择，不据此声称编码色差全部解决。基准报告增加运行标识，避免重复运行覆盖先前原始结果。

Windows 便携包和安装包均已构建；便携包内运行库启动及原配置不变检查通过。安装包 EXE 仅有 Tauri 将 UNK 改为 NSS 的 3 个标记字节不同，其余逐字节一致；服务、DLL 和许可证哈希通过。没有运行安装器，详见[交付身份](../../../../docs/native-cleanup-20261205.json)。2026-12-06 的 Apple M1 Pro / macOS 27.2.1 上，目标编译、Clippy、11 项原生渲染测试、1 项真实采集与 GPU 编码测试、3 项采集生命周期测试通过；H.264/HEVC 码率重配返回 Applied。工作区 527 项及应用库 26 项串行测试通过，默认并行运行的端口释放、RTX 和 RTT 三项时序失败单独保留。具体环境、命令和结果见[macOS 本机验证](../../../../docs/macos-validation-20261206.md)。完整屏幕呈现、双机交互及长期资源验收仍有缺口，本笔记继续保留 proposed。新增 `scripts/test-macos-native.sh` 与原生测试覆盖采集租约、GPU 编码、码率重配、颜色和解码池恢复；常规 CI 只运行无需权限的编译与测试，硬件测试必须显式执行。

Mac 被控仍输出画面内光标，Mac 主控支持协议光标合成；不调用私有全局光标形状 API。Mac 相对输入复用 Pointer Lock 的累计位移，Windows 保留 Raw Input。原有音频队列、控制租约及其他业务能力未新增第二套实现。

实现参考 Apple 的 [drawable 池数量约束](https://developer.apple.com/documentation/quartzcore/cametallayer/maximumdrawablecount)、[drawable 获取与超时](https://developer.apple.com/documentation/quartzcore/cametallayer/nextdrawable%28%29) 和 [编码速度提示属性](https://developer.apple.com/documentation/videotoolbox/kvtcompressionpropertykey_prioritizeencodingspeedoverquality)。drawable 池为 2；最初要求应用同时等待 GPU 完成及呈现回调，用 250ms 兜底避免遮挡时永久停住。该规则的呈现回调部分被[Metal 提交修复](../../implemented/bug-fix/2026-12-06-metal-present-pacing.md)取代：实际窗口的回调滞后造成低提交率，新决定由该篇持有。GPU 完成与呈现回调均不被伪报为物理扫描显示时间。

双 drawable 配置随后由[三表面交接](../../implemented/bug-fix/2026-12-06-metal-drawable-pool.md)取代，继续保留同步呈现和单个 GPU 未完成提交。macOS 主线程不再同步等待展示线程退出，后台停止后再移除视图和排队销毁窗口，见[窗口关闭生命周期](../../implemented/bug-fix/2026-12-06-macos-window-close.md)。原先失败样本保留，不以源码修复代替完整应用复验。

macOS 便携包把 dylib 放在 `Contents/Frameworks`，许可证和构建配方放在 `Contents/Resources/licenses`；签名从 dylib 到应用包逐层完成。资源不能与动态库混放，否则 codesign 会把带 shebang 的配方文件按嵌套代码检查。真实打包和回归测试共同验证该边界。真实桌面测试从枚举结果选择主显示器 ID，不假设 macOS 显示器编号为 0。

[macOS DMG 打包](../../implemented/process/2026-12-09-macos-dmg.md)在运行库暂存和签名验证后将该应用封装为 DMG 和 ZIP。

桌面就绪且没有显式原因时，状态原因保持为空；只有不可用时才回退“等待画面”。否则标题栏会在实际视频已显示后继续误报等待。暂停、恢复以及显式提示的前端回归覆盖该边界。

Mac 便携 ZIP 解压后启动、严格签名及包内 FFmpeg 动态库加载验证通过。合成 H.264 视频经 VideoToolbox 硬解可见，早期关闭窗口能返回主界面；配置文件哈希前后相同。首轮无音频纯 TCP 的 38 个日志样本中，解码为 26–30 fps，提交仅 4–16 fps，大量已解码帧被替换；后续诊断确认呈现回调等待阻塞提交。修复及正常事件循环下的前后对比由[Metal 提交修复](../../implemented/bug-fix/2026-12-06-metal-present-pacing.md)持有；不能把离屏回归或可见画面当作完整显示验收。60 fps 硬件编解码一轮达到 59.90 fps，首轮最终包复测纯 TCP / 混合传输仅 52.28 / 55.15 fps，并出现全屏恢复停顿及关闭时一次 WebKit 主线程崩溃，保留原始失败。后续三张 drawable、后台关闭及[输入锁顺序修复](../../implemented/bug-fix/2026-12-06-macos-input-lock.md)后的完整包固定 60 秒提交率为 59.98 / 59.82 fps，10 次全屏往返、12 次关闭及正常退出通过。具体包身份、失败与复验记录由[macOS 本机验证](../../../../docs/macos-validation-20261206.md)持有；双机、物理显示及长期验收仍有缺口。用户反馈测试音后，后续测试关闭音频；真实系统声音未验收。

## 关联约束

[媒体笔记](../../implemented/architecture/2026-12-05-uu-media-pipeline.md)统一持有模块归属、GPU 资源、透明 WebView、最新帧、有界队列和参考链恢复约束；[网络控制](../../implemented/architecture/2026-12-05-uu-network-control.md)与[输入光标](../../implemented/feature/2026-12-05-uu-input-cursor.md)持有共享契约。旧渲染及调度笔记的有效约束已合入这三篇，淘汰方案与过时报告按用户要求删除。

## Alternatives considered

- 保留 macOS wgpu：共享着色器和成熟封装降低原生代码成本；用户选择统一原生后端，减少多层导入与同步。
- 只换显示、不改采集编码：变更较小，但仍有每帧 CPU 回读和 BGRA 复制，不能满足同步优化要求。
- 继续枚举 Ninja 的已知安装目录：改动小，但 wheel 布局变化会再次失效；采用环境配置、PATH 与受管目录发现。
- 为许可证配方增加代码签名：能绕过当前报错，但会把说明资源当成运行代码维护；按应用包资源归属放入 Resources。
- 删除所有回退：代码最少，但损失硬件不可用时的连接能力；保留仍由新链路使用的回退，删除失去调用者的路径。

## Acceptance criteria

运行路径、Cargo 依赖和构建脚本不再使用 wgpu/D3D12；共享颜色、裁剪、光标及生命周期测试继续通过。Windows Rust、Clippy、前端和原生渲染检查通过。macOS CI 包含构建及原生测试，真实 Mac 的编译、显示、GPU 采集编码与热重配必须单独记录，缺少设备时保持待验收。

## Risks

Metal drawable、命令回调及 CVPixelBuffer 生命周期需要独立保护；显示不可用时不能无限保留解码参考。Mac 已有目标编译、硬件回归及可见合成画面结果，呈现回调造成的低提交率有独立修复与回归；双机或实际输入到显示仍待验收。最终 macOS 包身份记录在本机验证报告中，历史 Windows 包不包含本轮共享前端和打包脚本改动；跨平台交付需重新构建验证。
