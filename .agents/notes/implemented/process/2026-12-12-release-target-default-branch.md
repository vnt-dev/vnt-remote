# Agent Note: 发布目标默认跟随仓库主分支

Status: implemented

## Problem

Release 工作流创建新版本时把 `main` 作为默认 `target_commitish`，但仓库默认分支名为 `master`。当预发布标签尚无 Release 时，创建请求以 GitHub API 422 拒绝；已有 Release 的重复构建会掩盖此配置错误。

## Decision

Release 工作流优先采用显式 `RELEASE_COMMITISH` 仓库变量，否则从 `github.event.repository.default_branch` 读取当前仓库默认分支。标签已存在时，构建和资产仍以标签指向的源码为准；该值只作为新建 Release 的目标分支元数据。这样同一流程可在默认分支为 `master` 或 `main` 的发布仓库运行，无须为分支重命名修改 YAML。[发布工作流与下载链接加固](2026-12-13-release-workflow-hardening.md)补充同仓库强制验证既有标签及预发布更新渠道标记，不改变此分支目标规则。

## Alternatives considered

- 将默认值改为 `master` 可直接修复当前仓库，也不需新增 GitHub 配置；但仓库重命名默认分支后会再次失败，故读取仓库事件中的默认分支。
- 为仓库配置 `RELEASE_COMMITISH=master` 可在不改工作流的情况下修复这次发布；该值会隐藏可由事件元数据直接提供的事实，并要求每个目标仓库单独维护，因此只保留它作为显式覆盖。

## Testing

首次 Beta 5 标签构建复现 GitHub API 422 `Release.target_commitish is invalid`，原因为默认值 `main` 与仓库的 `master` 不一致。将标签更新到包含动态默认值的提交后，通过 Release 工作流创建预发布、构建并验证附件；完整结果在同一轮发布完成后补入。

## Consequences

没有覆盖变量时，分支名称跟随触发工作流的仓库元数据；有覆盖变量时，发布维护者仍可指定其它有效分支。标签与构建提交保持不变，工作流不再因为仓库默认分支改名而使用无效目标。目标分支的自动推导只适用于 push 或 workflow_dispatch 事件携带 repository 元数据的触发方式。
