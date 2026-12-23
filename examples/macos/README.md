# 用已有的 Mac 应用生成 DMG

在 Mac 上从仓库根目录运行。把 [avelin.toml](avelin.toml) 复制到应用所在目录，替换应用名、路径、标识、版本和目标架构。示例中的应用需要自行提供。

```sh
cargo build --locked --release -p avelin-cli -p avelin-mac --bins
target/release/avelin-cli check --target macos --config project/avelin.toml
target/release/avelin-cli build --target macos --config project/avelin.toml --output Notes.dmg
```

打开镜像中的 Avelin Installer.app，确认安装位置后开始。再次打开同一安装器即可维护。只需要拖拽安装时将 `mode` 改为 `"drag"`，省略组件和更新配置，输出到另一个新文件。

没有现成应用时，可以运行 [Mac 指南](../../docs/macos.md) 中的自动化验收。它在临时目录生成两个真实可执行的示例版本，用测试用户目录运行并验证安装流程。
