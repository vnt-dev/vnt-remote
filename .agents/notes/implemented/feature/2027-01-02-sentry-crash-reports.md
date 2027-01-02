# Agent Note: Sentry 崩溃捕获

Status: implemented

## Problem

桌面程序、Windows 服务及代理、信令服务各自运行。用户能导出本机日志，但进程可能在写入最后一条记录前退出。远控还会处理密码、剪贴板和桌面内容，直接发送错误正文或进程内存会扩大这些数据的可见范围。

## Decision

三个可执行文件在进入单实例检查、服务分发或 Tokio 运行时之前调用 [vnt-crash](../../../../crates/vnt-crash/src/lib.rs)，由 main 持有 Sentry 客户端。Windows 服务和代理共用 `vnt-service`。把初始化放在进程入口，使用引擎和 C SDK 的宿主就可以自行选择 panic 钩子。`component` 区分可执行文件，`release` 使用工作区版本，`environment` 默认随调试断言选择 development 或 production。

运行时 `SENTRY_DSN` 优先于构建时 `VNT_SENTRY_DSN`。只有缺少运行时变量才回退。空值、`off` 或解析失败都在注册钩子前返回。[桌面发布](../../../../.github/workflows/release.yml)使用同名构建变量。[信令容器](../../../../deploy/compose.yaml)由部署者设置运行时变量，空配置关闭上报。

线上项目使用 `waken-5k/vnt-remote`。实际执行正式发布的 `vnt-dev/vnt-remote` 仓库配置 Actions 变量 `VNT_SENTRY_DSN`，其回读值与此项目的启用客户端 DSN 一致。变量只用于采集事件，Sentry 登录凭据和一次性交接码不进入源码或发布包。

Rust panic 可能携带连接参数或剪贴板内容。钩子直接从源码位置生成异常值，只取文件名、行列和调用栈。移除绝对路径及 panic 处理和采集函数的栈帧，以便在 Sentry 定位调用者。SDK 刷新后仍调用原钩子。上报只接受 fatal 事件。HTTP 请求和队列刷新各自限时 5 秒，避免接收端失联时退出一直等待传输线程。Windows 74 访问实际 Sentry 端点的首次 HTTPS 请求耗时约 3.4 秒，因此 3 秒限制不足以覆盖此次可达端点的握手与响应。

原生崩溃转储可能含会话内存。需要有效 DSN 和 `VNT_SENTRY_MINIDUMPS=1` 才启动报告进程。SDK 重新执行同一个二进制，报告进程在初始化内处理转储并退出，启动时省略主程序的命令行参数。转储临时目录位于系统缓存下的 `vnt-remote/crashes`，Unix 新建目录权限为 0700。

## 相关决定

[本机日志](2026-12-28-bounded-diagnostic-logs.md)负责轮转和手工导出。两条路径都用于排障，日志与崩溃载荷各自限定数据范围。媒体管线与 AV1 裁剪笔记中的错误上报分别指绘制结果和编码能力，均属于会话内部处理。

## Alternatives considered

把 tracing 接到 Sentry 能还原崩溃前的操作，日志中的连接信息与业务参数也会随之离开本机。仅接入 panic 钩子更简单，但原生编解码库访问异常可以直接终止进程。

## Consequences

后台线程和主线程的 panic 都能定位到源码行。Rust 在展开前调用钩子，随后被 `catch_unwind` 捕获的 panic 也可能形成事件。服务端排查具体输入仍需用户提供本机诊断信息。网络超时会丢失事件。发布包剥离符号后，原生调用栈还原依赖同批构建的调试文件。

## Testing

Windows `10.17.0.74` 使用当前源码快照运行 `cargo test --locked -p vnt-crash -p vnt-signal`，3 项测试通过，覆盖 panic 脱敏、普通错误过滤和信令回归。源码包的 1324 个文件在测试机按 SHA-256 清单回读核对；清单位于 `target/sentry-acceptance-01a2d6a9/source-manifest.json`。

同机隔离子进程的 9 项检查全部通过。主线程与工作线程 panic 各收到 1 条事件，调用栈分别有 15、14 帧，均不含测试原文、绝对路径或上报函数。运行时空值、`off` 和无效 DSN 都关闭上报，缺少运行时变量时使用打包 DSN。原生开关关闭时未发送请求，开启后收到 42655 字节、带 MDMP 头的转储载荷；报告进程没有重复执行应用入口。模拟接收端不响应时，进程 5.157 秒退出。结果及二进制哈希位于 `target/sentry-acceptance-01a2d6a9/smoke-summary.json`。

同机的真实 `vnt-signal` 使用进程级无效 `TOKIO_WORKER_THREADS` 在启动时触发 panic。[VNT-REMOTE-2](https://waken-5k.sentry.io/issues/7933369913/) 中回读到事件 `3eb491da058b4a188d9d937886acdbe3`，时间为 `2027-01-02T14:13:17.847Z`，包含 fatal 级别、Windows 平台、`component=vnt-signal`、`release=vnt-remote@0.4.1` 和 23 帧调用栈。测试输入和本机账户路径均未出现在回读的事件中。回执位于 `target/sentry-acceptance-01a2d6a9/sentry-event-summary.json`。

Linux `10.17.24.100` 使用同一锁文件离线运行 `cargo test --locked -p vnt-crash -p vnt-signal`，3 项测试通过，`cargo build --locked -p vnt-signal` 也通过。依赖来自现有缓存，Cargo 继续核对锁文件校验和；没有更改锁定版本。结果位于 `target/sentry-acceptance-01a2d6a9/linux-summary.json`。Windows 74 上四个变更的 Rust 入口和共享模块通过 `rustfmt --check`。

笔记的目录、格式及归档封印在 Linux 100 的隔离 Git 基线中检查，输入为最终笔记快照及原仓库 HEAD 归档，结果位于 `target/sentry-acceptance-01a2d6a9/notes-summary.json`。macOS/Linux 原生异常和正式发布包的原生符号化仍待验收。
