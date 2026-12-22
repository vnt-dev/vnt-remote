# Agent Note: VNT overlay peer idle 保活

Status: implemented

## Problem

在 529493758 上部署屏幕发送恢复后，新的 Windows 日志不再显示旧版的 `UDP socket remained blocked for 100 ms`，但实测仍出现 `VNT media peer offline`。`Datagram::send_to` 发现 VNT overlay 的 QUIC `connections` 映射已移除时会返回 `NotConnected`。VNT P2P `tunnel_dispatch_task` 对 20 秒没有收到对端数据的物理隧道执行回收；纯静止桌面可以长时间没有视频包，双方应用 datagram connection 便可能从映射丢失，重新连接时出现离线窗口。

## Decision

对每条已注册的 overlay QUIC datagram connection 每 5 秒发送一个带独立魔数和保留 packet id 0 的 keepalive ping。对端识别该内部帧后只回 pong，不把它交给媒体订阅者或 UDP 重组器；pong 同样不进入应用数据路径。该双向轻量心跳刷新承载 VNT overlay datagram 的物理 P2P tunnel，而不改变视频载荷或控制协议。屏幕 sender 对 `NotConnected`/`VNT media peer offline` 也按恢复性压力处理，丢弃当前帧并等待关键帧，避免 overlay 瞬时断线重启整条 capture worker。

## Alternatives considered

- 增大 P2P idle timeout只能延后离线，不能证明 NAT 映射仍有效；用双方实际往返 keepalive 维护可观测数据路径。
- 把 keepalive 注入媒体订阅者会污染屏幕帧解析和统计；保留 id 0 并在 overlay framing 层提前吞掉。
- 持续重试无连接状态的媒体 send 会反复丢 IDR 并产生错误风暴；屏幕 worker 等待连接恢复后的关键帧。

## Testing

keepalive 帧类型/保留 ID 与应用 datagram 区分单测通过（1 passed）；macOS `cargo check --locked -p vnt-net -p vnt-host` 通过。同步到 Windows 原生 scratch 后，`vnt-service` release 构建成功（SHA-256 `7F35E005982E6C627BCB4E966FAD8381A1A52A53EB89E8D69A61C41F12047DA2`），Windows `vnt-net` keepalive 定向测试通过（1 passed），随后该 hash 的服务已运行。

## Consequences

每个已注册 overlay endpoint 使用每 5 秒一个小型 request/response datagram 作为开销；用户空闲时仍可维持 VNT peer 路径，不再只依赖屏幕像素变化。部署后 VNT 房间一度显示 `direct:false`，且本次重连两次返回 `DEVICE_OFFLINE`；所以尚无足够稳定的目标视频会话来验收完整 15 秒滚动/画质。单测证明 framing 和类型边界，不能替代真实 P2P keepalive 可用性测试；仍需待目标恢复稳定在线后重测帧率、generation、丢帧和文字清晰度。
