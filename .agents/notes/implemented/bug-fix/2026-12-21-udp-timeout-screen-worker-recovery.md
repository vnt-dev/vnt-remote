# Agent Note: UDP 瞬时拥塞不重启屏幕 worker

Status: implemented

## Problem

Windows 服务日志在滚动测试期间多次记录 `UDP socket remained blocked for 100 ms`。屏幕路由的 UDP 视频任务将所有 `send_screen_frame` 错误都写入失败标志并退出；上层随后停止并重建采集 worker。worker 重建会改变屏幕路由 generation、清空参考链并要求新的关键帧，短时发送压力因此被放大成连续 `MissingReference`、跳帧和 IDR 请求。

## Decision

屏幕 UDP worker 将 `TimedOut`、`WouldBlock` 和 VNT overlay `NotConnected`/`VNT media peer offline` 视为可恢复媒体压力：丢弃当前视频帧，标记等待关键帧，并继续保持采集、控制和屏幕 worker。等待期间丢弃增量帧，下一帧关键帧成功发送后恢复正常转发；压力日志按秒限速，避免拥塞时日志本身放大调度压力。非恢复性 socket 错误仍设置失败标志并走原有 worker 重建路径。

## Alternatives considered

- 把 100 ms 超时继续当致命错误会在窄带或暂时排队时重启整个采集 worker，导致 generation 抖动和更大的 IDR 突发。
- 无条件继续发送增量帧会把参考链缺口传给接收端，增加不可解码帧；等待关键帧保留恢复边界。
- 通过固定提高码率避免超时会绕过传输预算并放大排队；本修复只改变错误恢复，不设置码率保底。

## Testing

新增可恢复 UDP 错误分类单测，确认 `TimedOut`/`WouldBlock` 不会标记 worker 失败而连接重置仍保持致命路径。macOS 上 `cargo test --locked -p vnt-host --lib screens::tests -- --test-threads=1` 通过（7 passed），格式和 diff 检查通过。同步到 Windows scratch 后，`build-service.ps1` 原生 release 编译成功，产物为 `D:\vnt-quality-20261220-0150\target\release\vnt-service.exe`，SHA-256 为 `B959BA8744A29BA1D7E37090E8B2E868645C46D06A7BE390C128E063813BC445`；Windows `cargo test --release --locked --offline -p vnt-host --lib -- --test-threads=1` 通过（168 passed、7 ignored）。

## Consequences

单次 UDP pacing 超时不会再直接造成桌面代理重建，控制通道和采集生命周期更稳定；当前帧可能丢失，但接收端会通过序列缺口请求关键帧。产物仍留在隔离 scratch，已尝试通过 UAC 维护助手替换但未获得授权，已安装文件哈希保持 beta8 不变；需在有管理员授权的维护窗口替换后重做 15 秒滚动并核对 `UDP socket remained blocked`、generation、发送 FPS、反馈样本和画面清晰度。
