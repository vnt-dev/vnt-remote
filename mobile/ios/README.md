# iOS 与 iPadOS 客户端

支持 iOS / iPadOS 17 及以上的 arm64 设备。应用共用 `vnt-mobile` 会话和 Dioxus 离线界面，使用 VideoToolbox、原生显示层、AVAudioEngine、系统键盘和 Keychain。视频与音频不经过 JavaScript 或 WASM。

0.4.2 提供以下附件：

- `vnt-remote-0.4.2-ios-arm64-unsigned.ipa`：设备 Release 包，需要使用自己的 Apple 开发者身份与有效描述文件重新签名后安装。它没有 Apple 发行签名，不能直接安装，也不是 App Store 或 TestFlight 发行。
- `vnt-remote-0.4.2-ios-simulator-arm64.zip`：Apple Silicon 上的 iPhone / iPad 模拟器应用，使用本地临时签名。解压后可运行 `xcrun simctl install booted VNTRemote.app`。
- `vnt-remote-0.4.2-ios-build-info.json` 与 `vnt-remote-0.4.2-ios-SHA256SUMS.txt`：记录实际源码提交、Xcode、目标平台、版本和文件摘要。

实体设备的视频、触摸、系统键盘和恢复仍待验收。已有模拟器检查与通用设备 SDK 构建记录见[跨平台验收](../../.agents/notes/implemented/testing/2026-12-28-cross-platform.md)。

## 从源码构建

在 Apple Silicon Mac 安装 Xcode、Python 3.11 及以上版本和 Rust，为当前 Rust 工具链安装 `wasm32-unknown-unknown`、`aarch64-apple-ios`、`aarch64-apple-ios-sim` 三个目标，然后在仓库根目录运行：

```sh
python3 scripts/package-ios.py --release-tag v0.4.2
```

脚本重新构建共享界面，再通过 Xcode Release 配置构建设备和模拟器应用。输出位于 `target/release/bundle/ios/`。`build-ios.sh` 也沿用同一份 Xcode 配置；用 `VNT_IOS_TARGET=aarch64-apple-ios` 选择设备目标，默认是 Apple Silicon 模拟器。自定义 Rust 安装可通过 `VNT_RUST_CARGO` 指定 Cargo 可执行文件。

需要通过 Xcode 直接安装到自己的设备时，先生成离线资源：

```sh
python3 scripts/build-mobile-ui.py --output dist/mobile-ui
open mobile/ios/VNTRemote.xcodeproj
```

在 VNTRemote target 的 Signing & Capabilities 中选择自己的 Team 和可用应用标识，连接并授权设备后构建。Release 默认标识是 `com.rustvnt.remote`，Debug 保留 `com.rustvnt.remote.sharedqa`。正式 App Store / TestFlight 分发需要相应 Apple 账户、证书、描述文件和审核流程；CI 不自动配置这些身份。

## CI 与发布

`iOS packages` 对相关 PR 构建两个包并保留 Actions 附件。主 Release 工作流调用同一流程，按指定版本标签构建，在下载表中分别列出未签名设备包与模拟器包。手动运行 `iOS packages` 时，必须填写匹配当前源码版本的 `release_tag`，并显式启用 `publish` 才会上传到已有 Release。构建来源始终写入元数据。
