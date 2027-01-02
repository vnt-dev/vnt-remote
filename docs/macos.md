# macOS 安装与使用

支持 macOS 14.0 及以上的 Apple Silicon（arm64）Mac。Mac 可作为主控或被控，与 Windows / Mac 互控；两端须一起升级到兼容的当前版本。

## 下载与运行

- **DMG 安装版**。打开 `vnt-remote-<version>-macos-arm64.dmg`，将 `vnt-remote.app` 拖入映像内的「应用程序（Applications）」快捷方式，再从应用程序目录打开。

构建脚本使用 ad-hoc 签名。Gatekeeper 可能阻止来自浏览器的下载。确认发布来源后，按系统提供的「仍要打开」流程操作。

关闭主窗口会驻留菜单栏托盘，当前远程会话继续运行。通过托盘菜单或 Dock 图标恢复主窗口。选择「退出」或使用应用退出菜单将断开连接并停止本机被控。设置页验签并确认会话空闲后替换当前 `.app`。Release 提供用于自动更新的签名 `.app.tar.gz`，以及用于手动安装的 DMG。

## 首次授权

打开「访问本机」。共享屏幕和系统声音需要「屏幕录制」，远端操作鼠标和键盘还需要「辅助功能」。仅供观看时关闭「允许键鼠控制」即可。

1. 点击「授权屏幕录制」，按 macOS 提示允许 VNT Remote 共享屏幕。系统提示重新打开时，退出应用再启动。
2. 需要远程操作时，在「辅助功能」一行点击「打开系统设置」。macOS 27.3 及以上请按下方步骤添加应用。早期版本可点击「授权键鼠控制」并按系统提示确认。
3. 从系统弹窗或设置返回时，VNT Remote 会复查一次授权状态。也可以点击「刷新权限」。

### macOS 27.3 及以上的键鼠控制

1. 在「隐私与安全性 → 系统与 App 保护覆盖」的主列表点「＋」，从「最近请求」里选 `vnt-remote`。也可以点「选取 App…」，选择「应用程序」里的 `vnt-remote.app`。
2. 如需控制整个桌面，在添加时选「覆盖系统保护」，逐项确认后点击「允许系统与 App 保护覆盖」，按系统提示确认更改。成功后，应用名下方显示「控制整台 Mac 和所有 App」。
3. 如果信息面板显示「无项目」或只列出几个应用，点「完成」回到主列表。需要切换成整机控制时，选中该应用，点「−」移除原条目，再按上述方法添加。仅允许部分 App 时，VNT Remote 显示「仅部分 App」。

