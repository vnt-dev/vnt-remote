# Release 与应用内更新

公开仓库及默认更新源为 `vnt-dev/vnt-remote`。普通 push 不运行 Checks，PR 运行校验。推送 `v*` 标签或手动运行 Release 会构建 Windows x64 安装包和免安装 ZIP，以及 macOS arm64 DMG 和免安装 ZIP。

## 首次配置

使用 Tauri updater 签名私钥、公钥及私钥密码。私钥与密码保存在仓库外的受保护位置；对应公钥写入 `src-tauri/tauri.conf.json` 的 `plugins.updater.pubkey`。

在运行工作流的 GitHub 仓库 Settings → Secrets and variables → Actions 中添加：

- Secret `TAURI_SIGNING_PRIVATE_KEY`：私钥文件的完整内容。
- Secret `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`：密码文件内容。
- 可选 Variable `RELEASE_REPOSITORY`：发布目标，默认 `vnt-dev/vnt-remote`。工作流会同步生成对应更新地址。
- 可选 Variable `ANDROID_RELEASE_REPOSITORY`：安卓发布仓库，默认 `vnt-dev/vnt-remote-app`。生成下载表格时查询与桌面端完全相同的版本标签（例如 `v0.1.0`），仅在该 Release 已发布且包含 `arm64-v8a` 或 `x86_64` 的 Release APK 附件时加入安卓下载链接（不列出通用 APK）；找不到对应 Release、仍为草稿或没有 APK 时跳过安卓。查询遇到其他错误时会报错，便于发现权限或网络问题。表格按照仓库、标签与附件名生成下载地址，不使用草稿附件返回的临时链接。
- 如果从私有源码仓库向公开仓库发布，还需 Secret `RELEASE_TOKEN`，授予目标仓库 Contents 读写权限。在公开仓库自身发布可使用自带 `GITHUB_TOKEN`。
- 跨仓库发布时，安装包从源码仓库的版本标签构建。发布仓库可以在发布时创建同名标签。目标分支默认使用源码仓库的默认分支名，若两边分支名不同，请将 `RELEASE_COMMITISH` 设为发布仓库中已有的分支或提交。

私钥和密码不要提交到 Git。请备份并保留同一套密钥；更换公钥后，旧安装程序不能验证新密钥签名的更新。这些是更新包签名密钥，不是 Windows Authenticode 证书。

## 发布

1. 将根目录 `package.json`、`Cargo.toml` 的 workspace 版本与 `src-tauri/tauri.conf.json` 版本改成同一个值；同步 npm/Cargo 锁文件中本项目的版本。
2. 提交后创建并推送相同版本标签，首版为 `v0.1.0`。手动运行 Release 时填写源码仓库中已有的版本标签。直接在源码仓库发布时，创建草稿前会用 `--verify-tag` 检查远端标签是否存在。
3. 工作流验证版本一致并创建 **Draft Release**。包含 SemVer 预发布标记的标签同时使用 prerelease 和 `latest=false`，不取代稳定更新源。Windows 作业上传交互式 Inno 安装包、静默 Inno 更新包、更新包 `.sig`、通用 Windows x64 `latest.json` 和免安装 ZIP。macOS 作业上传 DMG 和免安装 ZIP。
4. 两个平台上传成功后，工作流自动在现有 Release notes 末尾追加系统版本、架构、安装类型与实际附件下载链接的表格，并在安卓同标签 Release 已发布时加入其 APK 下载链接。重跑时更新已有下载表格，可以补入稍后发布的安卓附件。上传和更新说明均保留已有 Release title 及表格之外的说明。
5. 检查产物后在 GitHub 发布该草稿。稳定版发布后，已安装客户端即可从设置页检查更新。预发布版本不作为 latest 稳定更新源。

本地 `npm run build:installed` 可构建未签名的交互式安装包和静默更新包，无需 updater 私钥。发布时设置上述两个 `TAURI_SIGNING_*` 环境变量、`RELEASE_TAG`，运行 `node scripts/prepare-release.mjs`，再运行 `npm run build:installed`、`npm run tauri -- signer sign --app-version <版本号> <静默更新包路径>`，并通过 `node scripts/generate-updater-manifest.mjs` 生成更新清单。

## 应用内更新

设置页提供检查更新、下载更新、安装更新。下载完成并通过签名验证后才显示安装按钮。失败可重试；没有 Content-Length 时显示不定进度条与已下载字节数。

更新对象与进度保存在模块级状态中。页面切换不取消下载，侧栏持续显示下载进度和待安装状态，返回设置后继续展示。关闭整个应用会结束本次下载，不支持跨重启断点续传。

安装会退出主界面和控制窗口，由 Inno Setup 提权并执行服务升级钩子。公开安装包提供交互向导；应用内更新下载并验证静默 Inno 更新包签名，再通过 Tauri 更新器启动该安装包。通用 Windows x64 清单目标兼容当前 Inno 安装版；旧 NSIS 安装版在找不到 NSIS 专用目标时也会回退到通用目标完成迁移。升级本机被控服务可能中断连接。更新资源必须可匿名 HTTPS 访问，客户端不内置 GitHub Token。

端到端验收需要先发布一个签名的新版本，再从较旧的已安装版本依次检查、下载、切换页面观察进度、安装并确认应用版本及被控服务状态。

## macOS 发布

macOS 使用 `macos-15` Apple Silicon runner，运行 `npm run build:portable`。打包脚本将完成运行库暂存与签名的 `.app` 封装成 `*-macos-arm64.dmg` 和 `*-macos-arm64-portable.app.zip`。DMG 提供「应用程序（Applications）」快捷方式。macOS 应用默认采用 ad-hoc 签名，升级通过下载新版并替换应用完成。首次运行与授权步骤见 [macOS 文档](macos.md)。
