# Agent Note: ServerLinks 旧代 forwarder 生命周期

Status: implemented

## Problem

`ServerLink::run_manager` 为每个组网实例创建 overlay listener，并另外启动一个把内部接收队列转发到 `ServerLinks` 全局队列的 Tokio worker。原实现只保存 `CancellationToken`，没有保存这个 worker 的 `JoinHandle`。配置热更、组网实例重建或连接停止时虽然取消了 scope，却没有等待转发 worker 退出；旧域名的 listener 可能在新实例启动后短暂继续把迟到的会话送入全局队列，表现为旧连接与新连接互踢。

## Decision

`Active` 现在持有 forwarder 的 `JoinHandle`。统一的 `close_active` 先取消 scope、关闭应用 endpoint，再等待 forwarder；超过一秒仍未退出时显式 abort 并回收句柄。worker 的最终清理、`stop_inner`、普通取消、实例重建和实例停止都经过同一个关闭路径。外层取消不再直接 drop `run` future，而是让 `RuntimeChangeManager` 走 `manager.stop().await`，核心组网任务也在新配置启动前完成停止等待。

转发循环使用 biased cancellation select，使取消和队列同时就绪时优先退出，不再接受已失效代次的转发。没有扩大队列或改变连接协商；已在全局队列中的会话仍由上层会话生命周期负责处理，本修复只收紧 detached worker 的边界。

## Alternatives considered

- 仅调用 `scope.cancel()`：不能等待 detached worker，竞态仍可把旧会话送入全局队列。
- 为每次热更创建新的 `ServerLinks`：会破坏配置 ID 与设备发现状态的稳定性，且不能清理已启动的任务。
- 直接清空全局 incoming 队列：无法区分不同 profile 的合法会话，会丢失新连接；本轮仅收紧旧 generation 的 producer。

## Testing

新增 `canceled_forwarder_reclaims_handle_without_publishing_stale_session`：取消后向内部队列注入一个会话，断言 forwarder 在一秒内退出、句柄已 join 且全局输出为空。`cargo test --locked -p vnt-link --lib` 通过（12 passed）；`cargo check --locked -p vnt-host -p vnt-remote`、`cargo clippy --locked -p vnt-link --lib -- -D warnings`、`cargo fmt --all -- --check` 和 `git diff --check` 通过。

## Consequences

配置热更和停止会多等待最多一秒的 forwarder 清理，正常路径在 scope 取消后立即完成；异常不合作的任务被 abort，不会阻塞新配置启动。overlay listener 的嵌套任务仍由同一 scope 取消，内部接收 channel 在 generation 结束时丢弃，避免继续产生可转发的消息。
