# 架构与代码导览

CLI 通过 `platform.rs` 选择宿主并拆分配置。两个平台共享产品参数、品牌、操作类型、进度和界面命令，按各自系统的部署单位实现构包和事务。公共层无需加载 Windows 注册表或 Apple 工具。

## macOS 执行路径

1. `apps/avelin-cli/src/mac.rs` 读取完整应用包，检查 Info.plist、Mach-O、架构与链接。拖拽镜像只带原应用和 Applications 链接。向导镜像把清单和各组件放入独立安装器的资源目录。
2. `apps/avelin-mac` 根据安装记录选择操作，GPUI 主线程通过共享 UiBridge 把确认操作交给工作线程，静默入口使用同一 Rust 引擎。两者均在当前用户下执行。
3. `crates/avelin-macos` 以完整应用为部署单位，按产品互斥。检查、暂存、排他移动与备份均在用户目录中完成。提交标记决定中断后回退或确认。更新入口只交接给新的安装器，由用户再次确认。具体协议见 [Mac 指南](macos.md)。

## Windows 执行路径

```mermaid
flowchart LR
  Config[TOML 与发布目录] --> CLI[avelin-cli]
  CLI --> Package[Setup: runtime + backend + manifest]
  Package --> Coordinator[Rust 协调层]
  UI[GPUI 界面] <-->|命令与快照| Coordinator
  Coordinator <-->|命名管道| Native[Rust x64 worker]
  Native --> Resources[文件、快捷方式与卸载登记]
  Native --> Receipt[安装记录与任务日志]
```

每个包携带配套 Rust worker。图形和静默入口使用同一协调逻辑。UI 不直接部署文件或根据动画判定成功。协调层核对后端结果、进程状态和受管资源，确认实际结果后发布终态。

## 阅读顺序

1. `apps/avelin-cli/src/main.rs`：工具命令；`init.rs` 生成配置，`components.rs` 解析组件，`config.rs` 读取配置，`build_output.rs` 保护输出，`native_builder.rs` 打包 Rust worker 与载荷。
2. `crates/avelin-core/src/`：配置、载荷、包格式、安装记录、计划和协议；`components.rs` 验证文件归属、组件选择与旧记录迁移；`prerequisites.rs` 检测运行库，`updates.rs` 验证 HTTPS 更新，`scope.rs` 约束用户/机器范围。
3. `apps/avelin-app/src/coordinator.rs`：会话、任务锁、后端进程、GUI/静默流程和结果核验；`component_selection.rs` 解析默认、继承、显式及维护选集；`elevation.rs` 处理受控 UAC 入口，`online_update.rs` 核验新包并交接已有升级页。
4. `crates/avelin-engine/src/`：Rust worker、部署事务、文件归属、系统入口和恢复日志。
5. `crates/avelin-ui/src/`：界面和输入行为。

协调器负责身份、计划、锁、后端生命周期和结果核验；Rust 引擎负责部署与补偿。路径和资源归属检查贯穿整个执行过程。

## 三种状态

| 数据 | 作用 |
|---|---|
| Manifest | 包里的身份、版本、安装范围、全部组件及文件归属、载荷摘要、展示资源、可选运行库与更新源 |
| InstallPlan / UpgradePlan | 当前任务操作、安装范围、冻结选集及核验过的升级/更改差异 |
| Receipt | 已提交安装的身份、版本、范围、实际选集与资源归属、提交关联 |

任务日志描述执行中的变更，receipt 描述已提交状态，两者不可互代。UI 快照用于显示，不能充当磁盘成功证据。字段见[本地 schemas](schemas/README.md)。

组件模型使用独立 schema 2 版本常量，保留旧 schema 1 的省略字段和摘要兼容。包完整性始终验证全部组件；部署、修复与卸载使用经过归属校验的选集。UI 在一条 Start 命令里提交操作、完整选集及必要迁移确认，协调器重新验证安装状态后冻结计划；GUI 的本地勾选不直接修改磁盘。

## 包装和执行边界

Windows Setup 外层为 runtime + backend + manifest，backend 为 x64 Rust worker 加原生载荷和同一份 manifest。读取器兼容原样存储的 P001 和默认的 P002，核对边界、长度、文件数量和摘要，拒绝尾随或残缺内容。原始载荷和两层嵌入区域各限 1 GiB。

P002 按 runtime、完整清单顺序编码。相同 SHA-256 和原长的条目可引用更早的实体，禁止前向引用和引用链。小于 1 KiB 的实体直接存储，其他实体按 256 KiB 分块，每块选用 zlib 或原样字节。解码限制每块输入和输出长度，核验全包后按选集从索引读取。不同路径独立写入，不共享硬链接。