「在访达中显示应用」会选中当前运行的应用包，方便区分同名副本。系统的授权选项取决于应用和系统版本。[Apple 授权说明](https://support.apple.com/zh-cn/149699)

纯主控连接不要求屏幕录制权限。键盘接管只在当前获得焦点的远程画面内生效；离开画面、失焦、关闭窗口或断线会释放已按下的按键。macOS 保留的系统快捷键可能由本机处理。键位保持物理语义：Meta 对应 Command，Alt 对应 Option，Control 对应 Control；不自动将 Ctrl+C 改为 Command+C。

移动应用或替换版本后，本地签名发生变化可能使系统要求重新授权；请从系统设置中确认当前这份应用的权限。

### 系统设置已开启，但应用仍提示未授权

ad-hoc 签名的应用身份绑定到具体构建。修改代码并重新打包后，旧构建的授权可能不再适用于当前程序，即使系统设置里的开关仍然开启。

1. 从托盘菜单彻底退出 vnt-remote。
2. 在「系统设置 → 隐私与安全性 → 屏幕与系统音频录制」中选中旧的 vnt-remote，点击「−」移除。
3. 点击「+」，使用 Command+Shift+G 定位到当前项目下的 `target/debug/bundle/macos/`，添加其中的 `vnt-remote.app` 并开启授权。
4. 运行 `npm run start:macos` 打开已有应用。按系统提示退出并重新打开一次。若辅助功能也出现同样现象，对其旧条目执行相同步骤。

仅关闭再启动同一份应用不会改变代码身份；每次修改后的重新构建才可能需要重新授权。跨构建保留授权需要用同一有效证书签名，例如开发时设置 `APPLE_SIGNING_IDENTITY` 为已安装的 Apple Development 证书。参见 [Apple 对代码身份与授权的说明](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements)。

点击请求后没有弹窗时，打开「系统设置 → 隐私与安全性 → 屏幕与系统音频录制」。如果列表中没有 vnt-remote，点击「+」选择当前运行的 `vnt-remote.app`。授权后彻底退出应用再重新打开（关闭窗口只会驻留托盘）。

## 功能边界

支持多屏和区域共享、屏幕拆分窗口、QUIC 直连和 VNT 组网、H.264 / HEVC 硬件编码、文本/图片双向剪贴板和系统音频。主控通过 FFmpeg VideoToolbox / 软件解码和 Metal 纹理导入的真实样本探测能力，H.264 是互通基线。Mac 被控端仅使用 VideoToolbox 硬件编码。主控请选「自动」或「硬件」。选择「软件」时握手会返回原因。

ScreenCaptureKit 通过四槽 GPU 复制池发布原生帧，慢消费者不持有系统采集缓冲。Metal 完成裁剪、缩放、色彩转换、变化检测和区域图集拼装，直接向 VideoToolbox 提交像素缓冲。创建编码器时强制使用硬件加速，在准备完成后再次核验硬件状态。码率更新仅在 VideoToolbox 接受设置时报告热应用；尺寸、GOP 或画质变更先建立替代实例，失败保留当前实例。编码样本成功才上报能力。

显示使用原生 Metal，与 Windows 共用 Rust 生命周期接口。四槽展示纹理独立于解码参考帧，取得 drawable 后选择最新帧；三 drawable 池配合单个 GPU 未完成的提交，保留垂直同步，以 drawable 可用性控制后续提交，不等待呈现通知回调。关闭远程窗口时后台停止展示和解码，主线程保持响应，随后移除原生视图并销毁窗口。提交完成和屏幕实际显示保持不同统计语义。设备错误走原有恢复及同格式软解路径，已移除 wgpu。Apple M1 Pro 上的目标编译、Metal 离屏渲染、VideoToolbox 编解码和真实采集回归已通过，具体结果及待验收范围见[本机验证记录](macos-validation-20261206.md)。

Mac 主控可合成 Windows 被控端发送的独立光标；Mac 被控端当前继续在采集画面中包含光标，不声明独立形状采集能力。Mac 相对鼠标通过 Pointer Lock 使用相同累计位移协议，Windows 使用 Raw Input。输入租约和音频独立调度共用当前协议。

Mac 与 Windows、Mac 与 Mac 均支持文件和文件夹复制。双方开启剪贴板同步并允许控制后，先在远端激活目标文件夹，再把本机访达中的文件拖入对应的远控画面。被控端在当前前台窗口执行粘贴。旧版被控端只支持文件清单时，按远控窗口提示手动粘贴。使用访达接收时，每批最多 1 GiB。

Mac 不修改物理显示模式，支持会话内视频缩放；收到物理分辨率修改请求时回退软件缩放并返回原因。

系统声音由 ScreenCaptureKit 采集，不采集麦克风，并排除本应用播放的声音。主控通过 CoreAudio 播放，支持设备选择与不可用时回退默认设备。双方互控时仍建议至少关闭一个方向的音频，避免其他应用形成回环。

macOS 被控由当前用户进程提供，不提供开机服务或登录界面访问。按当前配置策略，运行中不检查锁屏状态；画面是否可用由 ScreenCaptureKit 的实际输出决定，采集报错按既有流程暂停并重建。受 DRM 保护的画面或声音可能无法采集。

配置位于 `~/Library/Application Support/com.vnt.remote/portable/config.json`，密码存放在 Keychain 的 `com.vnt.remote.host` 服务项中，JSON 保存引用。Keychain 无法访问或配置损坏时返回错误。日志位于相同应用数据目录的 `logs/`。

## 本地构建

需要 Apple Silicon Mac、Xcode Command Line Tools、Rust stable，以及 Node 22.13+（22.x）或 24+。Opus 使用上游 portable 源码清单经系统 C 编译器静态构建。打包 SDK 时使用 CMake 构建 C++ 示例。

```sh
npm ci
python3 scripts/build-video-deps.py
npm run dev:macos
npm run build:macos-dmg
```

`dev:macos` 构建并打开 `target/debug/bundle/macos/vnt-remote.app`，包含应用标识、权限说明和本地签名，用于测试系统权限；每次修改后重新运行即可。启动前退出旧实例。仅构建不启动可使用 `npm run dev:macos -- --build-only`。

日常重新打开已构建的应用使用 `npm run start:macos`；此命令不会重新构建或签名。

DMG 产物位于 `target/release/bundle/dmg/`。构建脚本暂存运行库和许可证，签名并校验 `.app`，再使用 `hdiutil` 生成带「应用程序（Applications）」快捷方式的 DMG。

## 验证

普通检查不采集真实屏幕、不注入输入、不修改系统剪贴板；涉及真实桌面的测试必须显式运行。

```sh
npm run lint
npm run format:check
npm test
npm run build
MACOSX_DEPLOYMENT_TARGET=14.0 cargo clippy --workspace --all-targets --locked -- -D warnings
MACOSX_DEPLOYMENT_TARGET=14.0 cargo test --workspace --exclude vnt-remote --locked
MACOSX_DEPLOYMENT_TARGET=14.0 cargo test -p vnt-remote --lib --locked

# 交互桌面：会真实抓屏，在内存中编码，不保存画面
VNT_TEST_NATIVE_GPU=1 bash scripts/test-macos-native.sh
cargo test -p vnt-capture --test desktop_idle -- --ignored --test-threads=1

# 交互桌面：为 GPUI 客户端提供静音合成视频流
MACOSX_DEPLOYMENT_TARGET=14.0 cargo run --release -p vnt-remote --example android_fixture --locked
```

打开打包的客户端连接合成流，分别验证 TCP 与混合传输模式。拖动标题栏、最大化及还原、F11 往返、最小化及恢复。打开右侧详情，检查视频区域位置和尺寸，并导出性能统计。最后重复连接和关闭，在 Retina 窗口和外接屏上检查输入坐标。完整客户端使用 GPUI 的窗口和 Metal drawable，与手动连接路径相同。`android_fixture` 默认关闭音频生成，优先使用硬件编码，帧率由连接协商。

原生剪贴板提供器回归测试使用私有测试粘贴板，不请求权限、抓屏或修改系统剪贴板：

```sh
bash scripts/test-macos-native.sh
```

发布前人工验收 Mac→Windows、Windows→Mac、Mac→Mac：TCP/UDP、双屏和 Retina/非 Retina 混用、区域框选、窗口拆分、Shift/Command/Option、拖拽和滚轮、文本/透明 PNG、系统声音及音频设备拔插。覆盖拒绝/撤销权限、锁屏、睡眠唤醒、显示器拔插、断线重连和退出。真实剪贴板、输入和音频测试只在明确准备好的交互桌面上执行。

最终需从浏览器下载发布压缩包，检查首次打开、授权及实际双机连接；本地编译、合成流和签名校验不能代替该项验收。
