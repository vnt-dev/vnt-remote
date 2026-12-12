# Agent Note: 独立色度采样与 HDR 视频契约

Status: implemented

本机高帧率基线的同步阻塞与对照修复见[主机吞吐修复](../bug-fix/2026-12-08-macos-host-throughput.md)；本篇继续持有色度/HDR 能力和帧率参数范围。

## Problem

用户要求 4:2:0/4:4:4 成为独立参数，并支持 HDR。此前清晰模式决定完整色度，10-bit 解码纹理仍经过 SDR 着色和 8-bit 呈现；只增加开关会丢失高光并产生错误颜色。

## Decision

色度采样独立保存为 4:2:0、4:4:4 两个选择，HDR 独立保存为开关，跟随连接和设备设置。删除流畅/清晰模式及协议字段，画质由码率与网络自适应决定。显式 4:2:0 不提升至 4:4:4；4:4:4 按实测硬件能力协商，失败保留用户选择并向界面报告实际格式和原因。

码率预设为 8、14、30 Mbps，自定义只允许 1–500 Mbps 整数；存储及握手统一用 1000 的整数倍 kbps。输入小数按最近整数取整，越界收敛到 1 或 500；客户端、服务端和设备存储拒绝不符合范围或整数步进的目标。运行时拥塞反馈与编码器调整仍用细粒度 kbps，自适应只能在用户目标内调节，弱网可降低到用户可选范围以下。

目标帧率提供 30、60、90、144 四档，采集、协议、编码和反馈上限统一为 144；实际帧率受源显示器刷新、采集、编码和带宽限制，不通过重复帧伪造目标。

主窗口初始目标为 30 Mbps、60 fps。每次选择都把码率和帧率一起保存在本机 `localStorage` 的 `vnt.videoTargets`，重开窗口时恢复，缺失或无效的字段使用默认值。启动时自动填入首台已保存设备的连接信息仍使用主窗口恢复的目标。手动选中设备应用该设备单独保存的目标，新建设备沿用主窗口当前值。设备编辑器的改动随设备保存。

HDR 传输采用 HEVC、10-bit、BT.2020 原色与非恒定亮度矩阵、ST 2084 PQ；SDR 保留 BT.709。两端能力必须经样本编码、SPS/VUI、硬解和 GPU 导入验证，采集必须保留 HDR 信息。不能满足 HDR 时协商或运行时回退 SDR，不能将 SDR 截图只贴上 HDR 标签。HDR 与完整色度的组合按独立格式能力求交集，优先保留 HDR；没有 HDR 4:4:4 能力时退到 HDR 4:2:0 并显示原因。协议新增格式 3 与独立 hevc_hdr444 编解码能力，格式 0/1/2 仍分别为 SDR 420、SDR 444、HDR 420。前端按本机实测完整格式、硬件解码开关、所选协议启用或禁用选项；远端能力在握手后求交集，保留请求偏好。

Windows 用 WGC scRGB 浮点采集，系统早于 build 20348 时保留默认采集边框，不调用不存在的边框权限接口；支持该接口的系统继续遵守权限结果。GPU 转换 PQ/BT.2020 后直接写 P010 两个平面，连接 QSV、NVENC、AMF 的 Main10 编码；实际编码输出必须保留 SPS/VUI。Mac 用 ScreenCaptureKit 的 xf44 HDR 采集与 VideoToolbox Main10/Main44410，HDR 444 编码输出为 x444；Windows NVENC 用 CUDA 接收完整三平面，QSV 查询 Y410/HEVC REXT 支持，AMF 当前公开 HEVC profile 只提供 Main/Main10，因此不宣称完整色度能力。共享采集按订阅者需求切换，SDR 硬件消费者在 GPU 做色调映射；软件消费者明确回读并映射为 BGRA。HDR 采集失败保留 SDR 生产者，等待格式切换最多两秒后降级该连接。显示使用线性浮点合成，PQ 解码与原色转换在 GPU 完成；SDR 显示器明确色调映射，不把能解码 10-bit 当成物理 HDR 屏验证。协议继续 v4，仍不兼容 v3。

主控选择仅软件编码时，被控端协商为 SDR 4:2:0，主控的硬件解码可独立启用。[会话编码方式](../feature/2026-12-11-session-encoder-mode.md)

