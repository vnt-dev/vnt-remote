# Agent Note: Windows 与 macOS 应用内签名更新

Status: implemented

## Problem

Windows 应用内更新和 macOS 应用更新都需要客户端可验证的签名载荷。应用发布页使用 Windows Inno Setup 安装包和 macOS DMG；Tauri updater 在 Windows 以安装程序参数启动 `.exe`，在 macOS 以 `.app.tar.gz` 替换应用。把应用内更新关闭会丢失两端已有的设置页升级能力。

## Decision

Windows 发布只构建一个 `*-windows-x64-setup.exe`。[桌面更新模块](../../../../desktop/src/updates.rs) 校验版本、平台和签名，传入 `/UPDATE /R /SP- /SILENT /SUPPRESSMSGBOXES /NORESTART`。安装程序通过管理员 manifest 请求提权，显示进度，成功后重启应用。普通启动显示安装向导。发布流程为同一个安装包签名，通用 Windows updater 清单指向这个安装包。

Windows 安装版按用户偏好 `vnt.automaticUpdates` 决定是否在空闲时更新，默认关闭。主窗口初始化或用户打开开关时启动一次，随后每六小时检查稳定版。主控端正在连接、已有主控窗口、被控会话活跃或服务状态异常时，等待一分钟再检查。检查或下载失败后等三十分钟。验签成功后再检查一次，交给 Windows 服务准备升级后复核会话和开关。此时发现会话或用户关闭开关，就撤销交接并保留本次已验签的下载。启动安装失败可手动重试，避免每分钟弹出管理员确认。

macOS Release 同时发布用户下载的 DMG 和 updater 使用的 `*-macos-arm64.app.tar.gz`。归档包含完成运行库暂存和代码签名的 `.app`，Tauri updater 私钥为归档签名，清单平台标识为 `darwin-aarch64`。设置页在 Windows 安装版和 macOS 中都提供检查、下载与安装流程，Mac 安装步骤替换当前应用包。

Release job 等三个桌面平台的载荷都上传后，用 Windows 和 macOS 的签名生成 `latest.json`。下载表列 Windows setup、macOS DMG、Ubuntu DEB、三端 SDK 和可用的 Android APK。Linux 通过系统包管理器更新。

### 0.3.0 的 Mac 归档签名

