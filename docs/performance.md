# 视频性能验证

## 当前管线

采集源将 `Arc<CapturedFrame>` 直接发布到各订阅。每个订阅只保留一个未读帧，覆盖计入原始帧替换；按帧率过滤不计丢帧。采集按最高订阅帧率运行，最后一个订阅取消时中断等待。发布不等待编码或网络，慢会话不会阻塞其他会话。

原生生产者最多保留一个已发布帧作为复用候选，只有独占所有权时才复用像素分配；读取者仍持有时另行分配。采集结束释放候选帧。每个编码器保留必要的像素转换/缩放缓冲，媒体队列、重组窗口、重传缓存和恢复快照均有界。

背压位于编码前；已编码队列保持参考链顺序。TCP 媒体生产与控制/文件通道独立，UDP 在发送容量可用时推进。网络序号在实际开始发送时分配，部分发送消耗序号，本地尚未发送的原始帧替换不算网络丢失。发送以绝对字节期限节奏推进，限制空闲信用。

关键帧请求受节流约束，节流期间继续编码普通参考帧。解码器恢复同时考虑实际等待时间和媒体时间跨度，单纯的时间戳跳跃不等于解码器卡死。多屏各自有帧率与码率预算，总带宽应按所有已打开流计算。

TCP 输出等待可参与拥塞判断；UDP 容量等待包含正常节奏控制，其质量调整依赖接收端反馈。原始帧替换、编码耗时和网络丢包分别统计，不能互相替代。

## 自动检查

```sh
cargo test -p vnt-proto -p vnt-net
cargo test -p vnt-capture --lib
cargo test -p vnt-host --lib
cargo test -p vnt-codec --lib
cargo test -p vnt-remote --lib
npm test
npm run build
npm run lint
```

针对性验证：

```sh
cargo test -p vnt-host --lib multiscreen --locked
cargo test -p vnt-net --lib multiscreen --locked
npm test -- useRemoteDecoder
cargo test -p vnt-remote --release --test adaptive_link -- --nocapture --test-threads=1
```

弱网中继测试验证丢包后的降码率/帧率及同一会话恢复。单元测试覆盖发送节奏、关键帧突发、部分发送取消、序号回绕、参考依赖和媒体背压下的独立控制消息。

## 吞吐基准

在固定配置的机器上逐项执行。关键帧请求基准对照两段实际收流 FPS。UDP 基准测量交替大小的帧与关键帧突发下的吞吐、帧序和完整性。日常 CI 检查关键帧刷新和会话连续性、发送节奏及分片重组。

```sh
cargo test --release -p vnt-host --lib --locked server::managed_session_tests::keyframe_refresh_preserves_single_screen_throughput -- --ignored --exact --nocapture --test-threads=1
cargo test --release -p vnt-net --lib --locked udp::tests::sustained_alternating_frames_with_idr_bursts_keep_full_rate_without_loss -- --ignored --exact --nocapture --test-threads=1
```

## 交互与长时间测试

硬件编码、真实抓屏与进程私有内存测量主要在 Windows 交互桌面执行。一次只运行一个编码/捕获基准，保持桌面解锁和相同的移动内容，关闭其他占用编码器的测试或构建。

```powershell
# 自带移动棋盘窗口，测量真实主屏采集与硬件 H.264
cargo run --release -p vnt-codec --example motion_encode -- 300

# 独立测量 4K QSV：先取一张真实 GPU 纹理，之后重复送入编码器；不计抓屏等待、网络、解码或呈现
cargo run --release -p vnt-codec --example qsv_4k_bench -- 600 60 hevc 30000

# 确定性 4K、真实编解码与回环传输
cargo test -p vnt-remote --release --test performance synthetic_4k_tcp_and_hybrid_keep_comparable_throughput -- --ignored --exact --nocapture --test-threads=1

# 真实桌面 TCP / 混合模式
cargo test -p vnt-remote --release --test performance desktop_tcp_and_hybrid_keep_comparable_throughput -- --ignored --exact --nocapture --test-threads=1

# 十次连接/断开，观察会话清理与内存回落
cargo test -p vnt-remote --release --test performance ten_reconnections_release_each_session -- --ignored --exact --nocapture --test-threads=1

# 多编码器、多码率的采集 → 编码 → 传输矩阵
$env:BENCH_OUT='target/throughput-matrix.txt'
cargo test -p vnt-remote --release --test performance throughput_matrix -- --ignored --exact --nocapture --test-threads=1
```

