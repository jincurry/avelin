# 在 macOS 打包、安装与维护应用

当前是开发者预览。Avelin 接收一个已编译、可以在目标 Mac 上运行的 `.app`。应用的构建、业务数据迁移和版本兼容由应用开发者负责。请保留每次发布的原始安装镜像以便维护。

## 先试用 Nimbus 演示

Apple Silicon 用户可在 GitHub Actions 的 macOS installer validation 成功记录中下载 `macos-arm64-dev`。解开外层 ZIP，进入包含归档及校验文件的目录。

```sh
shasum -a 256 -c avelin-macos-arm64-dev.tar.gz.sha256
mkdir avelin-dev && tar -xzf avelin-macos-arm64-dev.tar.gz -C avelin-dev
cd avelin-dev
shasum -a 256 -c SHA256SUMS
open Nimbus-macOS.dmg
```

双击镜像中的 Avelin Installer.app。主程序 Nimbus Demo 必选，Nimbus Tools 可选。确认安装后，从访达的“前往文件夹”打开 `~/Applications`，启动应用可看到名称、版本和实际路径。再次打开原镜像可更改选择、修复或卸载。演示完全离线，不连接更新服务器。

这个开发归档包含调试构建和临时签名的演示，系统可能阻止运行。也可以在 Mac 上从可信源码构建。使用归档中的 CLI 构包仍需 Xcode Command Line Tools。以下命令在解压目录内使用 Python 3.11 或以上版本重建演示，输出到新目录。

```sh
python3 example/build-demo.py --cli bin/avelin-cli --output rebuilt
```

## 从源码构建

在 Mac 安装 Rust stable、Xcode 和 Metal 编译工具。下面的命令从仓库根目录运行。Windows 上开发时可通过仓库的 macOS 工作流在云端构建。

```sh
xcrun --find metal
cargo build --release --locked -p avelin-cli -p avelin-mac --bins
cli=target/release/avelin-cli
"$cli" init --target macos --directory project --bundle ./Notes.app \
  --app-id org.example.notes --name 'Example Notes' --app-version 1.0.0
"$cli" check --target macos --config project/avelin.toml
"$cli" build --target macos --config project/avelin.toml --output Notes.dmg
```

从开发工具归档运行时改用 `cli=./bin/avelin-cli`。将同次构建的 `avelin-mac` 放在 CLI 旁边，也可通过 `--runtime` 指定路径。工具默认选择本机平台，显式目标与宿主不匹配时拒绝。输出目录可以新建，已有配置或 DMG 不会被覆盖。

主应用的 `CFBundleIdentifier` 和 `CFBundleShortVersionString` 要与配置一致，版本采用三段 SemVer。应用需要标准的 Contents/Info.plist、APPL 类型、CFBundleVersion 和可执行的 Mach-O 入口。使用 `plutil -p Notes.app/Contents/Info.plist` 核对标识及版本。构包器会检查每个入口的架构并保留应用包内部链接、执行权限与文件内容。越界、绝对或悬空链接会被拒绝。

## 一个配置，两种安装方式

```toml
schema_version = 2
[app]
id = "org.example.notes"
name = "Example Notes"
version = "1.0.0"

[macos]
bundle = "Notes.app"
mode = "installer"
architectures = ["arm64"]

[ui]
accent_color = "#176955"
theme = "light"
locale = "auto"

[[macos.components]]
id = "tools"
label = "Notes Tools"
description = "附加工具"
default_selected = false
bundle = "Notes Tools.app"
```

路径相对配置文件所在目录解析。可使用 `[ui]` 指定 `logo`、`strings_dir`、`fallback_locale` 等品牌字段。没有附加应用时删去整个 `[[macos.components]]`。共享 Windows 配置时保留原有 `[app].entry`、`[payload]`、`[install]` 和 `[[components]]`，另加 `[macos]`。每个平台在自己的主机上执行一次 check 和 build。

- `installer` 是默认模式。打开镜像中的 Avelin Installer.app，确认后将选中的完整应用包安装到当前用户的 `~/Applications`。应用可从访达启动。无需 sudo。没有桌面快捷方式选项，事务开始后请等候完成。
- `drag` 模式提供原始应用和指向 `/Applications` 的链接。用户自行拖拽并按系统提示授权。此模式不产生 Avelin 安装记录，不支持组件、更新源、维护向导和自定义 runtime。
- `architectures` 可填 `arm64`、`x86_64` 或两者。省略时采用主程序的所有架构。每个应用及向导运行程序都要包含要求的架构。使用单架构安装器为通用应用构包时请显式设置目标架构。架构检查不会合并或转译二进制。CI 的原生运行环境是 Apple Silicon。

## 维护、组件和恢复

