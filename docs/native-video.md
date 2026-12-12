# 原生视频构建与验证

Windows x64 使用 Rust MSVC、D3D11VA 和 D3D11，macOS 14+ arm64 使用 Xcode clang、VideoToolbox 和 Metal。两端共用 GPUI 远控窗口和 Rust GPU 接口。视频与控件绘制到同一窗口表面。FFmpeg 解码库由应用进程内加载。架构和验证范围见[低延迟实现](low-latency.md)。

## 构建

Windows 安装 Visual Studio C++ 桌面开发工具、Windows SDK、Python 3.12，以及 MSYS2 的 make/nasm/pkgconf/diffutils。默认 MSYS2 路径为 `C:/msys64`，可用 `VNT_MSYS2` 指定。FFmpeg/dav1d 由 MSVC 编译，MSYS2 提供构建工具；Rust 编译既有编码模块时也须能在 PATH 找到 nasm。

macOS 安装 Xcode command-line tools、Python 3.12、nasm 和 pkg-config。

```sh
python scripts/build-video-deps.py
npm ci
npm run build
cargo check -p vnt-remote
npm run build:portable
```

源归档版本与 SHA-256 固定在 `scripts/build-video-deps.py`，源码、工具和 SDK 位于 `.cache/native-video`。`VNT_VIDEO_SDK` 可覆盖 SDK 路径，`--force` 重新配置 FFmpeg。复现时使用独立缓存和相同 MSVC/SDK 或 Xcode 版本；固定源码不保证不同系统工具链输出逐字节一致。

Windows ZIP 和安装包携带 avcodec/avutil、VPL Dispatcher DLL、app-local CRT 和许可证。macOS dylib 位于 `Contents/Frameworks`，使用 `@rpath`，先签 dylib 再签 app；开发产物保留本地 SDK rpath。

## 自动验证

```sh
npm test
cargo test -p vnt-render
# 交互桌面上的真实解码、颜色、裁剪、缩放与生命周期
cargo test -p vnt-render -- --include-ignored --nocapture --test-threads=1 --skip windows_full_size_interframe_benchmark
# Windows 交互桌面上的 GPUI 窗口交换链和全屏
cargo run -p vnt-remote --release --example windows_gpui_present --locked
# 完整尺寸帧间码流；仅开发生成器需要带 libx264 的 FFmpeg CLI
python scripts/generate-video-benchmark.py
cargo test -p vnt-render --release windows_full_size_interframe_benchmark -- --ignored --nocapture
# Mac 原生采集、GPU 编码和显示；须在 Mac 上显式运行
VNT_TEST_NATIVE_GPU=1 bash scripts/test-macos-native.sh
```

内置码流使用合成色块。GPU 颜色校验的像素回读仅在测试中，正式硬解路径保持原生纹理。能力检查必须实际解码并导入一帧，表示对应样本的能力；分辨率、profile、10-bit 与驱动恢复仍须实机覆盖。

软件解码继续支持 H.264、HEVC 和 AV1；AV1 软件解码使用 dav1d。解码支持不依赖远端编码方式，Windows 的 AV1 编码能力只在本机硬件编码器通过探测后上报。

## 计时与验收边界

解码、等待提交、交换链获取、CPU 提交和收包至提交分别计时。复制租约保持到 GPU 完成，只有后端提供 GPU 时间戳时才报告 GPU 绘制耗时。present 成功仅表示提交，真实输入到显示须用显示时间戳或高速摄影，不能由提交时间推算。

验收覆盖 H.264/HEVC/AV1、软解、硬件初始化或运行中失败、尺寸变化、设备丢失、关键帧恢复、多屏、不同 DPI、标题栏拖动、最小化、最大化、全屏、详情叠层和反复连接。性能与资源测试记录帧间隔、CPU、显存、阶段延迟和输入到显示分位。各平台的目标构建、双机交互、长期运行和干净系统安装分别记录。

平台功能和构建入口见 [macOS](macos.md) 与 [Windows 服务](windows-service.md)；当前包身份及已执行检查见[交付记录](native-cleanup-20261205.json)。