`qsv_4k_bench` 要求 Windows 交互桌面、主显示器为 3840×2160 和硬件编码，输入是主显示器的真实 GPU 纹理。它会先排除 30 帧预热，再报告 600 帧的顺序提交吞吐、编码耗时及 transfer/transform/codec 分段分位；`AsyncDepth=1` 与生产编码器保持一致。该基准只回答编码器在当前低延迟单在途帧约束下能否达到目标，不代表整条采集、发送或显示链路的帧率。

4K TCP / 混合模式各预热 5 秒、采样 60 秒，以 30 FPS / 8000 kbps 比较桥接吞吐；混合模式要求达到 TCP 的 90%。十次连接交替使用 4K 与 1080p 缩放，断开后等待驱动清理再采样内存，最终三次采样应回到预热后低点的 64 MiB 范围内。

`throughput_matrix` 使用确定性来源，各项预热 3 秒、采样 6 秒，按 100 ms 采样同一进程内服务端、主控及视频桥的私有内存。记录在窗口内的中位值与断开两秒后的空闲值。低码率行会主动触及发送预算，帧率下降不应直接归因于采集或编码故障。

## 原生 HEVC 运动测试

`native_hevc_motion_matrix` 使用主屏与自带移动窗口，经硬件 HEVC、真实 TCP/混合传输交付至本地 WebSocket 桥。

```powershell
$env:HEVC_BENCH_FPS='30,60'
$env:HEVC_BENCH_KBPS='16000'
$env:HEVC_BENCH_SECONDS='45'
$env:BENCH_OUT='target/hevc-motion.txt'
cargo test --release -p vnt-remote --test performance native_hevc_motion_matrix -- --ignored --exact --nocapture --test-threads=1
```

记录实际桥接 FPS、最小一秒 FPS、帧间隔 p95/最大值、停顿、已应用参数及私有内存。`relative_jitter_p95` 是接收时间与 PTS 偏移减去最小值后的变化，只测变化的队列延迟，不是绝对端到端延迟。报告硬件、分辨率、刷新率和具体构建，重复运行后评估差异。

## 本机高帧率测量

`local_high_fps_measurement` 在 release 构建下依次测量 60、90、144 fps 目标，使用 SDR 4:2:0、硬件编码和本地回环。`LOCAL_FPS_TRANSPORT=tcp|udp` 选择可靠 TCP 或 Hybrid 视频 UDP，默认 TCP。默认以 1920×1080 合成运动画面测量编码与传输能力；`LOCAL_FPS_SOURCE=desktop` 改用真实主屏，必须保持连续动画。真实采集和合成来源分开报告，不能用合成结果代替屏幕采集能力。

```sh
LOCAL_FPS_SOURCE=1920x1080 LOCAL_FPS_TARGETS=60,90,144 \
LOCAL_FPS_CODEC=hevc LOCAL_FPS_KBPS=30000 LOCAL_FPS_SECONDS=10 \
BENCH_OUT=target/local-high-fps.txt \
cargo test --release -p vnt-remote --test performance local_high_fps_measurement -- --ignored --exact --nocapture --test-threads=1
```

`LOCAL_FPS_RECEIVER=ws|native` 选择测试用 WebSocket 桥或生产 `MediaSink` 接收接口，默认 `ws`；两种方式均只计收到的压缩帧，不解码/显示。原生队列上限 16，溢出直接使测试失败。逐秒计数输出为 `LOCAL_FPS_BUCKETS`，编码阶段耗时取提交到回调完成，不能把异步提交函数的执行时间当成编码时间。

macOS 直接执行 Cargo 时需要设置 `MACOSX_DEPLOYMENT_TARGET=14.0`，与项目的开发、打包和 CI 脚本保持一致。

每项预热 3 秒、默认采样 10 秒，输出平均和最低一秒收流帧率、帧间隔及停顿。结果仅覆盖来源→编码→本地收流，不包含解码或显示；目标 144 fps 是测试输入，最高稳定帧率必须从实际采样得出。更长验收可将 `LOCAL_FPS_SECONDS` 设为 30–120；测量时不并行运行编译或其他媒体基准。

## 与 uulan 及 UU 连接状态的对照

