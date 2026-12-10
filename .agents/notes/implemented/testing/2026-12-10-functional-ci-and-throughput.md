# Agent Note: CI 检查媒体行为，固定机器测量吞吐

Status: implemented

## Problem

共享 macOS runner 曾在持续 UDP 基准中跳过第 60 号关键帧。同一提交在另一轮通过。随后隔离执行的 [macOS 主机吞吐基准](https://github.com/vnt-dev/vnt-remote/actions/runs/48545298727/job/149147729679) 在两个各两秒的窗口收到 57 帧和 45 帧，比 80% 的通过条件少一帧。两个用例的计数都受实际编码耗时和线程唤醒影响。

## Decision

日常 CI 用 TCP 合成会话验证连续关键帧请求之后仍能收到 `Pong`、新的关键帧和后续普通视频。超时用于捕获会话失活。关键帧闸门的单元测试用显式时间验证节流和合并，UDP 的分片、发包节奏、重组及恢复测试继续执行。

持续 UDP 吞吐和两段真实收流帧率对照使用 `--ignored --exact --test-threads=1` 在固定机器上单独执行。两个基准保留原有负载和判定条件，命令在 `docs/performance.md` 中维护。

## 关联笔记审计

[关键帧吞吐回归隔离](2026-12-07-keyframe-throughput.md)继续记录冷进程时钟、独立执行的理由及 Windows 主机套件串行调度。它原有的 PR 吞吐门禁由本篇取代。[多屏码率断言](2026-12-10-multiscreen-throttle-stats.md)负责前台恢复时统计字段的契约。[连接级网络控制](../architecture/2026-12-05-uu-network-control.md)负责传输层节奏和预算。

## Alternatives considered

- 在 CI 中放宽帧数或吞吐比例。改动小，但共享 runner 的负载仍参与判定，调低阈值也会改变基准机上的验收水平。
- 保持 CI 独立执行两个真实吞吐用例。能移开同进程的并发测试，仍受 runner 调度和软件编码耗时影响，已有独立执行时失败的记录。

## Consequences

PR 的结果覆盖协议、媒体恢复及会话存活。评估实际 FPS 或持续 UDP 吞吐时，需要另外跑参考机器上的基准并保留结果。
