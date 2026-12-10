# Agent Note: 关键帧吞吐回归独立运行

Status: implemented

Mac 真桌面与 uulan 的独占性能采样及编码器重建回归见[主机吞吐修复](../bug-fix/2026-12-08-macos-host-throughput.md)，继续遵守本篇的隔离原则。

默认 CI 的功能覆盖和手动吞吐入口见 [CI 功能回归与吞吐基准](2026-12-10-functional-ci-and-throughput.md)。

## Problem

自有仓库 [Checks 47833275035](https://github.com/mc373906408/vnt-remote/actions/runs/47833275035) 的 Windows 工作区测试在 `keyframe_refresh_preserves_single_screen_throughput` 失败：基线 6.5 fps，重复关键帧请求期间 5.5 fps，基线采样仅 13 帧，未达到原有 20 帧门槛。同一测试进程还并行运行软件编码、媒体 agent 和其他主机会话测试；历史本机批量运行也有基线不足，独立执行通过的记录。

本机单独启动测试还暴露首帧时钟初始化顺序：非 Windows 首次调用 `now_us` 才建立原点，首帧早于原点时，回推得到零采集时间戳，视频封包校验失败。完整套件会因其他用例先调用时钟而掩盖该问题，需保留独立进程的验证边界。

上游 [Checks 48529355998](https://github.com/vnt-dev/vnt-remote/actions/runs/48529355998/job/149092405442) 的 macOS 工作区测试中，UDP 回环吞吐用例预期收到第 60 号关键帧，却先收到第 61 帧。同一提交在自有仓库的双平台 Checks 通过。该用例按真实时间在 UDP 回环上发送关键帧和普通帧，同进程的其他用例会共享调度和 CPU 资源。

上游 [Checks 48539963594](https://github.com/vnt-dev/vnt-remote/actions/runs/48539963594/job/149129191397) 的 Windows 并行测试中，`quic_single_screen_video_audio_and_fec_use_datagrams` 在等待控制配置和媒体数据的十秒窗口内超时。`vnt-host` 同时运行多个合成桌面、软件编码器与四工作线程的会话。单独隔离关键帧基准时，这些会话测试仍会并行竞争资源。

## Decision

主机关键帧和 UDP 回环吞吐基准以精确名称和 `--test-threads=1` 分别在空闲的基准机执行。Windows CI 的 `vnt-host` 套件单独串行运行，使会话用例各自获得编码和传输资源。其他 Windows 包与 macOS 普通套件继续并行。

主机测试在固定两秒窗口至少取得 20 帧，后续两秒的关键帧请求期间至少保留基线的 80%。测试使用 1280×720 合成源、软件 H.264 和 TCP 回环，验证连续关键帧请求期间的会话吞吐。UDP 测试按 30 fps 调度交替大小的帧与每 30 帧一次的 128 KiB 关键帧，要求 3.5 秒内按序交付 90 帧，数据完整且丢帧数为零。

服务在创建采集源前建立单调时钟原点，沿用[媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)的非零、阶段顺序及时间语义约束。独立测试不依赖其他用例为进程预热时钟。

## 关联笔记审计

- [媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)：部分重叠，持有软件编码及计时语义，原有吞吐失败和复核均保留；本篇补充 CI 的资源隔离与冷进程验证，互链。
- [Cargo 运行库目录](../bug-fix/2026-12-07-windows-cargo-runtime.md)：相关但独立，第二轮已越过 DLL 加载阶段，不能用当前吞吐失败否定其修复，也不能据此宣称全部检查通过。
- [手动 Checks](../process/2026-12-07-manual-checks.md)：继续在自有仓库运行相同的 Windows/macOS 任务；触发方式和上游审批边界不变。
- 其余活跃笔记不持有此测试调度决定，没有相关 rejected 或 archived 记录。

## Alternatives considered

- 所有工作区测试串行能减少资源争用。Windows 的超时位于 `vnt-host`，按包隔离可把新增执行时间限制在该套件。
- 降低基线或只看请求前后比例：可容纳慢 runner，但连两段都严重降速的样本也会通过；保留原有 20 帧及 80% 条件。
- 只隔离、不验证冷进程：能避开 CPU 争用，却会忽略新进程的首帧时间戳错误；同时修正初始化时序并执行精确测试。

## Testing

同一测试在本机独立进程启动，修复前首帧封包解码为空并报 `video session ended`；提前初始化时钟后，基线 30 fps、重复关键帧期间 29 fps，通过原有断言。失败、诊断和通过日志保存在 `target/fork-checks-20261207/throughput-*`。临时诊断代码不进入提交。

本机基准记录对应独立进程和当时的机器负载。后续 CI 采用功能回归覆盖关键帧及数据报路径，具体范围见本篇开头的链接。

## Consequences

独立执行减少同一测试进程的负载竞争，也覆盖主机冷进程的首帧时序。Windows 主机测试逐个运行，CI 增加相应执行时间及可能的额外依赖编译。共享 runner 的外部负载仍可能影响吞吐，持续失败时需要测量编码或封包、收包的实际耗时。