2026-12-08 在同一台 M1 Pro 上对照 uulan 官方 v0.4.0 与本项目修复前 release 构建。真实采集为 3600×2338，SDR 4:2:0、HEVC 硬编，均请求 144 fps / 30 Mbps；同一动画窗口的更新约 119 次/秒。两组都顺序运行 uulan UDP、VNT UDP、VNT TCP、VNT UDP、uulan UDP，不并行编译。用户先保持 UU 会话连接，再按约定暂时断开会话，UU 服务始终保留。

| 收流路径            | UU 连接时平均 fps | UU 断开时平均 fps | 断开后的变化 |
| ------------------- | ----------------: | ----------------: | -----------: |
| uulan UDP，两轮均值 |             30.77 |             31.09 |       +1.04% |
| VNT UDP，两轮均值   |             19.55 |            19.575 |       +0.13% |
| VNT TCP，单轮       |             19.55 |             19.60 |       +0.26% |

每项预热 3 秒、测量约 20 秒。uulan 使用官方 headless 收帧计数，VNT 计到测试用本地 WebSocket 桥，均不解码或显示，不能当作桌面应用的最终显示帧率。uulan 还会将目标从 144 自动调至 48、40、30 fps，码率从 30 降到约 8 Mbps；前段约 54–56 fps、后段约 24–25 fps，表中是包含过渡过程的窗口均值。双方日志均未报告网络丢包。

这组短时对照未显示 UU 会话是约 20 fps 的主要原因；它没有测量彻底退出 UU 服务的效果，也不能给出硬件极限。两项目保留各自默认编码/自适应策略，结果不隔离某个采集或协议改动的收益。VNT 的原生渲染接收入口与实际显示性能须另外测量。原始日志、二进制校验值、运行脚本及汇总位于 `target/uulan-comparison-20261208/`；源码与发布包身份、构建限制见 [uulan 研究记录](../.agents/notes/implemented/architecture/2026-12-08-uulan-research.md)。

## Mac 主机吞吐修复对照

上述基线后，修复便携主机重建丢失异步唤醒，保持 VideoToolbox 的实时速度优先，并按用户要求取消运行中的权限/锁屏查询。60 次独立调用显示屏幕录制权限预检平均 16.59ms，查询控制台会话约 0.56ms；原实现每次提交都走这组同步检查。启动时权限校验保留，窗口聚焦不重复检查，采集错误由 SCK 处理。

同样的动画和 3600×2338、HEVC 420、144fps/30Mbps 请求，3 秒预热、20 秒采样，第二轮结果为：

| 路径                       | 平均接收 fps | 最低一秒 fps |
| -------------------------- | -----------: | -----------: |
| 修复前 VNT UDP             |        19.65 |           13 |
| 修复后 VNT UDP / WebSocket |        31.60 |           22 |
| 修复后 VNT UDP / 原生接收  |        31.55 |           22 |
| uulan UDP / 第一次         |       30.465 |         23.2 |
| uulan UDP / 第二次         |       30.415 |         23.2 |

本轮平均吞吐提高约 61%，与 uulan 相近；双方前段较快、后段约 23–24fps，不能宣称稳定达到 31/60/90/144fps。原生与 WebSocket 的差异很小；结果也不代表协议 v4 本身提速。uulan 自动降至约 8Mbps，本项目保留自己的码控策略，比较不证明同等压缩画质。

最终构建以相同条件延长至 60 秒采样，仍预热 3 秒，VNT 使用原生 `MediaSink` 接收：

| 路径                      | 60 秒平均 fps | 最低一秒 fps | 最后 30 秒平均 fps |
| ------------------------- | ------------: | -----------: | -----------------: |
| 修复后 VNT UDP / 原生接收 |         25.73 |           22 |              22.90 |
| uulan UDP                 |         25.76 |         23.1 |              23.46 |

60 秒窗口均值相差约 0.1%，最后 30 秒 VNT 低约 2.4%。两者均从较高初始吞吐回落，不能把约 54fps 的短时峰值作为持续能力。VNT 后段采集约 0–1ms、提交到编码完成约 43ms，发送等待 0ms，网络丢包为 0，无 500ms 收流超时或重连；uulan 后段编码同样约 43ms。证据指向当前编码负载，而不是网络发送阻塞；没有测量更低分辨率、其他像素格式或最终显示的持续上限。

