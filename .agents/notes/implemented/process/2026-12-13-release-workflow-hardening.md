# Agent Note: 发布工作流与下载链接加固

Status: implemented

## Problem

Beta 6 草稿曾把已存在的版本标签显示为 `untagged-*`。下载说明从草稿附件 URL 生成表格，因此页面可能留有不能用于正式标签的临时链接。Windows 工作流也使用已弃用的 MINGW64 环境和运行 Node.js 20 的 GitHub Actions。

## Decision

直接在源码仓库创建 Release 草稿时，`gh release create --verify-tag` 检查远端是否已有构建用的标签。单独的发布仓库可以在 `RELEASE_TARGET` 上创建同名标签，安装包仍从源码仓库的标签构建。预发布版本使用 `--prerelease --latest=false`。判断版本时先去掉 `+` 后的构建元数据，避免将含连字符的构建号误判为预发布。

下载表由发布仓库、标签和已筛选出的附件名构建 Windows、macOS、Android 的地址。草稿附件给出临时地址时，首次写表和重跑都会生成规范链接。

Checks 与 Release 使用运行 Node.js 24 的 checkout、setup-node、setup-python、upload-artifact Actions，Windows MSYS2 选择 UCRT64。两个 Rust protobuf 构建 crate 已锁定 `protoc-bin-vendored`，因此移除冗余的 `setup-protoc` 安装步骤。

## 关联笔记审计

[发布目标默认跟随仓库主分支](2026-12-12-release-target-default-branch.md)说明默认分支和 `target_commitish` 的来源。[Windows 原生 SDK 的 MSVC 与 MSYS2 工具顺序](../bug-fix/2026-12-07-windows-sdk-tool-order.md)约束编译器和工具的搜索顺序。两者与本篇部分重叠，保留并互链。Windows 安装包和 macOS 镜像的筛选规则独立于下载地址的生成。没有发现同一问题的活跃提案或拒绝记录。

## Alternatives considered

- 所有仓库都校验远端标签能统一创建命令，但独立的发布仓库可能只保存发行包，要求它提前打标签会破坏原有跨仓库流程。
- 沿用 GitHub 在草稿上传后返回的附件 URL 可少传递标签数据，但 Beta 6 复现了草稿链接仍引用 `untagged-*` 的情况；以发布标签和附件名构建地址能在重跑时纠正它。
- 忽略 MINGW64 弃用警告能减少工作流改动，但会继续使用被废弃的环境；改用 UCRT64 保留 MSYS2 工具链并消除这个警告。
- 保留 `setup-protoc` 可以继续独立下载 protoc，但构建已使用 vendored 二进制，额外安装步骤既重复又引入运行 Node.js 20 的 action。

## Testing

`scripts/release-notes.test.mjs` 的 12 项测试通过，覆盖附件筛选、Android APK、DMG 顺序、重建已有表格、规范标签 URL 和 `untagged-*` 链接修复。用两个仓库已发布的 Beta 6 附件重建下载表，六个链接与公开页面一致。将表格中的版本替换成 `untagged-draft` 后再次生成，完整正文与原文一致。

## Consequences

同仓库发布时，缺失的标签会阻止创建草稿。跨仓库发布仍需保证目标分支或提交有效。下载表可以在草稿阶段生成，附件公开后链接才可供访客下载。Windows 构建使用 Cargo 锁定的 protoc，原生 SDK 的工具顺序仍由构建脚本负责。
