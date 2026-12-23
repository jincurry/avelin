# Avelin · 初栖

**用 Rust 原生界面，为 Windows 和 macOS 应用构建可品牌化的离线安装器。**

A Windows and macOS installer toolkit with a native Rust UI and deployment engines.

Avelin 使用 TOML 描述产品和品牌。Rust CLI 在目标系统上构包，GPUI Kit 绘制安装界面。当前处于**开发者预览阶段**。

| 目标平台 | 开发者提供 | 用户拿到 | 接入指南 |
|---|---|---|---|
| Windows x64 | 含 EXE 的应用发布目录 | 单个 Setup.exe | [Windows 接入](docs/getting-started.md) |
| macOS | 已编译的 .app，可附带独立的可选应用 | 带品牌向导或拖拽安装的 DMG | [macOS 构建、安装与维护](docs/macos.md) |

macOS 向导安装到当前用户的 `~/Applications`，可升级、修复、恢复、卸载、更改组件及检查 HTTPS 更新。拖拽模式只分发原应用。可从源码构建，或使用 macOS 工作流提供的 [Apple Silicon 开发工具和离线演示](docs/macos.md)。现有 Windows Release 不含 Mac 组件。

## Windows 能力

- 配置初始化、资源检查、单 EXE 构建，默认分块压缩与文件内容去重。
- 中英界面、浅深主题、PNG 品牌图标与文案覆盖。
- 当前用户或全用户安装、明确的管理员提权、按资源归属卸载。当前用户升级会复用校验通过的未变文件。
- 桌面/开始菜单快捷方式、显式静默入口、成功后手动启动。
- 安装取消、任务日志、安装记录、结果核验和只读诊断。
- Rust 中断事务的显式恢复；同版本修复缺失资源，默认保留修改内容。
- 可选组件清单、按组件部署、升级继承选择、同版本增删组件。
- 系统“更改”维护入口；运行应用/文件占用提示，关闭后重新检查。
- 应用前置运行库检测、HTTPS 版本检查、可选差分下载与完整包回退。
- 卸载保留未知用户文件和已修改的受管资源。
- `build` 使用原生 Rust worker 构包和部署，工具链只需 Windows x64 组件。

Windows CLI、GUI runtime 和 Rust worker 均面向 Windows x64。全用户安装、运行库检测和在线更新按应用配置开启，详见[Windows 部署指南](docs/windows-deployment.md)。差分下载会先重建并校验完整 Setup，安装前仍需确认。尚未提供服务、驱动或后台自动安装。恢复边界见[兼容约定](docs/compatibility.md)。

## 下载预览工具包