补充 TCP 原生接收的 20 秒窗口为 31.30fps、最低一秒 22fps、后 10 秒平均 22.80fps，无丢包、收流超时或重连。它用于确认可靠传输路径，不能与 60 秒窗口均值直接比较。长测原始数据位于 `target/uulan-fix-20261208/final-long-complete/`。此前 `final-long/` 的 uulan 运行正常，但脚本只取得 59 个有效完整秒区间，因要求恰好 60 个而退出；完整对照把 CLI 总时长延长至 66 秒，丢弃前三个区间并取后续 60 个，保留原始失败脚本的日志作为测量边界。

原始日志、修复前和中间版本二进制、SHA-256、动画源码及对照脚本保留在 `target/uulan-fix-20261208/`。生命周期和权限策略的取舍见[主机吞吐修复](../.agents/notes/implemented/bug-fix/2026-12-08-macos-host-throughput.md)。

## Windows 画面恢复与 TCP/混合模式对照

`windows_live_stream` 需要显式 `VNT_SERVICE_DIAGNOSTICS=1`，仅收取视频、状态和统计，不注入输入或操作剪贴板。默认在 Windows 读取已安装服务配置，凭据只在进程内使用。设置 `VNT_DIAGNOSTIC_HOST`、`VNT_DIAGNOSTIC_PORT`、`VNT_DIAGNOSTIC_PASSWORD` 可改测独立主机；Mac 运行时必须提供端口和密码。`VNT_DIAGNOSTIC_SECONDS` 默认每种传输 35 秒，范围 5–120；`VNT_DIAGNOSTIC_STABLE=1` 要求预热 3 秒后无新视频配置、无采集暂停。它计量收到的压缩帧，不包含解码与显示。

Windows 交互桌面可运行 `cargo run --release -p vnt-host --example windows_stream_probe`，同样需要上述显式开关、临时端口和密码。它使用生产 DesktopCapture 与真实硬件编码，240 秒后退出，关闭输入、音频和剪贴板，不安装服务或保存配置。`VNT_DIAGNOSTIC_MOTION=1` 打开自动关闭的移动测试窗口。主机退出期限包含探测与客户端测试时间；两种传输必须在期限内完成，不能把退出后的拒绝连接算作产品连接错误。

2026-12-08 在 Intel Iris Plus 655 上使用 1920×1080 持续运动、HEVC 硬编、SDR 4:2:0、目标 60fps/30Mbps、FEC 关闭；每项连接 35 秒、预热 3 秒后的接收均值：

| 收流路径           | TCP fps | TCP+UDP fps | 预热后重配／采集暂停 |
| ------------------ | ------: | ----------: | -------------------: |
| Windows 本机回环   |   57.03 |       58.31 |                  0/0 |
| Windows→Mac 局域网 |   57.09 |       56.19 |                  0/0 |

原始证据位于 `target/windows-stream-recovery-20261208/`。此前已安装版 35 秒诊断中混合模式出现采集失效和反复新代次；该基线没有相同的显式动画，也使用已安装的服务代理，不能直接据此计算新主机整体提升比例。修复边界、QSV 连续码率更新、硬解验证与 DXGI 专项验收限制见[Windows 画面恢复](../.agents/notes/implemented/bug-fix/2026-12-08-windows-stream-recovery.md)。

## 实机验收与解释

桥接帧率不包含 WebView 解码、绘制或显示延迟；私有内存不包含 WebView 进程树。需单独检查原生应用显示 FPS、解码延迟和应用加 WebView 的总内存。抓屏与编码可并行，不能将平均耗时直接相加估算 FPS。

Windows 服务代理测试覆盖持久管道、代次与配置/关键帧顺序、暂停时心跳、取消和过期输入拒绝；实际登录、锁屏/UAC、用户切换及多屏拔插仍需 [Windows 验收](windows-service.md)。Mac 的原生验证见 [macOS 说明](macos.md)。

多屏验收覆盖不同 DPI、负显示坐标、区域重叠、主控或本机鼠标跨屏、拆分与最小化、关闭初始屏幕后音频/剪贴板继续工作。FEC 的无损开销与丢包对比见 [FEC 验证](fec-loss-comparison.md)。性能结果只对记录的构建与条件负责，不将旧二进制或不同机器的测量值作为当前代码结论。
