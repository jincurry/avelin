# 用已有的 Mac 应用生成 DMG

在 Mac 上从仓库根目录运行。把 [avelin.toml](avelin.toml) 复制到应用所在目录，替换应用名、路径、标识、版本和目标架构。示例中的应用需要自行提供。

```sh
cargo build --locked --release -p avelin-cli -p avelin-mac --bins
target/release/avelin-cli check --target macos --config project/avelin.toml
target/release/avelin-cli build --target macos --config project/avelin.toml --output Notes.dmg
```

打开镜像中的 Avelin Installer.app，确认安装位置后开始。再次打开同一安装器即可维护。只需要拖拽安装时将 `mode` 改为 `"drag"`，省略组件和更新配置，输出到另一个新文件。

## 使用演示应用

没有现成应用时，使用 Python 3.11+ 和上面构建的工具生成离线演示。脚本会创建一个新目录，已有目录不会覆盖。

```sh
python3 examples/macos/build-demo.py --cli target/release/avelin-cli --output target/nimbus
open target/nimbus/Nimbus-macOS.dmg
```

演示包含 [Nimbus 的打包配置](nimbus.toml)、[AppKit 应用源码](nimbus.m) 和可选的 Nimbus Tools。安装后从 `~/Applications` 启动，窗口会显示名称、版本和本机路径。重新打开原镜像即可维护或卸载。[Mac 指南](../../docs/macos.md) 还提供使用临时用户目录的自动化验收步骤。