[v0.1.0-preview.1](https://github.com/jincurry/avelin/releases/tag/v0.1.0-preview.1) 提供 Windows x64 ZIP 与 SHA-256。解压后 `bin/` 内 CLI、runtime、worker 可配套构包，无需从源码编译；另附 Nimbus 演示 Setup、文档和第三方材料。该预览版未签名，校验与使用步骤见 Release 说明及包内 README。

当前源码已支持[可选组件](docs/optional-components.md)、[系统维护入口与占用检查](docs/windows-maintenance.md)以及[运行库、在线更新与全用户安装](docs/windows-deployment.md)，提供[组件示例](examples/components/README.md)和[部署配置示例](examples/windows-features/README.md)。上面的已发布 `v0.1.0-preview.1` 二进制不包含这些新增功能，体验时需配套构建当前源码。

## 在 Mac 上构建

准备 Rust stable 和带 Metal 工具的 Xcode。以下命令以当前架构的应用为例。

```sh
cargo build --locked --release -p avelin-cli -p avelin-mac --bins
target/release/avelin-cli init --target macos --directory project \
  --bundle ./MyApp.app --app-id com.example.myapp --name MyApp --app-version 1.0.0
target/release/avelin-cli build --target macos --config project/avelin.toml --output MyApp.dmg
```

应用 ID 和版本必须与应用内的 Info.plist 一致。开发镜像使用临时签名，尚未接入 Developer ID 签名和公证。详见 [Mac 示例](examples/macos/README.md)。

## 在 Windows 上构建

需要 Windows x64、PowerShell 7.2+、Rust MSVC 工具链、MSVC Build Tools 和 Windows SDK。构建工具只需 x64 目标。

```powershell
# 检查已安装工具，不自动安装或更新
pwsh -NoProfile -File scripts/doctor.ps1

# 格式与源码测试，不执行安装器
pwsh -NoProfile -File scripts/check-source.ps1

# 构建 GUI runtime、CLI、Rust 引擎和样例
cargo build --locked --release -p avelin-engine -p avelin-cli -p avelin-app --features avelin-app/gui --bins
```

环境准备和从零生成样例 Setup 见[开发指南](docs/development.md)。构建不会自动安装；完整验收脚本会创建实际测试资源，执行前请阅读说明。

分发可复用的 Rust 开发工具包时，使用 `scripts/package-rust-devkit.ps1`，并通过 `scripts/Verify-RustDevKit.ps1` 校验。`scripts/ci-rust-windows.ps1` 串联源码构建、工具包与真实流程验收，另有 GitHub 托管 Windows 工作流。参数及步骤见[维护与发布](docs/releasing.md#rust-工具包)。

已有发布目录可用 CLI 初始化配置：

```powershell
avelin-cli init --directory ./MyInstaller --app-id com.example.myapp --name MyApp --app-version 1.0.0 --entry MyApp.exe --payload ./MyAppDist
avelin-cli check --config ./MyInstaller/avelin.toml
```

`avelin-cli` 需在 PATH 中，或改为实际 exe 路径。使用同次构建的 runtime 和 Rust worker 生成原生包：

```powershell
& './target/release/avelin-cli.exe' build `
  --config ./MyInstaller/avelin.toml `
  --runtime ./target/release/avelin-app.exe `
  --rust-worker ./target/release/avelin-engine.exe `
  --output ./MyInstaller/output/MyApp-Rust-Setup.exe
```

当前源码默认构建 P002 载荷，按块选择 zlib 压缩或原样保存，相同文件内容只存一次。旧格式可加 `--legacy-payload`。原始载荷和每层嵌入区域仍各限 1 GiB。构建统计与容量计算见 [CLI 参数](docs/cli.md#载荷格式与统计)，增量发布示例见[Windows 部署指南](docs/windows-deployment.md#发布差分更新)。

## 代码结构

| 路径 | 职责 |
|---|---|
| `apps/avelin-cli` | 配置、载荷清单和原生载荷构包 |
| `apps/avelin-app` | GUI/静默入口、协调器、进程通信和结果核验 |
| `apps/avelin-mac` | Mac 向导、静默部署和维护入口 |
| `crates/avelin-macos` | 应用包校验、事务、恢复、修复和完整镜像更新 |
| `crates/avelin-core` | 模型、协议、路径检查和包格式 |
| `crates/avelin-engine` | 原生 Rust 部署、归属卸载、持久事务、恢复和修复 |
| `crates/avelin-ui` | GPUI 视图、语言和交互 |
| `packaging` | 公开文档清单和第三方材料输入 |
| `examples` | 样例配置、品牌和升级数据 |
| `scripts` / `tests/harness` | 开发工具和显式验收入口 |

[架构](docs/architecture.md) · [文档目录](docs/README.md) · [路线图](docs/roadmap.md) · [贡献指南](CONTRIBUTING.md)

恢复与修复的使用方式、原包要求及冲突处理见[维护操作指南](docs/maintenance.md)。旧版非 Rust 安装需用原卸载器卸载后再安装新包；当前版本不再提供跨引擎迁移。历史中断记录不会自动补出新恢复协议所需证据。

## 项目状态

当前源码仅保留 Rust 引擎，安装、升级、组件更改、卸载、恢复和修复共用同一条执行链。[开发指南](docs/development.md)提供本机性能对照方法与验收入口。请使用新测试产品 ID 和目录验证自己的应用，按交付要求另行验证签名和目标环境。

个人环境报告、历史内部评审、原型和生成产物不进入源码提交。当前不承诺长期稳定 API 或任意历史包兼容，具体行为以公开契约为准。

## 许可证

Avelin 自有代码和文档采用 [MIT](LICENSE)，署名为 Avelin contributors。第三方文件保留各自许可证，见 [NOTICE](NOTICE.md) 和[第三方材料](docs/third-party.md)。
