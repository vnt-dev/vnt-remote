# Agent Note: Mac 远控窗口避免默认 30 Hz 额外节流

Status: implemented

## Problem

529493758 的 Mac 控制端现场统计先后约为实际发送 54–59 fps、提交 21–26 fps、丢帧 0%，接收至提交 P95 约 25–29 ms。重连后的样本显示等待提交约 17.33 ms、缓冲约 24 ms。目标是画面节奏稳定且观感流畅，不是强制常驻 60 Hz。GPUI 默认将非活动窗口和低电量模式的普通重绘间隔限制在 33.333 ms；视频帧通过普通需求重绘触发，可能因此受到额外节流。但快照中的远控窗口处于前台，Mac 接电且 `lowpowermode=0`，所以默认节流大概率不是当前低提交率的原因。

## Decision

仅对 macOS 远控窗口把 `inactive_frame_interval` 和 `low_power_frame_interval` 设为 `None`。这移除两种状态下的默认约 30 Hz 上限，不设置固定目标帧率；帧更新仍按新视频帧和系统刷新节奏提交，thermal 限制保持原样，其他平台沿用默认值。

## 关联笔记审计

- [Metal 提交不依赖呈现通知回调](2026-12-06-metal-present-pacing.md)：部分主题相邻但不重叠。它持有 drawable 和呈现通知背压；本篇只持有 GPUI 窗口的普通重绘间隔。
- [Windows 与 macOS 共用 GPUI 远控窗口](../architecture/2026-12-10-gpui-remote-windows.md)：继续持有窗口与渲染架构，本篇补充 macOS 远控窗口的节流策略。
- [静止桌面的受限画质恢复](2026-12-20-static-quality-recovery.md)：继续持有发送端码率预算与静帧画质恢复；与接收端提交节奏相互独立。
- 未发现需要取代或归档的同一 GPUI 窗口节流决定；历史 Metal 决定保持有效。

## Alternatives considered

- 固定请求 60 Hz：不符合“流畅而非常驻 60 Hz”的目标，也不能覆盖系统刷新率、源帧率或负载限制。
- 保留两个默认间隔：继续允许非活动窗口或低电量模式把可用视频更新额外限制在约 30 Hz。
- 移除 thermal 限制：没有证据表明热压力造成当前低提交率，且会扩大功耗和热风险，因此保留默认限制。

## Testing

`cargo build --locked -p vnt-remote` 通过，构建了 28 个 crates；`cargo test --locked -p vnt-remote --lib -- --test-threads=1` 通过，23 项测试通过；`npm run dev:macos -- --build-only` 也成功生成本地调试 `.app`。未构建或安装 Windows 更新包。旧安装版重连后仍见提交约 21–26 fps；本地调试程序没有连上目标机，未生成逐帧 trace，也没有改后帧节奏样本。后续需用本地调试版在同一持续运动画面下记录提交间隔、接收至提交等待与主观流畅度，不以固定 60 fps 作为通过门槛。

## Consequences

远控窗口不再因 inactive 或 Low Power 模式默认受到 30 Hz 限制；这只是避免后台观看被额外限速的策略，不宣称修复当前前台样本。非活动窗口持续绘制可能增加 GPU 和电量消耗。当前低提交率仍需逐帧跟踪区分帧事件合并、错过刷新和 WindowServer/GPU 调度，不把提交计数当作物理扫描帧率。
