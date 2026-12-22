# Agent Note: 复用现有远程会话的控制租约

Status: implemented

## Problem

`session.open` 必然创建新的可见 viewer 和新的媒体会话。Agent 在已有 UI 会话上重复诊断或执行输入时，容易同时打开多个 VNT 流；多个流共享目标网络和 Windows 屏幕采集资源，会放大 UDP pacing、丢帧和发送阻塞，且控制租约过期时不容易区分哪个会话仍在使用。

## Decision

新增 `session.requestControl`。它要求 `confirm:true`，查找已有 connected、非 view-only、控制通道可用的 session，只发放短时 lease，不调用 `open_control_window`，返回 `reused:true`。同一 session 只允许一个活动 Agent lease；重复请求返回 `CONTROL_LEASE_ACTIVE`，不泄露旧 token。租约过期、`session.emergencyStop` 或 `session.close` 仍会清理 held input。`session.open` 和 `requestControl` 共用 TTL、watchdog、幂等和 CLI 脱敏逻辑。

Skill 和 API 文档要求 Agent 先用 `sessions.list` 查找现有 viewer，再调用 `requestControl`；只有没有合适会话时才 `session.open`。Agent lease 目前只约束 Agent API 输入，不阻止用户同时从 GPUI 窗口输入；该并发边界在文档中保持可见，后续可增加 UI/Agent owner lock。

## Alternatives considered

- 每次 Agent 控制都 `session.open` 会创建额外媒体流，继续增加带宽和采集竞争；不采用。
- 复用 session 但共享已有 token 会泄露控制权限并破坏租约边界；不采用。
- 静默抢占已有 lease 会让另一个 Agent 的输入失去安全边界；不采用，要求显式 emergency stop/close 后再申请。

## Testing

Rust Agent API tests 通过（12 passed、24 filtered）；Node Agent CLI tests 通过（3 passed），覆盖 `requestControl` lease 保存、输出脱敏、后续 input 自动加载 lease；格式、diff 和本地桌面构建通过。

## Consequences

AI Agent 诊断和控制可以复用现有 viewer，减少重复媒体会话和由此引起的网络竞争。该功能尚未替换正在运行的 beta8，也没有打包或部署；目标机实测仍需用新 host 修复和本地 Agent-enabled viewer 验证。