向导始终包含必选的 `core`。最多再添加 31 个独立应用，使用不同的文件名、bundle ID 和稳定的小写组件 ID。升级默认继承仍存在的选项，新组件不自动加入。所有组件都在镜像里。将可变数据放在应用包外，升级前退出运行中的应用。

| 目的 | 操作 |
|---|---|
| 安装 | 首次打开向导，检查位置和勾选项，确认安装 |
| 升级 | 使用同产品更高版本的完整安装镜像，确认升级 |
| 修改 | 重新打开当前版本的原包，切换到更改组件，确认新的完整选集 |
| 修复 | 用原包补回缺失应用或缺失文件。现有内容经过校验后才会替换 |
| 卸载 | 用原包选择卸载，重新确认。发现新增文件、用户修改或归属冲突会停止操作 |
| 中断恢复 | 使用发生中断的那份镜像，检查后显式确认恢复。提交前回退，提交后验证并完成登记 |

如果使用命令行，可在挂载目录直接调用以下入口。各行是独立示例，执行前核对当前状态。默认安装使用配置的默认选择。示例中的修改操作需要存在 `tools` 组件，`init` 生成的初始配置只有主程序。升级使用新镜像的入口，恢复只能用于待恢复事务。

```sh
runtime="./Avelin Installer.app/Contents/MacOS/avelin-mac"
"$runtime" --inspect
"$runtime" --silent --operation install
"$runtime" --silent --operation modify --components core,tools
"$runtime" --silent --operation modify --components core
"$runtime" --silent --operation repair
"$runtime" --silent --operation upgrade
"$runtime" --silent --operation recover
"$runtime" --silent --operation uninstall
```

`--inspect` 仅读取记录，输出 installed_version、selected、same_package、pending。未安装时 selected 表示包默认选择。静默成功退出 0 并输出状态，参数错误退出 2，运行失败退出 3。失败后检查 pending，不能从非零退出码推断磁盘无更改。图形窗口正常关闭也不能证明实际完成安装。

记录位于 `~/Library/Application Support/Avelin/<app_id>/`。同一产品互斥执行。安装目录与状态目录应在同一卷。卸载后可能保留互斥锁文件和无法确认归属的暂存数据。遇到冲突请保留原包、记录和备份，先另存自己的修改。恢复覆盖已记录的事务阶段，不保证任意断电或磁盘损坏后的恢复。

## HTTPS 完整镜像更新

为同一发布通道的所有向导版本加入相同配置。共享配置优先读取 `[macos.updates]`，没有该节时使用顶层 `[updates]`。示例地址需要换成发布者实际控制的直连 HTTPS 地址。

```toml
[macos.updates]
feed_url = "https://updates.example.org/notes/mac.json"
channel = "stable"
```

提高应用版本并构建新镜像，从最终字节生成更新描述。先部署新镜像，再发布 JSON。

```sh
"$cli" update-feed --target macos --setup Notes-2.dmg \
  --setup-url https://updates.example.org/notes/Notes-2.dmg --output mac.json
"$cli" update-check --target macos --setup Notes.dmg
"$cli" update-check --target macos --setup Notes.dmg --download Verified.dmg
```

CLI 只下载到新文件。维护界面经用户确认下载到 Downloads，再请求系统打开新的安装器，升级仍需用户确认。关闭维护窗口会请求停止尚未交接的下载。已验证的镜像留在下载目录，供后续维护使用。

更新源是信任起点。只接受 HTTP 200、同产品、同通道、当前架构、更高版本、相同更新源的完整 macOS 安装器。拒绝重定向。更新描述上限 64 KiB，镜像下载上限 2 GiB。检查长度、SHA-256、安装器签名结构、身份、入口和内部包摘要。临时签名仅供开发测试，不能证明发布者身份。系统仍可能阻止打开未经公证的下载件。

## 运行验收

准备 Python 3.11+、OpenSSL 和上述 Apple 工具。使用可打开图形窗口的普通用户会话，运行以下命令。演示构建输出目录需为新目录。

```sh
cargo build --locked -p avelin-cli -p avelin-mac --bins
cargo test --locked -p avelin-cli --bin avelin-cli
cargo test --locked -p avelin-macos --lib
cargo test --locked -p avelin-mac
cargo test --locked -p avelin-ui --lib mac_
python3 examples/macos/build-demo.py --cli target/debug/avelin-cli --output target/demo
python3 tests/harness/macos-acceptance.py target/debug target/demo/Nimbus-macOS.dmg
```

脚本生成临时的应用、用户目录和本机 HTTPS 更新站点，验证拖拽镜像结构、向导窗口创建及渲染、静默安装、组件更改、修复、下载、升级与卸载。测试根证书只传给测试进程。另有子进程提前退出、记录篡改和恢复测试。自动渲染检查不覆盖人工视觉与辅助功能验收。此预览不包含 PKG、全局安装、Developer ID 签名、Apple 公证或面向公众的发行资格验证。
