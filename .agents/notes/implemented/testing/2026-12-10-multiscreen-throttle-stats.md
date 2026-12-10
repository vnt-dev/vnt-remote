# Agent Note: 多屏前台恢复检查分别验证目标和已应用码率

Status: implemented

## Problem

上游 [Windows Checks](https://github.com/vnt-dev/vnt-remote/actions/runs/48536203647/job/149116093138) 的混合传输多屏测试已看到前台帧率恢复到 15 fps，但同一份 `StatsReport` 中已应用码率为 695 kbps，最新目标为 100 kbps。测试要求两者相等，因此判定失败。采集线程在应用编码器重配前报告统计，链路反馈可在此时更新目标。

## Decision

TCP 和混合路径的多屏测试在目标屏幕恢复到 15 fps 时，分别检查目标码率和已应用码率都在 100 到 2,000 kbps 之间。测试仍检查旧代次节流命令、后台降帧、其他屏幕和其他会话，以及原有的前台恢复时限。

## 关联笔记审计

[连接级网络控制](../architecture/2026-12-05-uu-network-control.md)持有预算计算与发包规则。[吞吐回归隔离](2026-12-07-keyframe-throughput.md)持有 CI 的并行调度策略。这里记录多屏测试对统计字段的断言。

## Alternatives considered

- 等到目标和已应用码率相等再结束测试。固定目标下可用来检查编码器应用顺序，混合链路会持续更新目标，测试会把链路反馈时序混入前台恢复的验收。

## Consequences

多屏测试能在编码器应用新码率之前验证前台恢复。码率应用与反馈更新分别由拥塞控制和编码器测试覆盖。