## 关联笔记审计

- [uulan v4 接入](../../implemented/architecture/2026-12-08-uulan-v4-integration.md)：部分取代，仅替换清晰模式控制色度和 8-bit 格式边界，其异步、恢复、剪贴板与资源约束继续成立。
- [媒体链路](../../implemented/architecture/2026-12-05-uu-media-pipeline.md)：部分重叠，保留无 CPU 像素回读、资源租约、实际呈现计时约束。
- 其他网络、输入与文件笔记无关，不移动或删除。

## 编码及显示边界

扩展格式任何一次编码、解码、GPU 导入失败都关闭旧队列，以带 epoch 的可靠消息请求回退；新 SDR 420 epoch 和关键帧到达前不混用格式，失效或跨代请求不影响当前流。能力标记不能绕过运行时 SPS/VUI 检验，也不能启用软件解码伪装硬件支持。

QSV 使用 BRCParamMultiplier 表达超过 65535 kbps 的目标，避免高码率被截断。HDR 固定使用 10-bit，SDR 的颜色精度选项在 HDR 开启时禁用。浮点交换链用于保留亮度；SDR 显示器采用 203 nit 参考白和 1000 nit 白点的扩展 Reinhard 色调映射。物理显示器色彩/峰值亮度不通过软件样本推断。

Mac 原生 HDR 入口保留 `@available(macOS 15.0, *)` 检查；`vnt-macos/build.rs` 从当前编译器查询并显式链接 `libclang_rt.osx.a`，为 Rust 的 `-nodefaultlibs` 链接补齐平台版本检查函数。不能用调试测试链接成功推断 release/LTO 也可链接，构建查找不写死 Xcode 安装路径。

## Alternatives considered

- 继续让清晰模式隐含 4:4:4：操作项少，但不满足用户独立调节的要求。
- 只新增 HDR 设置和 10-bit profile：实现范围小，但没有采集色彩和显示转换会造成错误画面，必须贯通实际像素路径。
- Windows VideoProcessor 直接做 HDR 转换：复用现有缩放管线，但实测 Intel 655 驱动未通过 PQ→P010 能力检查；显式着色器和实际平面视图创建覆盖该驱动。
- 直接把 10-bit 444 D3D11 纹理登记给 NVENC：少一次 GPU 复制，但 NVENC 的 DirectX 输入接口不支持该平面格式；使用动态加载的 CUDA 驱动互操作，映射同步与资源释放均归编码器所有。
- 强制 HDR 只能配合 4:4:4：彩色小字质量好，但缩小硬件覆盖面；以格式能力求交集并明确回退。
- 将 `@available` 换成手工系统版本比较：可避开运行库链接，但丢失编译器对新 API 使用范围的检查；保留语言层能力检查并补齐原生构建依赖。

## Testing

