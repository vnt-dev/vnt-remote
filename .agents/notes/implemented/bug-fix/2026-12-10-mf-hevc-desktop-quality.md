# Agent Note: Media Foundation HEVC 桌面画质档位

Status: implemented

同一实际视频载荷的 CBR/VBR 对照、IDR 峰值及 Intel QSV 码控见 [桌面画质与发帧延迟](../architecture/2026-12-10-bounded-desktop-rate-control.md)。

## Problem

用户在 Windows 远控拖动窗口时看到明显的压缩伪影。用户实测 14 Mbps 仍可见噪点，30 Mbps 未见噪点，中间档位待测。录屏显示 HEVC 硬编，MF 硬编此前固定请求 `QualityVsSpeed=0`，给同码率下的编码质量留下了调整空间。

## Decision

新建或重建 Windows Media Foundation HEVC 硬编时，按最多 1920×1080 像素、最多 30 fps、目标码率不超过 14,000 kbps 的范围请求 `CODECAPI_AVEncCommonQualityVsSpeed=50`。其余 MF 规格使用速度档。码率热更新沿用当前实例的画质档位，以减少重建和首帧停顿。配置同时请求 CBR、低延迟和零 B 画面，画质属性由厂商驱动决定能否应用。

## 关联笔记审计

- [原生媒体链路](../architecture/2026-12-05-uu-media-pipeline.md)补充 MF 桌面档位的适用范围。GPU 输入、压缩参考链和媒体队列约束继续适用。
- [媒体预算修复](2026-12-09-windows-media-budget.md)继续持有运行时码率的真实回读与重建契约。本篇只改变实例配置时的编码速度和画质选择。
- [色度与 HDR 契约](../architecture/2026-12-08-independent-chroma-hdr.md)管理像素格式和高帧率，macOS 吞吐笔记管理 VideoToolbox。两者的选择均继续适用。

## Alternatives considered

- 启用 Media Foundation 的 `DisplayRemoting` 场景提示，配置简单，驱动有机会按桌面内容分配码率。本机 Intel 在 2、4、6 Mbps 生成了逐字节相同的 HEVC 码流。
- 以更小的分辨率换取更多的单位像素码率。回放对照时部分低码率档位的 SSIM 有小幅收益，桌面细字与分辨率偏好受采样变化影响。改用同分辨率的编码档位。
- 使用 `QualityVsSpeed=75`。样本的 SSIM 略高于 50，选择 50 作为本轮的默认档位，给实时编码留出余量。

## Testing

将用户录屏中的桌面部分作为同一输入，统一重采样为 1920×1080、30 fps，用本机 Intel Media Foundation HEVC 分别编码，每档 167 帧。以回放输入为参考，`QualityVsSpeed` 从 0 到 50 后，2、4、6、14 Mbps 的 SSIM 分别从 0.9442、0.9619、0.9703、0.9844 变为 0.9493、0.9659、0.9733、0.9851。14 Mbps 档实际视频载荷由 14.65 Mbps 变为 14.62 Mbps，30 Mbps 档 SSIM 从 0.99117 到 0.99124。30 Mbps 对照支持在高码率保留速度档。数据来自录屏二次编码，录制机器的真实原始画面、UU 编码器设定和 14 至 30 Mbps 间的可见噪点阈值仍待验证。

MF 单元测试覆盖 HEVC 硬件档位以及超出码率、像素和帧率范围的回退。

## Consequences

在测量的码率和输出尺寸下，平衡档减轻了部分压缩伪影。它增加编码负载，同一轮未限速的 1080p30 输入在 14 Mbps 下由约 103 fps 降到约 47 fps。测试包含文件读取和转码，真实会话的采集、GPU 搬运、网络和输入响应需单独验收。
