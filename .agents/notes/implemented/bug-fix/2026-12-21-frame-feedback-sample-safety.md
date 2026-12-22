# Agent Note: 帧反馈样本保护与远控质量诊断

Status: implemented

## Problem

529493758 的一次 15.1 秒文字滚动中，Windows 发送端约在第 5 秒报告 59 fps、22.9 Mbps、17‰ 完整帧丢失和 15 ms 控制 RTT；约第 10 秒变为 7 fps、2.1 Mbps、666‰ 和 2389 ms；结束附近为 17 fps、1.6 Mbps 和 1674 ms。Mac 画面前后确认文字位置确实改变，终帧仍可读，但期间出现明显链路和发送波动。`lossPermille` 当时只暴露比例，没有帧数分子、分母或样本年龄，因此不能判断高比率是否来自很少的帧。

同一远端窗口的 UDP 恢复日志累计 13 个丢失帧、165 个跳过帧和 15 次 IDR 请求。Windows 服务日志同时记录多次 `UDP socket remained blocked for 100 ms`；`screens.rs` 原先把该可恢复的 pacing 超时当成致命错误，停止视频 worker。worker 的停止触发恢复流程、路由代次变化和关键帧重建，放大了短暂的传输压力。UDP 路由代次从 5 变化到 6、再到 11；该代次代表桌面代理/会话路由生命周期，不是编码器 epoch，也不能单独归因为码率控制。

## Decision

仅当最近反馈窗口至少包含 10 个接收或丢失的完整帧时，帧丢失比例才可独立触发拥塞降级；小样本比例不再立即降低码率并切换速度档。非静止状态下持续至少 1 秒没有帧的 `frame_gap_ms` 仍可独立触发快速降级，已有本地发送压力和 RTT 反馈判断也继续生效。这样不会把长期断流误当成健康，也不以固定码率下限覆盖传输预算。

主机统计现在可选携带最近一条接收反馈的收到帧数、丢失帧数、窗口时长和样本年龄。Agent 可据此识别小分母、过期样本及完整帧丢失，而不把 `lossPermille` 当成原始 UDP 包丢失或 Mac 绘制丢帧。Agent 的健康摘要只在至少有 10 帧的样本上将高比例记为 `LOSS_HIGH`，更小样本的 `checks.loss` 返回 `null`；旧 host 不带样本计数时保留原行为。详情面板同步显示窗口计数。

屏幕 UDP worker 现在把 `TimedOut`/`WouldBlock` 当作瞬时媒体压力：丢弃当前帧，进入等待关键帧状态，保留 worker 和采集会话；只有非恢复性 socket 错误才触发 worker 重建。这样不会因一次 100 ms 发送等待而切换桌面代次或反复重建参考链。受控会话复用仍由 Agent API 单独处理，避免诊断工具反复打开额外媒体会话。

诊断表述同步校正：`rttMs` 是控制通道 Ping/Pong RTT，不是媒体 UDP 专属 RTT；`transportBudgetKbps` 是视频载荷上限估计，不是最低保证或实际吞吐。编码器的 `gpuTransform` 说明路径能力，不证明当前帧实际走 GPU；`inputQueueDepth` 是主机侧编码输入等待队列，`inputDrops` 是该编码器实例累计值。全局重组计数日志标明其为全局值，避免把每屏恢复统计的全零误读为无丢帧。

## Alternatives considered

- 对每个非零丢失比例立即降码率，会让 2/3 这类低样本比率触发剧烈画质回退；这次采样没有分母，无法证明该比率来自稳定的大样本。
- 忽略所有短时丢帧会在真实持续拥塞时留在过高发送档；样本数门槛和长帧间隔降级共同保留快速响应证据。
- 设置固定最低码率会越过用户码率上限或实时传输预算，可能放大排队和丢帧；本改动没有设置码率保底。
- 用控制 RTT 单独确认 UDP 媒体路径拥塞会混淆两条路径；日志和 Agent 字段保留 RTT 但不将其标称为媒体 RTT。

## Testing

增加低样本高丢失比例不降档、充足样本持续高丢失仍降档、无接收帧且间隔达到 1 秒仍降档，以及反馈样本字段/年龄和过期行为的单测。`cargo test --locked -p vnt-host -p vnt-proto -p vnt-client --lib -- --test-threads=1` 通过（209 passed、5 ignored）；Agent API 回归通过（11 passed）；`cargo check --locked -p vnt-remote`、`cargo build --locked -p vnt-remote`、`cargo fmt --all -- --check`、`git diff --check` 通过。Windows MSVC target 检查已尝试，但跨编译 `ring` 的 C 文件时因 Mac 没有 Windows C SDK 头文件（`assert.h`）而停止；未生成 Windows 二进制或安装包。

## Consequences

本地代码能区分小样本帧丢失和有足够证据的持续丢失，Agent/API 也能说明比例对应的帧数和样本新鲜度；同时避免瞬时 UDP pacing 超时重启屏幕 worker。Windows 端仍运行已安装的旧版 host；没有制作安装包或 updater，也没有在目标机验证这些新字段或本修复。修复后的实机清晰度/流畅度仍未验收，需安装本地构建后的 host 后重复同一运动窗口并确认路由代次不再随 100 ms 超时抖动。