后续使用同一动画、144 fps / 30 Mbps 请求比较 UU 会话连接与断开：VNT UDP 两轮均值 19.55 / 19.575 fps，TCP 为 19.55 / 19.60 fps；uulan 官方包两轮均值 30.77 / 31.09 fps，并自动降档。原始值、二进制身份及收流口径见 [uulan 研究记录](2026-12-08-uulan-research.md#本机下载与-uu-会话对照)。这组结果未显示 UU 会话是主要瓶颈，也不代表原生显示或硬件极限。

高帧率性能由 `src-tauri/tests/performance.rs::local_high_fps_measurement` 单独测量：release 构建、硬件 HEVC、SDR 420、30 Mbps、TCP 本机回环，分别请求 60/90/144 fps；每项预热 3 秒、采样 10 秒，报告平均与最低一秒收流帧率。真实主屏连续动画与 1080p 合成来源分开记录；结果覆盖采集或合成来源、编码、收流，不包含解码或实际显示。Mac 直接运行 Cargo 时设置 `MACOSX_DEPLOYMENT_TARGET=14.0`，与开发、打包及 CI 脚本一致；配置目标值或单次高帧率参数编码通过不能作为持续帧率证据。复现参数见[视频性能验证](../../../../docs/performance.md)。

2026-12-08 当前 Mac 为 M1 Pro、120 Hz 内置屏，逻辑桌面 1800×1169、实际采集 3600×2338；测试动画的 DisplayLink 观测约 119 次/秒，UU 远程服务同时运行，测试期间没有并行构建。真实主屏 HEVC 在 30 Mbps、60/90/144 fps 请求下分别得到 16.7/19.5/20.0 fps；144 请求、100 Mbps 下 HEVC/H.264 为 19.53/19.93 fps，最低一秒为 18/19。1080p 高变化合成源 HEVC 在 30 Mbps 三档分别为 40.0/41.4/51.0 fps，最高均值样本的最低一秒为 38；100 Mbps、144 请求时 HEVC/H.264 为 45.33/37.8 fps，未达到 90 或 144 实际收流。全部十项无 500ms 收流超时或重连；不能据此排除几十毫秒抖动。原始日志与条件保存在 `target/local-fps-20261208/results.json` 及同目录文本，这些短时样本只代表当前并发环境，不是硬件极限或旧版对照。真实桌面约 20 fps 时载荷仅约 2.5–4.2 Mbps，提高码率未消除瓶颈，仍需分阶段分析采集/编码调度。release/LTO 首次暴露平台版本运行库缺失，显式链接后正式构建及这十项实际运行均通过。

确定性测试覆盖独立参数保存、设备编辑、重连、协议协商、格式能力缺失、禁止未声明格式、144 fps 与 1–500 Mbps 整数目标。前端 261 项测试、类型检查、构建与 ESLint 通过；浏览器验证 8/14/30 Mbps 菜单、0.1 归一到 1、14.5 取整为 15、空输入恢复、501 归一到 500，以及 HDR 和 4:4:4 同时保留。输入在 change、失焦与 Enter 提交时归一，避免不同 WebView 的 change 触发差异。目标码率验证覆盖 1 和 500 两端、全部整数档位、小数 Mbps 及越界值；运行时码率校验保留细粒度范围。

Mac 工作区（Tauri 与独立吞吐测试除外）548 项、Tauri 26 项测试通过；最后的 host 改动另跑 12 项会话回归。11 项实际原生视频测试通过，包含 HDR 采集切换、共享源的 HDR/SDR 硬件编码与显式 CPU 色调映射、Main10 元数据、0–1000 nit 合成样本高光映射、软硬解颜色一致，以及错误扩展格式仅请求一次带 epoch 的降级。144 fps 是编码参数验收，未宣称物理屏幕或网络持续达到该帧率。

Windows 10.1.1.104（Windows 10 IoT LTSC 19044、Intel Iris Plus 655）交互桌面运行工作区 678 项、Tauri 44 项测试通过。真实 QSV Main10 144 fps 参数编码、P010 硬解与 GPU 导入、高光映射、扩展格式降级、HDR/SDR 原生窗口切换通过。真实采集测试暴露 build 19044 不具备边框控制接口；按能力判断后，HDR 采集、共享 SDR 转换、显式回读和返回 SDR 均通过。原生窗口用例提交 108 帧；此计数不代表屏幕扫描输出帧率。

`src-tauri/tests/lan_video.rs` 扩展为四组独立参数 × TCP/UDP/UDP+FEC：H.264/SDR/420/30、HEVC/SDR/444/60、HEVC/HDR/420/90、HEVC/HDR/444/144。每组至少接收 30 帧及关键帧，验证配置先于视频、路由/代次、SPS 与 VUI；`VNT_EXPECT_HDR=1` 同时约束握手和每次流配置为 HDR，防止首帧后静默降级被漏检。使用合成像素，不采集或保存用户屏幕，不注入输入。

Mac 本机 12 组、Mac→Windows 12 组和 Windows→Mac 12 组严格 HDR 收流测试全部通过；Windows 不支持 HEVC 4:4:4 编解码，SDR 444 请求按能力回退 420，HDR 请求保留 Main10 420。两端测试使用 320×240 合成画面与 2 Mbps 目标，不代表 4K、高码率或实际显示延迟验收。

复现入口：`cargo test --workspace --exclude vnt-remote --locked -- --skip server::managed_session_tests::keyframe_refresh_preserves_single_screen_throughput`、`cargo test -p vnt-remote --lib --locked`、`cargo test -p vnt-render --lib -- --ignored --nocapture --test-threads=1`、`cargo test -p vnt-remote --test lan_video -- --ignored --exact lan_negotiation_and_video --nocapture`。Windows 采集和窗口测试必须在交互桌面运行；仅 SSH 会话不满足桌面访问条件。

HDR 444 新增验证：Mac 真机生成的 192×128 合成样本由 ffprobe 独立确认为 HEVC REXT、yuv444p10le、limited-range、PQ/BT.2020；硬解、GPU 导入、0–1000 nit 灰阶和逐像素红蓝条纹通过，软硬解映射差异低于测试界限。真实 HDR 采集经 Main44410 硬编、硬解和 GPU 导入通过。12 项原生视频测试、144 fps 参数编码、完整 HDR 444 会话中的旧 epoch 拒绝与有效降级通过；本机 12 组传输严格要求 HDR 444 请求得到格式 3，三种传输均收到至少 30 帧和正确 SPS/VUI。前端 262 项测试、类型构建、ESLint 通过，选项测试明确拒绝用两个部分能力推导组合支持。协议、客户端和编码器单测 134 项、host 73 项、Tauri 26 项通过；Clippy 全目标无警告。

复现新增格式：`cargo test -p vnt-codec --lib hevc_hdr444_hardware -- --ignored --nocapture`、`cargo test -p vnt-render --lib hdr444_preserves -- --ignored --nocapture`、`cargo test -p vnt-host --lib hdr444_negotiation -- --ignored --nocapture`；本机 LAN 加 `VNT_EXPECT_HDR444=1`，防止静默降至 420。Windows 新增验证中，协议/客户端/编码器 164 项测试通过；交互桌面的硬解能力、高光、逐像素色度、错误格式降级、真实 HDR 采集及共享 SDR、HDR/SDR 原生窗口呈现均通过，含 HDR 444 软件样本共提交 120 帧；不支持 HDR 444 的设备仍运行软件样本以检验颜色，但生产能力位只认硬解。新增能力后的 Mac→Windows、Windows→Mac 各 12 组严格 HDR 收流重新通过；Intel 655 的 QSV HDR 444 查询返回不支持，服务端/客户端均按能力协商到 HDR 420，且每次流配置都保留 HDR。临时防火墙规则、合成主机和交互测试任务在完成后清理。Windows 固定 SDK 补丁按 recipe 9 构建；旧补丁和新扩展均验证连续应用两次不重复修改。

## Consequences

用户分别控制色度、HDR、目标帧率和码率，实际协商结果与回退原因可见，网络自适应不越过用户目标。HDR 关闭的会话可以共享 HDR 采集源，不污染 SDR 消费者的颜色；浮点输出与色调映射增加 GPU 色彩维护成本。

HDR 格式覆盖 HEVC Main10 4:2:0 与 Main44410 4:4:4，两种能力独立探测。不能用 SDR 444 与 HDR 420 的两个能力位推导 HDR 444。请求 HDR 444 时，只有独立样本通过两端完整路径才启用；否则优先 HDR 420，继续保留用户偏好和显示回退原因。Mac 使用 x444，Windows NVENC 使用 D3D11 的三平面 R16 纹理经 CUDA 互操作转入 YUV444_10BIT；QSV 查询 Y410 与 REXT 参数并核对初始化回读；D3D11VA 使用 Main10_444 GUID 与 Y410，按 SPS 位深选择对应 GUID，Metal 和 D3D 着色器分别保留完整色度。CUDA 增加一次 GPU 内复制和上下文/映射租约；动态加载驱动，不要求用户安装 CUDA 开发工具。

物理 HDR 显示器的峰值亮度和色彩仍需显示器验收；已有样本验证证明像素转换和元数据正确，不证明屏幕亮度。Windows 测试机只有 Intel Iris Plus 655，HDR 444 硬解探测为 false，组合选项禁用，连接保留 HDR 420。NVENC/CUDA HDR 444 与较新 QSV HDR 444 路径已完成 Windows 编译，但缺少对应硬件的正向验收；不能把当前 Intel 的回退测试表述为这些硬件测试通过。AMF HDR 420 同样缺少 AMD 真机验收。500 Mbps 是用户目标上限；未测得 500 Mbps 实际网络吞吐，也未承诺 4K 144 fps。协议继续 v4，连接双方需要同步升级。
