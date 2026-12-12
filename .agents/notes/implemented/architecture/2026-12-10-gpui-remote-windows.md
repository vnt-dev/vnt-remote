# Agent Note: Windows 与 macOS 共用 GPUI 远控窗口

Status: implemented

## Problem

Windows 远控窗口曾把视频交换链与 WebView2 控件放入同一个窗口。用户在全屏时看到了黑闪，并选定 GPUI 路径，要求 macOS 共用全屏与窗口模式。GPUI 初版的标题栏在 Windows 上调用了未实现的拖动方法，详情占据了一整行并缩小了画面，普通最大化入口也缺失。

## Decision

`src-tauri/src/gpui_viewer.rs` 持有 Windows 和 macOS 共用的会话窗口、输入路由与控件。Windows 将媒体和控件绘制到 GPUI 的单个不透明 HWND flip-model 后缓冲，按垂直刷新提交。macOS 在现有 AppKit 主线程启动嵌入式 GPUI，在同一 Metal drawable 内先绘制视频，再加载该颜色附件绘制控件。Metal 解码复制与各观看窗口共用命令队列，解码表面随命令缓冲保留至 GPU 完成。

Windows 以原生命中测试标记标题栏中的拖动区。最大化使用系统工作区，全屏沿用独立的按钮和 F11。详情使用同一窗口右侧的半透明叠层，保持视频视口固定，并展示编码、解码、传输、音频、FEC、输入和分段延迟。分位数在取诊断快照时计算。桌面暂停与流移除释放旧画面。流重置和格式改配期间的呈现规则由后续修复持有。[视频流重置保留画面](../bug-fix/2026-12-11-stream-reset-picture.md)

主窗口通过 Tauri 命令创建 GPUI 窗口。子窗口使用原会话的解码结果和流归属，输入在活动屏幕确认后发送。最小化更新流的可见性，关闭和重连使旧会话代次失效，取消和解码队列回收在后台执行。

## Alternatives considered

- WebView 与独立原生视频层可以复用原界面与视口协议。窗口切换需要协调视频层、浏览器层和系统窗口三者的生命周期。
- 独立的原生视频窗口和控件窗口便于控制单个视频交换链。两层窗口需要同步焦点、缩放、移动和全屏状态。

## Consequences

桌面产品只保留 GPUI 的远控窗口和一套窗口输入路由。系统仍负责扫描显示和窗口管理，单表面提交的统计只描述 GPU 和窗口系统的提交阶段。GPUI 的桌面表面为 SDR，HDR 码流通过原生色调映射呈现。Mac 的交互桌面需要独立验证。

Windows 原型在双机测试中完成 12 次全屏往返并采集 2,171 个有效样本，未采到整块黑屏。用户报告后复采旧包的真实桌面，24 秒内收到 712 帧、16 个关键帧，约每 2 秒发生一次常规刷新。编码调整与 QSV 验证归属 [Windows 桌面刷新](../bug-fix/2026-12-10-windows-qsv-desktop-refresh.md)。样本位于 `.cache/uu-low-latency/desktop-20261210/`。
