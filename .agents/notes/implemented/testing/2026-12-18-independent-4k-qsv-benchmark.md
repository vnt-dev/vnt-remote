# Agent Note: 4K QSV 编码器独立基准

Status: implemented

## Problem

4K 收流测试把抓屏、GPU 转换、QSV 编码、发送和 Mac 收流放在同一条链路里；即使实测低于 60 fps，也不能判断编码器本身是否已经成为瓶颈。beta6 的 Windows 测试机是 Intel Iris Plus 655，生产 QSV 使用 D3D11、`AsyncDepth=1` 和单在途同步提交，需要一项不受网络与接收端影响的编码器基准。

## Decision

工程提供 `crates/vnt-codec/examples/qsv_4k_bench.rs`。基准在 Windows 交互桌面上取一张真实 GPU 捕获纹理，保持纹理存活后重复调用生产 `encode_native` 路径；首 30 帧作为预热，不计入结果。测量只包含 GPU 转换、QSV 提交与同步完成，不包含抓屏等待、网络发送、解码或显示。基准强制选择硬件编码并校验编码器名称以 `QSV / VPL` 开头，默认参数为 3840×2160、60 fps、HEVC、30 Mbps。

## 实测结果

Windows 10 IoT Enterprise LTSC 19044、Intel Iris Plus Graphics 655、驱动 `27.20.100.8681`，Rust `1.100.1`，beta6 工作区 `23d596b` 的隔离构建结果如下：

| 编码格式  |   样本 |      吞吐 | 编码耗时 P50 | 编码耗时 P95 | 结论          |
| --------- | -----: | --------: | -----------: | -----------: | ------------- |
| HEVC/QSV  | 600 帧 | 48.24 fps |     20.87 ms |     22.20 ms | 未达到 60 fps |
| H.264/QSV | 600 帧 | 45.14 fps |     21.77 ms |     23.34 ms | 未达到 60 fps |

HEVC 的 60 帧短样本只有 27.46 fps，说明冷启动和驱动稳态会显著影响短窗口；长样本才用于能力判断。该基准确认当前 QSV 单在途低延迟实现本身约 45–48 fps，不能把 4K/60 未通过归因给 Mac 网络或显示端；完整采集链路还会额外消耗时间，因此此前约 40 fps 的 4K 收流结果与此方向一致。

## 多在途评估

同一 600 帧 HEVC 长样本补测了编码阶段分位：30 Mbps 时 transfer P50/P95 为 `0.05/0.08 ms`，transform submit 为 `0.32/0.55 ms`，codec wait 为 `20.57/21.54 ms`；总吞吐为 `47.98 fps`。将目标降到 8 Mbps 后，codec wait 为 `20.27/21.47 ms`、吞吐为 `47.82 fps`。码率变化几乎不改变编码等待，瓶颈是 4K 像素编码吞吐而不是码控或网络排队。

因此，深度 2/3 至多能把约 `0.55 ms` 的提交与转换工作隐藏在编码等待中，理论收益不足以把约 48 fps 提升到 60 fps；要达到 60 fps，平均编码服务时间需从约 20.6 ms 降到 16.7 ms 以下。单独把 QSV `AsyncDepth` 改成 2/3 不能证明有收益，也不能绕过硬件编码器的串行服务能力。

当前主机已经有 `independent_output`、`poll_output` 和 waker 契约，接收端可承接异步编码输出；但 Windows 原生路径还缺少多在途所需的资源所有权：QSV 使用栈上的 `Surface`、单个 `mfxBitstream` 和单个输出纹理，Rust 接口只借用 `&NativeFrame`，无法在函数返回后保持采集帧和 keyed mutex。真正原型必须增加有界任务环、输出 bitstream/转换纹理池、帧租约保留、完成唤醒，以及重配/回退/关闭时的 drain 或丢弃规则，并确保新 epoch 不接收旧任务输出。

本轮不改生产 QSV 参数，建议暂不启用多在途。若后续仍要验证，先做深度 2 的隔离原型，验收 1200 帧 HEVC 4K：稳态至少 57.6 fps、编码到输出 P95 不超过 50 ms、PTS/关键帧顺序无误、重配/取消无泄漏；不满足则停止深度 3 试验，改评估降低分辨率或更换硬件。

## 关联笔记审计

- [原生媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)约束 Windows QSV 的 D3D11 原生纹理与低延迟同步；本篇补充独立编码吞吐证据，不改变生产链路契约。
- [Windows 虚拟机高负载对照](../../proposed/testing/2026-12-11-windows-capture-cpu-contention.md)研究采集和 CPU 竞争，和本篇仅部分重叠；本篇不把其未复现的高负载假设吸收为 QSV 根因。
- [DXGI 原生采集优先](../bug-fix/2026-12-17-windows-dxgi-capture-priority.md)已修复光标状态导致的采集后端降级；本篇的纹理输入基准不测量后端选择，不能替代 DXGI/WGC 采集验收。

## Alternatives considered

- 直接用 4K TCP/混合收流 FPS 作为编码能力：最接近用户体验，但会把发送拥塞、重传、自适应码率和 Mac 收流排队混进结论，无法回答“编码器是否达不到 60”。
- 只测 `codec-probe` 的 CPU BGRA 输入：容易复现且无需交互桌面，但包含每帧上传和生产外的输入路径，不能代表原生 GPU 纹理编码；因此保留为快速探测，不作为本篇主结果。
- 提高 QSV `AsyncDepth` 或改成多帧流水线：可能提高吞吐，但会改变低延迟、参考帧和背压契约；在没有独立延迟/恢复验收前不将其作为本次修复。

## Consequences

独立基准现在可在 Windows 复测 QSV 的真实 4K 上限，并把编码器瓶颈与网络/显示问题分开。当前 Intel 655 在生产的单在途约束下不承诺 4K/60；若产品必须达到 60 fps，需要另行评估多在途流水线、降低输出分辨率或更换硬件，并补充端到端延迟和恢复测试。基准只测压缩帧生成，不证明 Mac 解码、GPUI 绘制或物理屏幕扫描能达到同一帧率。