运行时核验并释放 Rust worker，通过现有带任务身份的受限命名管道交换结构化进度、取消确认和终态。运行时在启动 worker 前校验原生载荷，拒绝不含有效 Rust 载荷的可执行文件。驻留卸载前端仍先转移到临时目录，再执行归属卸载，以便清理自己的原目录。

系统维护入口由 `ModifyPath` 指向已安装 runtime 的 `--maintenance`。`installed_maintenance.rs` 核对安装记录、manifest、完整 worker 载荷和 runtime，复制到新的私有目录后释放安装源句柄，再交给既有协调器。原安装输入不完整时拒绝并提示使用原始 Setup 与保留会话，不能绕过归属校验。

`preflight.rs` 在普通操作启动 worker 前确定目标资源；`avelin-core/resource_usage.rs` 通过 Windows Restart Manager 和文件访问探测产生只读占用结果。GUI 收到 `PreflightBlocked` 后允许重新检查，静默输出 `NotStarted` 报告。检查不会结束进程，也不保证之后无新占用；执行层继续处理实际冲突。恢复使用原任务证据，不能把部分 receipt 当成完整安装做普通预检。

前置运行库按固定类型和最低版本声明，执行前只读查询微软登记。缺失或无法查询时阻止启动，提示官方获取方式。

更新只在用户请求时由 WinHTTP 访问包内固定 HTTPS feed，受大小、重定向、TLS、版本及产品约束。v1 提供完整包，v2 另提供一个旧版本的差分补丁。`updates/incremental.rs` 将旧 runtime 跳过首个 4 KiB 后与 backend 顺序拼接，作为差分基准，避免外层签名引起的 PE 头变化。`delta.rs` 按内容分块，用 SHA-256 匹配新 Setup 的块。补丁只能写入字面量或复制基准流中受限范围内的字节，不能指定安装路径或读取任意文件。

客户端校验补丁后重建完整 Setup，检查最终文件的长度、SHA-256 和包结构，按完整下载相同的流程在同目录原子发布并持有防改写句柄。下载器不执行包。维护协调器另核验安装范围和更新源不变、旧安装仍有效，再打开新 Setup 的升级确认页。

`current_user` 保持旧 SID 和 HKCU 资源边界；`all_users` 由系统 API 确定 Program Files、公共快捷方式与机器状态目录，要求提升的管理员令牌，使用 HKLM 登记及机器级互斥。范围写入 manifest/plan/receipt 并跨升级保持。省略新字段的旧记录继续按当前用户解释，不能凭运行管理员身份改写为全用户归属。

当前用户升级复用已核验的未变文件及相同 runtime，只为需要变更的资源执行暂存和备份。全用户范围仍完整部署以设置 ACL。复用与网络传输方式无关，空间预检仍按保守预算执行。升级核验最终资源后提交完整 receipt。多文件与注册表分步变更，无法确认恢复结果时返回 Unknown 并保留证据。

Rust 引擎在会话内保存 `engine-journal.jsonl`（安装、卸载、修复）或 `upgrade-journal.jsonl`（升级）；变更期间使用安装根内的 `.avelin/upgrade-state.json` 标记未完成事务。日志记录变更意图、实际结果、提交或恢复结论；恢复失败保留 `engine-recovery.json`、备份和标记。后续操作检测到未完成标记即拒绝继续覆盖。

新的恢复描述使用 schema 2，绑定原计划、会话、安装实例、受管资源的前后状态和备份。`engine-registry.jsonl` 记录注册表每一步的意图与已刷盘结果；`engine-commit.json` 是独立的持久提交判据。已提交资源与终态确认分开处理，不能因失去终态而盲目回滚已完成的提交。

`diagnose` 保持只读；`recover` 先检查，显式确认后经认证 worker 执行恢复。原进程必须停止，正常 Rust 事务和恢复共用产品互斥。执行层从经核验的包与安装归属重建目标集合，拒绝会话里的任意越界写入指令。未提交事务回退，已提交事务核验确认，最终状态确认后才解除遗留锁和标记。旧记录缺少必要证据时拒绝。

`repair` 使用与原安装一致的包补回缺失资源，默认保留修改项；显式恢复修改项前先备份。修复保持产品版本和安装实例，经过与正常部署一致的准备、变更、核验和提交过程；修复中断也能使用恢复入口。应用用户数据不参与修复。详细行为见[恢复与修复](maintenance.md)。

`modify` 使用同版本同构建原包增删组件，复用升级差异、备份和提交机制，并绑定更改前的实际资源快照。未变化组件原有的修改或缺失状态保持不变，移除组件时保留修改过的文件；它不隐式执行修复。结果提交新的选集，异常恢复仍按原冻结计划和持久证据处理。

路径、摘要、用户身份、实例互斥和资源归属均属于执行规则。卸载只删除符合归属与摘要要求的资源，保留未知内容及已修改资源。完整行为见[兼容约定](compatibility.md)。
