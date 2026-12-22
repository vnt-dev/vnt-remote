# Agent Note: macOS 单实例身份锁

Status: implemented

## Problem

Windows 版本已有单实例互斥，但 macOS 便携版没有进程锁。更新 beta 版本时，旧备份和新应用可以同时运行；两者会读取同一配置并使用同一个连接 ID，服务端把重复注册当成互踢，最终表现为控制通道每隔几秒 EOF，视频会话在三十秒重连窗口后结束。

## Decision

`Instance` 在 Unix 使用当前用户临时目录中的 Unix domain socket 作为便携版/安装版互斥锁。第二个进程能连接到已有 socket 时立即退出，并让第一个进程恢复主窗口；只有确认 socket 已失效才清理残留文件并重新取得锁。Windows 继续使用原有命名 mutex 和 show event，两个 edition 仍可并行运行。

## Alternatives considered

- 依赖用户手工关闭旧版本：无法防止下次更新时重复启动，且错误表现只在远程会话中暴露。
- 使用固定 TCP 端口：可能与用户程序或代理冲突，也会把单实例锁和远程服务端口混在一起。
- 复用服务端连接 ID 做检测：需要先启动网络连接，不能阻止两个进程同时注册，仍会产生一次互踢。

## Testing

新增 Unix 单实例回归测试，覆盖重复启动拒绝和释放后重新启动。`cargo test --locked -p vnt-remote --lib instance` 通过（1 passed）；`cargo check --locked -p vnt-remote`、`cargo fmt --all -- --check` 通过。

## Consequences

同一用户同一 edition 的 macOS VNT 进程不会再同时占用连接身份，第二次启动会复用已有窗口而不是建立第二条服务器连接。异常退出留下的 socket 会在无法连接时自动清理；不同 edition 仍使用不同锁名。该锁只在包含此源码的新本地构建中生效，当前已运行的 beta8 仍需避免手工打开旧备份。
