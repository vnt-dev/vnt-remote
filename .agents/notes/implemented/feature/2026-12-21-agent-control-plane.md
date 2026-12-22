# Agent Note: 本机 Agent 控制面

Status: implemented

## Problem

AI Agent 只能通过桌面窗口和辅助功能树操作 VNT Remote。设备发现、连接状态、视频健康和会话关闭都依赖人工点击或解析本地化日志；窗口不可见时，Agent 无法可靠重连或判断画面是否真的在传输。

## Decision

桌面应用启动时创建独立的 `agent` 目录和 JSONL 控制端点，不复用媒体 WebSocket 或单实例唤醒 socket。端点使用随机 bearer token；Unix 下目录与文件分别设为 `0700` 和 `0600`，Windows loopback 端点依赖 AppData 的继承 ACL。Tauri setup 不保证位于 Tokio reactor 中，因此 Agent 与单实例的标准监听器都交给 Tauri async runtime 任务后再转换并开始监听；直接在 setup 里调用 `tokio::net::*::from_std` 或 `tokio::spawn` 会缺少 reactor。协议提供版本化响应、稳定错误码、请求 ID 和有限的幂等键缓存。Codex 使用者通过仓库内 `.agents/skills/vnt-remote-control/` 获取可发现的操作说明和独立 Node 客户端；全局安装只复制这份仓库技能，不另设一套调用协议。

第一版开放只读诊断与受控的会话生命周期：能力查询、服务端配置/设备发现、被控状态、会话列表、健康快照、打开会话和幂等关闭会话。键鼠输入只有在 `control=true`、`confirm=true` 时签发短期 lease，并且每个批次都校验 lease、会话状态、屏幕路由、坐标和事件上限；`emergencyStop` 会撤销 lease 并复用现有 ResetInput。Skill 附带的 Node 客户端将短期 lease 存在 Agent 目录的哈希文件中，Unix 文件权限为 `0600`，调用输入/续租时自动注入，输出始终删除 token，急停或关闭会话后删除缓存。剪贴板、文件和 SAS 仍未开放。Agent 打开的连接沿用现有 UI 会话和协议认证，不绕过 VNT 的密码、房间或 P2P 安全校验。

## Alternatives considered

- 复用 Tauri `invoke`：只对 WebView 可见，外部 Agent 没有稳定入口。
- 复用媒体 WebSocket：媒体协议不是控制协议，扩大权限面且会把 token、帧流和生命周期耦合在一起。
- 直接暴露远程端口：会绕过配置 profile 和本机权限边界，不接受任意公网目标。
- 只留 API 文档与临时命令：Agent 要反复重建目标匹配、只读默认和会话清理流程，因此提供可发现的 Codex Skill 与同源 CLI。

## Testing

新增 Agent API 单元测试，覆盖随机 token 形状、Agent 安全默认值、会话参数校验、版本化错误响应、健康状态和输入边界。`cargo test --locked -p vnt-remote --lib -- --test-threads=1` 通过（31 passed），`cargo check --locked -p vnt-remote` 与 `npm run dev:macos -- --build-only` 通过。安装后的客户端通过真实本机端点调用 `capabilities`、`devices.list` 和 `sessions.list`；Node mock 另验证租约脱敏、短时缓存、自动注入、Unix 权限及急停清理。Skill 快速校验、Prettier、`node --check` 和三项 Note 门禁通过。接口说明见 `docs/agent-api.md`；Codex Skill 的脚本是客户端唯一实现，`scripts/vnt-agent.mjs` 保持 npm 命令入口。

## Consequences

同一用户下的 Agent 可以脱离 AX/UI 自动发现 VNT 设备、打开会话、轮询健康快照、发送受限输入和清理会话；安装 `$vnt-remote-control` Skill 后可由 Codex 发现并按该流程调用。当前版本仍需要图形渲染器显示视频，且只有包含 Agent API 的本地构建才会启动端点；只读默认、短期 lease 和紧急停止共同保持低风险边界，后续可在同一协议上增加剪贴板/文件的独立 capability，而无需让 Agent 解析窗口文本。