[标签发布](https://github.com/vnt-dev/vnt-remote/actions/runs/52280961047)两次申请 macOS 15、[手动发布](https://github.com/vnt-dev/vnt-remote/actions/runs/52287773901)申请 macOS 26，均在分配运行器之前取消。Windows 和 Linux 来自手动发布任务。Apple M2 从同一标签的源码归档构建，按打包脚本的参数封装更新归档。一次性发布分支只处理草稿 500728277。工作流固定标签对象、源码提交和八个文件的 SHA-256。校验通过后才用发布提交中的签名工具处理 Mac 归档，签名凭据只传给这一步。最后复用清单和下载表生成脚本。常规发布仍由三个平台各自构建。

客户端切换到原生界面的约束见 [CPUI 桌面与 GPUI 窗口](../architecture/2026-12-27-native-desktop.md)。

## 关联笔记审计

- [Release 仅发布安装包和 DMG](2026-12-22-release-installers-only.md)：部分取代。本篇保留安装包和 DMG 作为用户下载项，恢复应用内更新所需的签名元数据和 macOS 归档。
- [Windows Inno 安装器原生管理员提权](../bug-fix/2026-12-23-windows-inno-elevation.md)：部分取代。本篇保留单一 setup、/UPDATE、/R 和签名清单决定，提权实现改由 Inno Setup 的管理员 manifest 完成，不再由安装器脚本重新启动自身。
- [Windows Inno Setup](2026-12-09-windows-inno-setup.md)：部分取代。本篇用一个双模式 setup 安装程序替代单独的静默 update.exe；服务升级、重启与旧 NSIS 迁移事实仍适用。
- [macOS 拖拽安装 DMG](2026-12-09-macos-dmg.md)：部分扩展。本篇保留 DMG 下载和签名流程，增加 updater 需要的 app 归档。
- [发布工作流与下载链接加固](2026-12-13-release-workflow-hardening.md)：部分重叠。该篇继续持有标签和规范下载 URL 规则，本篇将签名载荷写入 updater 清单，并保留安装包下载表的筛选范围。
- 其余活跃笔记没有跨平台 updater 载荷或双模式安装器决策。

### 配对工作站的开发构建

工作区的 `Update-VntRemote.ps1` 按安装包及 16 个程序和运行库的哈希识别同版本重建。安装前校验已配对主机、安装目录和服务命令行。运行中的客户端通过本地管理接口确认主控和被控会话数均为零。服务已停止、PID 为零且该安装目录的服务和桌面进程均已退出时，可以直接核对安装文件。遇到半启动状态、服务仍在退出或会话状态查询失败时中止更新。

安装前备份程序，重新检查进程、会话、服务启动方式和被控状态。安装器用 `--prepare-upgrade` 保存运行状态，由 `--install` 恢复。运行中升级后要求两个进程均已替换。停机更新后要求服务和桌面仍关闭。两种情况都复核应用版本、文件哈希、配置、设备标识与服务状态文件。线上更新签名和发布流程独立执行。

## Alternatives considered

- 在托管 Mac 上重跑可以让打包与签名在同一台机器完成。两种镜像的三次发布尝试都没有启动编译。改用实机构建后需要分别核对源码、DMG、归档和 SDK，归档或安装包重新生成时必须重新验收并核对摘要。

- 单靠 Tauri 的 passive 模式可以省去额外参数。插件 2.14 给 exe 传入的 `/P` 属于 NSIS 参数，Inno Setup 仍会打开交互向导。使用 Inno 的 `/SILENT` 让用户看到安装进度，`/NORESTART` 防止系统在更新后自动重启。
- 只在开始下载前检查空闲状态能减少服务调用。下载和验签期间用户可能建立远控会话，因此在启动安装程序前复核。已经启动的安装由 Windows 接管。
- 两个平台都只提供 DMG 或 setup 并让用户手动替换，可以取消签名 updater 载荷；这会移除已有应用内更新能力，因此保留签名更新。
- Windows 继续构建独立 update.exe，Tauri updater 可直接使用已有的静默 Inno 模式；这会为同一 Windows 版本维护两份安装器，因此 setup.exe 同时处理交互与 updater 启动。
- macOS 让 Tauri updater 下载 DMG，可以复用用户下载包；Tauri 的 macOS updater 解包格式是 `.app.tar.gz`，因此 Release 保留 DMG 并额外上传签名归档。

先把停用的服务启动就能沿用运行中检查，但会改变远端设备的可用状态。停机更新只在确认服务和桌面同时关闭时执行。该路径能验证落盘内容，运行中的会话验收需要对应的在线实例。

## Consequences

Windows 只有一个安装程序文件，手动安装和应用内更新共用同一载荷。macOS 用户可继续从 DMG 安装，也可在应用内更新。两端发布都依赖 Tauri updater 私钥和密码，Release 还要提供可公开下载的签名更新载荷与 `latest.json`。Windows 安装会触发 UAC 服务升级；macOS updater 会退出应用并替换 `.app`。

自动检查随主窗口运行，依赖发布仓库最新稳定版提供的更新清单和系统提权确认。未发布的开发包通过已有管理连接单独部署，核对传输哈希、设备上运行的程序和服务。

## Verification

[Windows 0.3.0 安装验证](https://github.com/mc373906408/vnt-remote/actions/runs/52254054793/job/161591857833)覆盖 0.2.1 自动启动服务的运行中升级和手动启动服务的停机重装。两次都核对了 16 个二进制文件、配置、设备标识和共享开关。兼容性检查用当前公钥验证 0.2.0 与 0.2.1 的 Windows 和 Mac 更新载荷，四份原件均通过，每份改变一个字节后均被拒绝。

Apple M2 上用打包脚本的归档参数生成 0.3.0 的 `.app.tar.gz`，解压后逐文件对比应用包、核对 arm64 和版本，执行 `codesign --verify --deep --strict`。应用代码签名覆盖包内文件，更新器另行验证整个压缩归档的 Minisign 签名和受信任的文件名、版本。

M2 核对 `de83376` 源码归档的哈希后，在独立目录从空的 Cargo 构建目录编译。挂载后的应用与更新归档逐文件相同，主程序和动态库的最低系统版本均为 14.0。SDK 的 CMake 示例重建后报告 0.3.0，25 个 ABI 函数可以解析，三轮引擎创建、查询、销毁通过。三件产物传回发布机并上传草稿后，分别与 M2 的 SHA-256 一致。

手动运行 Checks 时按平台选择验收环境。Windows 使用干净的托管运行器执行 [原位升级测试](../../../../scripts/test-windows-upgrade.ps1)。0.3.0 的基线为 0.2.1 发布安装器，按发布附件的 SHA-256 校验后安装并启动服务。覆盖安装后核对新服务进程、启动方式、安装目录和每个二进制文件。停服并改为手动启动后再装一次。两次都检查配置、设备标识和被控开关的文件哈希。运行器的无交互测试覆盖服务，桌面登录后的设备列表和连接行为需单独验收。

Windows [Checks 52162105801](https://github.com/mc373906408/vnt-remote/actions/runs/52162105801/job/161297211555) 在提交 `8acc7fc` 上完成运行中升级及停机重装，两次均核对配置、设备标识、共享开关和 16 个二进制文件。随后 Clippy 拒绝旧设置导入用的固定长度分组。UTF-16 解析现在把完整的双字节组和残余字节分开，遇到截断仍报错。

Windows 手动检查归档通过升级验证的安装器和 SDK。SDK 解包后用包内 C++ 示例加载 DLL 并核对版本。macOS 检查将 DMG 与 SDK 分开归档，解包后检查架构、签名和示例链接路径，Apple Silicon 运行器另行加载动态库并核对版本。

updater manifest 单元测试覆盖 Windows setup 和 macOS app archive 两个平台、标签与仓库校验以及签名必填。桌面单测检查稳定版本选择和平台匹配。Inno Setup 使用同一个脚本编译单一 setup 文件。用旧版安装验证签名交接、服务状态和重启。macOS 发布构建在配置签名凭据时生成并签名 `.app.tar.gz`。
