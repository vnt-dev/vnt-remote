# Agent Note: 设置页管理 Agent Skill 安装

Status: implemented

## Problem

仓库内已有 VNT Remote Control Skill，但用户需要手动复制到 Codex 用户技能目录才能发现和调用；应用设置页没有安装状态，也没有安全卸载入口。

## Decision

在设置页增加「AI Agent / 安装 VNT Remote Agent Skill」开关。Tauri 命令读取 `CODEX_HOME`，未设置时回退到当前用户 Codex 目录，并将 Skill 安装到 `skills/vnt-remote-control`。Skill 文档、OpenAI 元数据和 Node 客户端以编译期嵌入的仓库内容为唯一来源；开关打开时安装或更新这三份文件，关闭时只移除内容仍与内置版本一致的托管文件，用户编辑过的 Skill 文件和目录中其他内容都会保留。目标目录或其 Skill 子目录为符号链接时拒绝写入/卸载，避免意外沿链接操作其他位置。

## Alternatives Considered

- 让用户手工复制仓库目录：离开源码仓库安装后不易发现更新，也没有设置页状态。
- 运行 shell 安装器：会引入外部进程、参数转义与终端环境差异，直接通过本地 Tauri 文件操作更简单。
- 关闭时递归删除整个 Skill 目录：会删除用户可能放在同一目录中的自定义文件，因此只删除应用管理的三份文件并清理空目录。

## Testing

- `cargo test --locked -p vnt-remote --lib agent_skill::tests -- --test-threads=1`：安装/卸载、用户修改保留与符号链接保护共 3 项通过。
- `npm run build` 与 `npm test`：通过（165 项）。
- `npm run lint -- --ignore-pattern '**/.tmp/**'`：通过；本地 `.tmp` 中存在多个克隆工程，执行 lint 时需排除该临时目录。
- `cargo fmt --all -- --check` 与 `git diff --check`：通过。

## Consequences

用户可从应用设置页显式安装或卸载 AI Agent Skill，不需要手动复制文件。开关只管理其安装目录中的 Skill 文档、元数据和 CLI，不修改用户 Codex 的其他配置，也不会替 Agent 预先授予远程控制租约。
