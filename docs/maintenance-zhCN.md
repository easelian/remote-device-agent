# Agent 开发指南

[English](maintenance.md) | 简体中文 · [README](../README-zhCN.md)

[构建](#构建与验证) · [架构](#架构) · [升级](#升级机制) · [发布](#准备发布)

## 构建与验证

在仓库根目录使用 rustup 提供的 Cargo、Rust 1.93.0 及其 rustfmt 和 clippy 组件、仓库中的 `Cargo.lock`，并准备目标平台的链接器与 SDK。

```sh
cargo +1.93.0 fmt --all -- --check
cargo +1.93.0 clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo +1.93.0 test --release --locked --workspace --all-targets --all-features --no-fail-fast
```

会话测试依赖本地套接字，隔离与自启动测试可能需要特定系统功能或临时环境。普通测试不会运行被忽略的用例，各平台命令见 [Agent CI](../.github/workflows/ci.yml)。原生 Rust 构建和测试不依赖 npm，npm 打包检查需要 Node 和 npm。交叉构建不能验证实际运行行为。

发布构建使用完整 LTO。Agent 包采用 `opt-level = "z"` 和一个代码生成单元，依赖使用常规发布配置。保留符号名供诊断。`ci` 配置对 Agent 使用 16 个代码生成单元、`opt-level = "s"` 并关闭 LTO。

以下命令分别检查生命周期与安装流程。

```sh
cargo +1.93.0 test --locked --lib cli::tests
cargo +1.93.0 test --locked --test pairing_session
cargo +1.93.0 test --locked --test lifecycle_recovery
cargo +1.93.0 test --locked --lib self_update::tests
cargo +1.93.0 test --locked --test native_bootstrap
```

浏览器会话测试默认忽略。请选择当前账户下能启用沙箱的真实 Chromium 程序。

```sh
RDH_BROWSER_EXECUTABLE=/opt/google/chrome/chrome \
  cargo +1.93.0 test --locked --features experimental-browser-bidi \
  --test browser_session -- --ignored --test-threads=1
```

浏览器会话需要 Linux x86_64 和 `experimental-browser-bidi` 特性。结果与浏览器构建有关，受限的 snap 等安装方式可能无法访问私有资料和上传目录。

Windows 更新测试会复制测试程序并替换运行中的映像，需要在 Windows 执行。会变更实际自启动注册或用户 PATH 的测试应放在临时主机上。

构建开发产物时，将下方目标替换为主机目标并选择未使用的输出目录。

```sh
cargo +1.93.0 run --locked -p xtask -- native-development \
  --target x86_64-unknown-linux-gnu --out .build/native-development
```

构建器记录源码与工具链信息、收集许可证，按清单校验解包产物，并标记未提交的源码改动。本地产物安装见[安装选项](../README-zhCN.md#安装选项)。上述命令用于验证，实际结果以运行记录为准。

## 架构

Agent 主动建立 WSS 连接，无需监听入站 HTTP 或 MCP 请求。图中虚线表示连接内传递的消息。Auth 负责登录，Gate 负责设备配对和请求路由，Core 管理连接、操作准入和回执。

```mermaid
flowchart LR
    Client[Client / MCP host] -->|OAuth authorization| Auth[Auth]
    Client -->|MCP tool calls| Gate[Gate]
    Gate -->|Authorized requests| Core[Core]
    Agent[Remote Device Agent] -->|Pairing and discovery| Gate
    Agent -->|Outbound WSS with admission ticket| Core
    Core -.->|Operation requests| Agent
    Agent -.->|Results and receipts| Core
    Agent -->|File and search operations| Files[Configured file roots]
    Agent -->|Browser tasks| Browser[Managed browser]
    Launcher[Launcher] -->|Online update| Agent
    Agent -->|Process operations| Shell[Local shell and child processes]
```

| 源码 | 职责 |
| --- | --- |
| [main.rs](../src/main.rs), [cli.rs](../src/cli.rs) | 启动、解绑、更新使用异步运行时。诊断、帮助和版本同步执行。 |
| [app.rs](../src/app.rs), [pairing.rs](../src/pairing.rs), [config.rs](../src/config.rs) | 校验本地状态、配对或复用身份，协调启动与清理。 |
| [profile_lock](../src/profile_lock/mod.rs), [process_identity.rs](../src/process_identity.rs), [storage](../src/storage/mod.rs) | 通过 PID、进程启动标识和平台私有存储确保实例互斥。 |
| [session.rs](../src/session.rs), [transport.rs](../src/transport.rs), [rpc.rs](../src/rpc.rs) | 维护连接、请求准入、输出队列、分派与期限。 |
| [files](../src/files/mod.rs), [searches.rs](../src/searches.rs) | 文件与搜索共用接口，底层使用 POSIX 描述符和 Windows 句柄。 |
| [processes/mod.rs](../src/processes/mod.rs) | 管理进程任务、管道、输出和 POSIX 进程组或 Windows Job Object 清理。 |
| [policy.rs](../src/policy.rs), [sandbox.rs](../src/sandbox.rs), [audit](../src/audit/mod.rs) | 限制本地权限、隔离命令并持久记录脱敏审计。 |
| [startup](../src/startup/mod.rs) | 管理绑定对应的所有者授权、旧版确认流程与登录自启动。 |
| [binding](../src/binding/mod.rs), [self_update.rs](../src/self_update.rs) | 保存解绑意图、协调进程和验证程序替换。 |
| [xtask](../xtask/src/main.rs) | 构建原生产物、记录来源、收集许可证并验证归档。 |
| [browser](../src/browser/runtime.rs) | 管理会话、人工控制和浏览器文件。 |
| [online_update](../src/online_update.rs) | 工作进程交接和安装。 |

POSIX 配置目录默认为 `~/.config/remote-device-hub`，Windows 默认为 `%LOCALAPPDATA%\remote-device-hub`。`XDG_CONFIG_HOME` 优先，Windows 登录自启动要求标准目录。配对时将选择的目录保存到 `settings.json`。已有绑定沿用保存的 Hub 和根目录。共享目录不能与私有状态重叠。

Agent 用设备凭据向 Gate 获取一次性票据，再连接 Core。完成 `hello`、`ready`、`ready_ack`、`active` 握手后才开始处理操作。断连后重新申请票据，恢复耗时见[网络设置](configuration-zhCN.md)。

### 请求执行

Agent 先校验请求结构与 ID。普通操作最多同时执行 8 个。浏览器任务另有 2 个名额，特定人工控制动作和状态查询各有 1 个。分派前检查策略并按要求记录执行前审计。响应携带原请求 ID，经有界队列发送。

RPC 默认响应期限为 20 秒。超时或断连不会取消底层文件 I/O，操作结束前继续占用名额。写操作超时后仍可能生效，重试前应核对目标状态。

断开后已准入的任务可以继续执行。重连激活后重发待确认回执。Agent 最多保存 1,024 份回执，达到上限时仅淘汰已完成且获确认的记录。普通断连最多保留受管进程及输出 5 分钟。崩溃后无法恢复内存中的任务与输出，外部命令仍可能在运行，重试前先检查实际状态。

### 浏览器后端

| 后端 | 条件 | 页面能力 |
| --- | --- | --- |
| Chromium CDP | Linux x86_64，构建启用 `experimental-browser-bidi`，本地策略启用 `browser.enabled`，且没有把 `browser.capability_v2` 设为 `false`（默认开启），设备上装有 Chromium | `semantic_dom_v1` 共同页面模型及会话声明的扩展 |
| Firefox BiDi | 同一构建和策略，配置 `browser.firefox_executable` 的绝对路径，具备所需 Linux namespace 和 pidfd 能力 | 同一页面模型，后端差异由能力声明和覆盖范围表示 |

`open` 默认使用 Chromium，创建会话时可用 `"browser": "firefox"` 选择 Firefox。`device_info.capabilities.browser` 的 `available` 和 `reason` 表示设备能否提供会话，`v2.backends[]` 分别给出后端状态。

详见[浏览器工具](browser-zhCN.md#浏览器工具)。[步骤解析](../src/browser/runtime/v2/front.rs)调用[会话逻辑](../src/browser/runtime/v2.rs)与[页面语义](../src/browser/semantic/page.rs)。[控制模块](../src/browser/control.rs)在输入和交付结果前检查控制权。调整清理逻辑前查看[文件限制](../src/browser/files.rs)与[资料存储](../src/browser/profiles.rs)。

## 升级机制

Linux 上已绑定 Core 的独立版 `rdh-agent` 默认在同一进程内运行启动器和工作任务。首次配对、启用 `--trace` 或选用了更新的历史工作进程时，仍使用独立子进程。在线升级保留前台进程，由它管理新进程，正常重启后恢复单进程。

本次运行成功连接 Core 后若断线，Linux 本机命令可在能访问发布源时发起升级。请求只对当次断线有效。重连、仍有任务运行或写入回执尚未确认时会取消交接。候选进程须先取得实例锁并通过本机身份与版本检查。状态 `installed-local` 仅表示本机安装完成，随后继续尝试连接。设备页和已按在线方式发起的升级始终要求 Core 确认。

[启动器](../src/online_update.rs)先让候选进程探测连接，原进程空闲且暂停后再交接。候选进程连接 Core 后暂缓处理新请求。启动器核对进程身份、版本、设备、连接和文件摘要，然后在安装锁保护下替换安装文件。提交前失败会停止候选进程并尝试恢复原进程。提交后若确认失败，用 `rdh-agent doctor` 核对安装和运行版本。

下次启动以安装文件为准。如果旧记录指定了更高版本的工作进程，仍可启动该进程。升级到该版本时，验证发布文件与工作进程摘要一致后补齐安装文件，无需再次交接。

停机更新需要实例锁和安装锁。Unix 原子重命名后同步父目录。Windows 使用 `ReplaceFileW`，备份保存在 `.rdh-previous-*` 目录中。更新中断后如果命令路径缺失，先检查备份或重新安装。详见[更新与恢复](../README-zhCN.md#更新)。

## 发布产物

归档包含程序、构建来源和依赖许可证。选择匹配操作系统、CPU 和 libc 的产物。交叉编译成功不能证明目标平台运行正常。

| 平台后缀 | Rust 目标 | 归档 |
| --- | --- | --- |
| `linux-x64-gnu` | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| `linux-arm64-gnu` | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| `linux-x64-musl` | `x86_64-unknown-linux-musl` | `.tar.gz` |
| `linux-arm64-musl` | `aarch64-unknown-linux-musl` | `.tar.gz` |
| `darwin-x64` | `x86_64-apple-darwin` | `.tar.gz` |
| `darwin-arm64` | `aarch64-apple-darwin` | `.tar.gz` |
| `win32-x64` | `x86_64-pc-windows-msvc` | `.zip` |
| `win32-arm64` | `aarch64-pc-windows-msvc` | `.zip` |

公开命令为 `rdh-agent`。原始下载文件名为 `rdh-VERSION-PLATFORM`，Windows 追加 `.exe`，校验文件为 `SHA256SUMS`。npm 启动器调用平台包内部的 `rdh` 或 `rdh.exe`。

[打包工具](../packaging/sfx/build.py) 使用 Node 24 和固定摘要的 Zstandard 源码包。原生 CI 在 Linux 上用 musl、macOS 上用系统编译器、Windows 上用静态 C 运行库构建独立解压程序。Windows 发布版 Agent 也静态链接 C 运行库。CI 拒绝超过 5,000,000 字节的自解压包，并在 PATH 为空时解压，与原始程序逐字节比较。

安装脚本和新版 Agent 根据 `SHA256SUMS` 选择 `.sfx`（Windows 为 `.sfx.exe`），先校验包再解压，校验解压结果后再检查版本。切换到镜像时，两项已知摘要都必须一致。保留原始程序以支持旧客户端和旧版本。旧启动器重启前仍可能下载原始程序。

## 准备发布

[prepare-release.cjs](../packaging/prepare-release.cjs) 检查八个平台的版本、源码提交、清单、校验和及许可证，汇集自解压包、原始程序、归档、安装脚本、九个 npm 包与 `SHA256SUMS`。`rdh-agent update` 不依赖额外生成的元数据。

日常推送和 PR 检查 Linux 及受影响平台，浏览器改动运行语义测试，安装与更新改动验证归档往返。定时任务（UTC 18:17）、手动任务、发布、共享构建及未分类变更执行完整回归。推送相对于上次成功的 main 推送计算变更，避免取消旧任务时遗漏检查。

[发布工作流](../.github/workflows/release.yml) 核对标签和工作区版本，调用 [Agent CI](../.github/workflows/ci.yml)。完整流程验证八个原生目标、Chrome 和 Firefox，组装一次候选产物并试装 npm 包。发布任务下载同一候选，核对 SHA256SUMS、生成产物证明并创建草稿。正式发布前复核原生测试结果、产物和版本。清单中的 `release_ready: false` 不能用于判断发布状态。

GitHub Release 发布后触发 [npm 工作流](../.github/workflows/npm-publish.yml)。重试时可从 `main` 手动运行并提供已发布的标签。校验九个包的摘要及 GitHub 证明后，先发布八个平台版本，核对注册表完整性，再将启动器发布到 `latest` 或 `next`。重试复用完整性一致的已发布版本。

只读任务在临时目录试装默认版本与 `@next`，分别运行 `rdh-agent --version`。稳定版核对默认安装，预发布版核对 `@next`。发布预发布版不会移动 `latest`。将预发布版提升到两个渠道后，在 Linux 或 macOS 上运行 `bash packaging/npm/verify-install.sh both VERSION`，版本号去掉开头的 `v`。

九个版本共用包名 `@easelian/remote-device-agent`。平台版本带 `-linux-x64-gnu` 等后缀，使用 `native` 标签。启动器使用常规版本，以 npm 别名固定平台版本，并作为安装入口。

新包由有 npm 组织权限的维护者先向 `native` 发布已验证的平台包，再为 `easelian/remote-device-agent` 的 `npm-publish.yml` 配置允许直接发布的 Trusted Publishing，随后重试工作流。

修改公开命令名时，用 Python 3.11 或更高版本运行 `python3 packaging/rename-command.py NEW_NAME`。加 `--server ../remote-device-server` 同步更新网站。保留[发布产物](#发布产物)中的下载前缀和 npm 内部文件名。
