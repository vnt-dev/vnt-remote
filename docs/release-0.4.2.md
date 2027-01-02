# VNT Remote 0.4.2

[桌面、iOS 与 SDK](https://github.com/vnt-dev/vnt-remote/releases/tag/v0.4.2) · [Android 签名安装包](https://github.com/vnt-dev/vnt-remote-app/releases/tag/v0.4.2)

## 更新内容

- 改善桌面画质优先策略、首帧恢复和区域更新，减少画面持续模糊、块状残留及重连后画面恢复不及时的问题。
- 改善连接恢复与 P2P 会话处理。
- Windows 与 macOS 之间支持复制文件和文件夹，修复 macOS 剪贴板文件复制相关崩溃。文件内容在粘贴时按需传输。
- 远控窗口新增剪贴板共享菜单，显示双方支持的内容类型；同一连接的多个画面窗口共用开关，重连后保留本次选择。
- 支持从 Mac 访达向远控画面拖入文件。先在远端打开并点选目标文件夹；需要时按窗口提示手动粘贴。
- 桌面程序、Windows 服务与代理、信令服务接入 Sentry 崩溃报告。Rust panic 报告隐藏报错原文和本机用户路径；原生 minidump 默认关闭。运行时设置 `SENTRY_DSN=off` 可关闭上报。
- Android 与 iOS 同步使用 0.4.2 Rust 核心，移动端构建号递增为 7。

## 安装与升级

Windows x64 提供安装程序，macOS 14+ Apple Silicon 提供 DMG，Ubuntu 24.04 x64 提供 DEB；三个桌面平台均提供 C SDK。Windows 与 macOS 的应用内更新载荷使用原有更新密钥签名。建议控制端与被控端一起升级。

Android 提供 `arm64-v8a` 与 `x86_64` 签名 APK，沿用现有应用签名，可覆盖安装。

iOS 17+ 提供未签名设备 IPA 和 Apple Silicon 模拟器 ZIP。设备 IPA 需要自行配置 Apple 开发者签名，详见 [iOS 客户端说明](../mobile/ios/README.md)。

## 使用限制

- 访达单次文件粘贴上限为 1 GiB；文件复制中断后需要重新粘贴，不支持断点续传。
- 文件拖入依赖远端目标应用支持粘贴；关闭剪贴板共享会取消当前传输，重新开启后请重新复制。
- Android 与 iOS 不声明本次桌面新增的文件复制能力。

此版本的自动化构建、单元测试与原生回归不代替移动端真机、物理显示器及端到端延迟验收。
