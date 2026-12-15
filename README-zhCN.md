# Remote Device Agent

[English](README.md) | 简体中文

将 Linux、macOS 或 Windows 设备接入 Remote Device Hub，在设备用户的权限范围内执行远程文件、搜索和进程操作。Remote Device Agent（下文简称 Agent）是名为 `rdh-agent` 的独立原生程序。Remote Device Hub（RDH）是产品名称；Remote Device Server 提供 Auth、Gate、Core、Business 和 Admin 五个服务。Agent 通过 Gate 配对和获取分配，再主动通过 WSS 连接目标 Core。概念定义见[统一术语](docs/terminology-zhCN.md)。

## 安装与运行

独立安装和 npm 安装统一使用 `rdh-agent`。旧版 `rdh` 用户需重新安装，并将自启动命令改为 `rdh-agent`。Linux 用户服务名为 `rdh-agent.service`。

### 脚本直装

Remote Device Agent 在 [GitHub](https://github.com/easelian/remote-device-agent) 上以 [Apache 2.0 许可证](LICENSE) 开源。运行前可查看 [Shell 脚本](packaging/install.sh)或 [PowerShell 脚本](packaging/install.ps1)的源码。

**Linux 和 macOS** 需要 `curl`，以及 `sha256sum` 或 `shasum`：

```sh
curl -fsSL https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.sh | sh
```

**Windows** 使用 PowerShell：

```powershell
irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1 | iex
```

<details>
<summary>如果无法访问 GitHub，可使用 RDH 镜像安装</summary>

**[Linux 和 macOS](https://rdh.easelian.com/agent/release/install.sh)**

```sh
curl -fsSL https://rdh.easelian.com/agent/release/install.sh | sh
```

**[Windows（PowerShell）](https://rdh.easelian.com/agent/release/install.ps1)**

```powershell
irm https://rdh.easelian.com/agent/release/install.ps1 | iex
```

</details>

脚本选择 GitHub 上最新发布的 Release，包括预发布版，校验对应平台程序的 SHA-256 和版本后安装单个文件：Linux/macOS 为 `~/.local/bin/rdh-agent`，Windows 为 `%LOCALAPPDATA%\RemoteDeviceAgent\rdh-agent.exe`。Linux 默认使用 musl 构建，支持的 CPU 架构为 x86_64 和 ARM64。

安装器将命令目录保存到用户 PATH，并启动 `rdh-agent`。POSIX 安装器没有可用终端时会完成安装，并提示在交互式终端运行 `rdh-agent`。POSIX 的新终端会加载保存的 PATH；Windows 还会更新当前 PowerShell 会话。默认不覆盖已有命令文件。只安装不启动可设置 `RDH_NO_START=1`，不修改 PATH 可设置 `RDH_NO_MODIFY_PATH=1`。`RDH_INSTALL_DIR` 可指定其他绝对安装目录。离线产物、镜像和安装器选项见[分发说明](docs/distribution.md#bootstrap-installation)。

如果旧版 Windows `rdh-agent update` 失败，先停止 Agent，再执行安装脚本的 `-Update`（也可写成 `-Force`）。脚本验证下载文件后只替换可执行文件，并保留旧程序备份；绑定和配置保持不变：

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1))) -Update -NoStart
rdh-agent --version
rdh-agent
```

### 配对与连接

在交互式终端运行：

```sh
rdh-agent
```

首次运行时请选择要共享的项目目录；只有提示显示默认目录时，才可直接按 Enter 接受。即使只授权读取，Agent 也不接受包含自身绑定或私有状态的目录，以及位于私有状态目录内的根。请选具体项目，不要选整个用户主目录。Agent 将选择保存到本地 `settings.json`，输出配对码和验证链接，并尝试打开浏览器。在页面中确认设备、共享目录和权限后批准配对。浏览器没有打开时，使用终端输出的链接。

已有绑定时，Agent 复用保存的设备身份和根目录，不打开浏览器。前台连接持续到按下 Ctrl+C 或进程终止。在其他目录运行 `rdh-agent` 不会改变已保存的共享目录。如果升级后发现旧目录与私有状态重叠，Agent 会拒绝启动，不会擅自更换授权范围。要替换这个绑定，请先结束正在运行的任务，用 `rdh-agent unbind` 撤销原绑定，再在本地交互终端运行 `rdh-agent`，选择独立的项目目录并重新批准配对。

公开命令如下：

| 命令 | 行为 |
| --- | --- |
| `rdh-agent` | 启动 Agent；未绑定时请求浏览器批准。 |
| `rdh-agent unbind` | 停止 Agent 和受管工作，撤销绑定，并取消已记录的自动启动。 |
| `rdh-agent update` | 在线升级受管 Agent，或在停止后更新独立版启动器。 |
| `rdh-agent --quiet` | 关闭实时操作展示，保留启动和连接提示。 |
| `rdh-agent --verbose` | 逐条显示轮询、更多操作字段和连接诊断。 |
| `rdh-agent --debug` | 额外显示请求时间预算、回执和集群标记、执行耗时。 |
| `rdh-agent --trace ./rpc.jsonl` | 将完整 RPC 消息写入新的私有 JSONL 文件，可与任一操作日志级别组合。 |
| `rdh-agent doctor` | 查看命令入口、安装来源、其他安装和自启动程序路径。 |
| `rdh-agent --help` | 查看命令帮助。 |
| `rdh-agent --version` | 查看程序版本。 |

标准错误连接终端时，默认以五列显示本地时间、耗时、分类、动作和操作摘要。普通调用在 Agent 准备响应时显示一行，耗时不含网络传输。后台任务启动时显示本地编号，耗时列显示 `-`。退出时重复编号和命令摘要，并显示任务总耗时和退出状态。默认隐藏进程、搜索、回执和更新的成功轮询。进程和搜索分别使用独立的本地编号。列表操作显示返回的条目数。`--verbose` 和 `--debug` 沿用相同的五列格式，行尾追加调用序号、阶段和诊断信息。重定向时使用 UTC，设置 `NO_COLOR=1` 可关闭颜色。请求超时后，操作的最终结果可能仍未确定。

`RDH_LOG_LEVEL` 支持 `quiet`、`normal`、`verbose` 和 `debug`。命令行选项优先，其次是该变量，再其次是旧版的 `RDH_VERBOSE=1`。重定向标准错误时默认关闭实时展示，可用 `RDH_LOG_LEVEL=normal rdh-agent` 开启。

所有日志级别默认隐藏路径、命令、搜索词和浏览器目标。仅在私密环境中设置 `RDH_ACTIVITY_PREVIEWS=1` 开启原文预览，开启后终端和显式开启的重定向操作日志都会展示路径、命令、搜索词和前四个浏览器动作（包括网址和控件名称），不做脱敏，命令中包含的密码或令牌也会显示。控制字符会转义，过长的预览会截断，命令文本最多显示 512 字节。共享屏幕或录屏时可使用 `rdh-agent --quiet`。操作记录不包含文件正文、标准输入、进程输出原文、表单填写值和原始报错。终端过慢时可能丢弃展示记录，本地审计日志独立运行。

使用 `rdh-agent --quiet --trace ./rpc.jsonl` 可在不展示操作明细的情况下记录本次通信。请选择共享目录以外的新文件，已有文件不会被覆盖。每行包含 Unix 时间戳 `ts_us`（微秒）、方向 `direction`（`in` 或 `out`）、消息类型 `frame`（`text` 或 `binary`）和原文 `raw`。解码 `raw` 字符串可以还原含空白符的完整 UTF-8 消息。可用 `jq '.raw | fromjson' rpc.jsonl` 查看。

Trace 记录收到的 `request`、`operation_ack` 以及成功发出的 `result`、`operation_result`，包括重连后重发的回执。握手和心跳不记录。Agent 收到的是 Hub 转发的设备 RPC，客户端原始 MCP 消息需要在上游查看。工具自身的响应大小限制仍然生效。本地审计继续独立记录摘要并轮转。

Trace 不脱敏，可能包含命令、文件正文和执行输出。文件不自动轮转，请留意磁盘空间。正常退出时会写完积压记录。待写队列达到 128 条或 8 MiB 时停止记录并提示文件不完整，RPC 继续运行。写入失败时会提示记录不完整并停止采集。断线重连沿用当前文件，在线升级后的新工作进程会使用带独立后缀的新文件。

Agent 会自动选择节点并在网络中断后重连。短暂中断默认静默恢复。中断超过 5 秒时，Agent 会提示一次，并在恢复后通知你。重连期间保持 Agent 运行即可。

### 解绑或移除 Agent

删除程序前运行 `rdh-agent unbind`。如果无法连接 Hub，Agent 会持久保存解绑请求，阻止旧绑定继续启动。恢复网络后再次运行 `rdh-agent unbind`。手动运行 `rdh-agent` 也会先完成尚未结束的撤销，然后退出；再次运行才开始配对。

解绑完成后，只删除已安装的可执行文件，保留共用命令目录和无关的 PATH 条目。单独删除程序文件不会撤销 Hub 上的设备身份。本地共享目录设置会保留，供以后配对使用。

### 更新

独立版连接 Core 后，可以从设备页或用下方命令升级。两种方式都会更新运行中的工作进程和本机安装文件。当前启动器进程仍运行原版本，下次启动时使用新版。运行 `rdh-agent doctor` 可核对这三个版本。

Linux 上已绑定 Core 的独立版 `rdh-agent` 通常以单进程启动。升级后，原进程负责管理新版工作进程，下次启动时恢复为单进程。如果本次运行已成功连接 Core，随后断线，只要能访问发布源，仍可尝试本机升级。提示本机安装成功时，设备可能尚未重连。

如果旧启动器只支持升级工作进程，先停止 Agent，在本机更新一次启动器，再重新启动。直连 Gateway 的设备也需要停机更新。无需解绑。详见[在线升级](docs/native-lifecycle-zhCN.md#在线升级)。

```sh
rdh-agent update
```

升级命令显示下载来源、进度、平均速度和耗时。在线升级期间再次执行命令可跟踪同一次升级。等待超时不会取消后台任务。默认直连，已配置 HTTPS 代理时可用 `RDH_USE_ENV_PROXY=1 rdh-agent update` 仅为本次本地更新启用代理。在线升级使用已运行的启动器的网络设置。

更新器选择 GitHub 上最新发布的 Release，包括预发布版，验证候选程序后替换可执行文件。绑定和启动设置保持不变。停机更新完成后，运行 `rdh-agent` 重新连接。通过 npm 安装时，先用 `rdh-agent --version` 和 `npm view @easelian/remote-device-agent dist-tags` 比较当前版本和发布版本。确认所选渠道有更新后，停止 Agent。默认渠道（`latest`）执行 `npm install -g @easelian/remote-device-agent`，预发布渠道（`next`）执行 `npm install -g @easelian/remote-device-agent@next`。升级后重新启动 `rdh-agent`。可以用 `rdh-agent doctor` 核对当前命令、自启动路径，并查看 `PATH` 和已知安装目录里的其他入口。失败处理见[维护说明](docs/maintenance.md#update-the-agent)。

## 接入 AI 客户端

保持 `rdh-agent` 运行，在[设备页](https://rdh.easelian.com/devices)确认设备在线。按下表配置客户端，然后用配对时的 RDH 账户在浏览器中授权。使用他人共享的设备时，先接受邀请，再用自己的 RDH 账户授权。

| 客户端 | 接入方式 |
| --- | --- |
| ChatGPT | 从当前账户可用的 App 入口打开 **Remote Device Hub**，选择 **Connect** 并完成授权。已注册 App 的访问范围取决于 OpenAI 账户。[接入指南](https://rdh.easelian.com/docs/zh/connect-ai) |
| Codex | 从有权访问的入口安装 **Remote Device Hub** 插件，在插件管理器中连接插件依赖的 App。OpenAI 账户需要有权访问该 App。连接后新建会话。[插件指南](https://github.com/easelian/remote-device-plugin-codex#installable-plugin) |
| Claude 与 Cowork | 在 **Settings > Connectors** 添加自定义连接器，填入下方 MCP 地址。也可按[打包指南](https://github.com/easelian/remote-device-plugin-claude#validate-and-package)生成插件包，在 **Customize > Plugins > Add > Upload plugin** 上传 `remote-device-hub-plugin-<version>.zip`，再从插件的 **Connectors** 页签连接 RDH。 |
| Claude Code | 用下方命令添加 RDH 插件市场并安装插件。重启 Claude Code 后，在 `/plugin` 确认插件启用，再在 `/mcp` 中为 RDH 授权。[插件指南](https://github.com/easelian/remote-device-plugin-claude#claude-code) |
| VS Code 与 GitHub Copilot | 使用 VS Code 1.118 或更新版本，在扩展宿主上安装 [Remote Device Hub VSIX](https://github.com/easelian/remote-device-plugin-vscode/releases/latest)。使用 Remote SSH 时，在 SSH 主机上安装。按提示登录或运行 `Remote Device Hub: Sign In`，在 Copilot 聊天中选择支持工具调用的模型并启用 RDH 工具。 [扩展指南](https://github.com/easelian/remote-device-plugin-vscode#get-started) |
| DeepSeek Harness | 在 **插件 / Plugins** 中从 Git 安装组合包，填写 `git+https://github.com/easelian/remote-device-plugin-dsh.git`。启用组合包，按提示批准加载，在浏览器中完成 RDH 授权。需要 DeepSeek Harness 0.2.0 或更新版本。[组合包指南](https://github.com/easelian/remote-device-plugin-dsh/blob/main/README.zh.md#安装) |
| Google Antigravity | 运行 `agy plugin install https://github.com/easelian/remote-device-plugin-antigravity`。在 App 中打开 **Customizations > Installed > MCP Servers**，为 `remote-device-hub_rdh` 发起授权。在 CLI 中使用 `/mcp`。[插件指南](https://github.com/easelian/remote-device-plugin-antigravity#install) |

在终端安装 Claude Code 插件。

```sh
claude plugin marketplace add https://github.com/easelian/remote-device-plugin-claude.git
claude plugin install remote-device-hub@easelian-rdh --scope user
```

Claude 自定义连接器和其他支持 **Streamable HTTP MCP**、OAuth 授权与令牌刷新的客户端，可在客户端中添加以下地址。若客户端要求填写 OAuth scope，使用 `devices:control`。

```text
https://rdh.easelian.com/mcp
```

**验证连接。** 在对话中发送“用 Remote Device Hub 列出我已授权的设备”。确认 `list_devices` 返回目标设备且显示在线，再用 `device_info` 查看共享根目录和权限。找不到设备时，核对客户端授权的 RDH 账户。使用共享设备时，还需核对邀请状态和自己的付费订阅是否有效。工具不可用时，查看[授权排查](https://rdh.easelian.com/docs/zh/authorization-troubleshooting)。

## 权限、启动与网络

文件根目录和路径策略约束文件工具。Shell 命令以 Agent 所属操作系统用户的权限运行；共享一个目录并不意味着 shell 只能访问该目录。批准设备时，应单独确认 shell 权限。响应超时不能证明操作没有产生效果；重试结果不确定的写入或进程操作前，先检查实际状态。

自动启动默认关闭。首次配对后，设备所有者可在设备在线时打开「设备概览」中的「登录时自动启动」。下次登录同一个系统账号时，Agent 会自动连接。关闭开关不会断开当前连接。共享成员无法修改此设置，系统级服务仍由本机管理员管理。

旧绑定首次开启时可能需要本机确认。按页面提示在设备终端运行 `rdh-agent`，确认后刷新状态。新版 Agent 会记住该绑定的授权，解绑后授权失效。Windows 自动启动使用标准 `LOCALAPPDATA` 配置目录。解绑会取消为该绑定记录的启动项。公开 CLI 仅包含上表中的命令。

配置目录通常为 POSIX 上的 `~/.config/remote-device-hub`，以及 Windows 上的 `%LOCALAPPDATA%\remote-device-hub`。POSIX 遵循 `XDG_CONFIG_HOME`。目录保存私有绑定状态和 `settings.json`，使用前会检查权限。凭据和未完成的生命周期记录应保持私有。

新配对使用编译进 [deployment_defaults.rs](src/deployment_defaults.rs) 的 Hub 地址；已有绑定保留其保存的 Hub。连接默认直连，`RDH_USE_ENV_PROXY=1` 启用本机代理环境变量，`RDH_CA_BUNDLE` 添加 PEM 信任根。详见[网络配置](docs/network.md)和[安全加固](docs/hardening.md)。

## 浏览器任务

远程浏览器仅供有效 Pro 期内的设备所有者使用。设备须运行启用 `experimental-browser-bidi` 的 Linux x86_64 Agent。在设备页和本地策略中开启浏览器后，用 `device_info.capabilities.browser.available` 检查设备能力。详见[浏览器指南](docs/browser-zhCN.md)。

## 开发与文档

使用 Rust 1.93.0 和仓库中的锁文件。构建、测试步骤见[维护说明](docs/maintenance.md#build-and-validate)；平台运行需要对应的操作系统、链接器和 SDK。源码检查与交叉编译不能证明原生运行行为或断电持久性。

- [代码导览](docs/code-structure-zhCN.md)（[English](docs/code-structure.md)）：源码职责和阅读顺序。
- [生命周期](docs/native-lifecycle-zhCN.md)（[English](docs/native-lifecycle.md)）：启动、解绑和程序替换。
- [架构](docs/architecture.md)：连接、请求和工作生命周期。
- [分发说明](docs/distribution.md)：产物、安装器和发布准备。
- [浏览器实现与维护](docs/browser-implementation-zhCN.md)说明后端选择、页面操作、诊断、人工接管与回退。
- [浏览器工具](docs/browser-ai-interface-zhCN.md)说明页面步骤、文件批准和返回结果。

## 许可证

本项目采用 Apache License 2.0，完整条款见 [LICENSE](LICENSE)。随附依赖保留各自的许可证，记录在原生产物的清单和许可证目录中。
