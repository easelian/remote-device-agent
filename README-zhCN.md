# Remote Device Agent

[English](README.md) | 简体中文

通过 Remote Device Hub（RDH），你可以让 ChatGPT、Claude、Codex 等 AI 助手在远程设备上搜索文件、修改代码、执行命令，还能调用你授权的本地 MCP 工具。

在需要接入 RDH 的 Linux、macOS 或 Windows 设备上安装 `rdh-agent`。Agent 使用启动它的系统账户执行任务。

<a name="安装与运行"></a>

## 快速开始

<a name="脚本直装"></a>

### 1. 安装 Agent

Remote Device Agent 在 [GitHub](https://github.com/easelian/remote-device-agent) 上以 [Apache 2.0 许可证](LICENSE) 开源。运行前可查看 [Shell 脚本](packaging/install.sh)或 [PowerShell 脚本](packaging/install.ps1)的源码。

**Linux 和 macOS** 需要 `curl` 和校验工具（`sha256sum` 或 `shasum`）。

```sh
curl -fsSL https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.sh | sh
```

**Windows（PowerShell）**

```powershell
irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1 | iex
```

<details>
<summary>如果无法访问 GitHub，可使用 RDH 镜像安装</summary>

**Linux 和 macOS**

```sh
curl -fsSL https://rdh.easelian.com/agent/release/install.sh | sh
```

**Windows（PowerShell）**

```powershell
irm https://rdh.easelian.com/agent/release/install.ps1 | iex
```

</details>

脚本选择最新发布的版本（含预发布版），校验 SHA-256 和版本后安装并启动 Agent。其他安装方式见[安装选项](#安装选项)。

<a name="配对与连接"></a>

### 2. 配对设备

配对码有效期为 10 分钟。断网时保持 Agent 运行即可，它会自动重试。如果配对码已过期，Agent 会先确认原申请没有绑定设备，再申请新码。若已关闭 Agent，重新运行 `rdh-agent` 即可。已绑定的设备会直接重连。

请保持原终端打开。误关配对页时，再运行一次 `rdh-agent` 即可重新打开当前申请。重复运行安装命令时，只有现有程序与所选版本的校验值一致才会启动。如果 Agent 没有启动，请在新终端运行 `rdh-agent`，也可以使用安装器输出的完整路径。

1. 首次配对默认使用当前用户的主目录，无需输入路径。请核对终端 `File roots` 显示的范围。文件工具会排除主目录顶层的隐藏项、`Library`、`AppData` 和 Agent 私有目录。个人目录中的文件仅供所有者访问。已有绑定沿用原目录。
2. 如果浏览器没有自动打开，请访问终端显示的链接。登录后核对设备、目录和权限。**共享目录只限定文件工具的访问范围。允许 Shell 后，命令可以按当前系统账户的权限访问其他文件。**
3. 核对设备和文件范围。默认「仅查看」允许读取和搜索文件。「管理设备」还允许修改文件和执行终端命令。确认后点击「批准配对」。 保持 Agent 运行。

设备在线时，所有者可在[设备页](https://rdh.easelian.com/devices)选择设备，打开「权限」并保存更改，无需重新配对。设备确认后生效。修改权限不会扩大共享成员原有的授权范围。

想共享已有项目时，在配对前运行 `rdh-agent --work-dir "/项目的完整路径"`。如果已经发起配对或已绑定，先运行 `rdh-agent unbind` 并等待完成。这会停止受管任务并撤销原绑定。平时重启会沿用已保存的目录。

<a name="接入-ai-客户端"></a>

### 3. 接入 AI 客户端

在 AI 客户端中连接 Remote Device Hub，用配对时的账户授权。使用共享设备时，先接受邀请，再用自己的账户授权。

<details>
<summary>ChatGPT、Codex、Claude、VS Code、DeepSeek Harness 和 Antigravity 接入步骤</summary>

| 客户端 | 接入方式 |
| --- | --- |
| ChatGPT | 从当前账户可用的 App 入口打开 **Remote Device Hub**，选择 **Connect** 并完成授权。已注册 App 的访问范围取决于 OpenAI 账户。[接入指南](https://rdh.easelian.com/docs/zh/connect-ai) |
| Codex | 从有权访问的入口安装 **Remote Device Hub** 插件，在插件管理器中连接插件依赖的 App。OpenAI 账户需要有权访问该 App。连接后新建会话。[插件指南](https://github.com/easelian/remote-device-plugin-codex#installable-plugin) |
| Claude 与 Cowork | 在 **Settings > Connectors** 添加自定义连接器，填入下方 MCP 地址。也可按[打包指南](https://github.com/easelian/remote-device-plugin-claude#validate-and-package)生成插件包，在 **Customize > Plugins > Add > Upload plugin** 上传 `remote-device-hub-plugin-<version>.zip`，再从插件的 **Connectors** 页签连接 RDH。 |
| Claude Code | 用下方命令添加 RDH 插件市场并安装插件。重启 Claude Code 后，在 `/plugin` 确认插件启用，再在 `/mcp` 中为 RDH 授权。[插件指南](https://github.com/easelian/remote-device-plugin-claude#claude-code) |
| VS Code 与 GitHub Copilot | 使用 VS Code 1.118 或更新版本，在扩展宿主上安装 [Remote Device Hub VSIX](https://github.com/easelian/remote-device-plugin-vscode/releases/latest)。使用 Remote SSH 时，在 SSH 主机上安装。按提示登录或运行 `Remote Device Hub: Sign In`，在 Copilot 聊天中选择支持工具调用的模型并启用 RDH 工具。 [扩展指南](https://github.com/easelian/remote-device-plugin-vscode#get-started) |
| DeepSeek Harness | 在 **插件 / Plugins** 中从 Git 安装组合包，填写 `git+https://github.com/easelian/remote-device-plugin-dsh.git`。启用组合包，按提示批准加载，在浏览器中完成 RDH 授权。需要 DeepSeek Harness 0.2.0 或更新版本。[组合包指南](https://github.com/easelian/remote-device-plugin-dsh/blob/main/README.zh.md#安装) |
| Google Antigravity | 运行 `agy plugin install https://github.com/easelian/remote-device-plugin-antigravity`。在 App 中打开 **Customizations > Installed > MCP Servers**，为 `remote-device-hub_rdh` 发起授权。在 CLI 中使用 `/mcp`。[插件指南](https://github.com/easelian/remote-device-plugin-antigravity#install) |

**Claude Code**

```sh
claude plugin marketplace add https://github.com/easelian/remote-device-plugin-claude.git
claude plugin install remote-device-hub@easelian-rdh --scope user
```

</details>

Claude 自定义连接器和其他支持 OAuth 与令牌刷新的 Streamable HTTP MCP 客户端使用以下地址。如果需要填写授权范围，请输入 `devices:control`。

```text
https://rdh.easelian.com/mcp
```

### 4. 验证连接

在对话中依次发送两条只读请求。将第二条中的“我的测试设备”换成第一条回复中的设备名。

> 用 Remote Device Hub 列出我已授权的设备，告诉我哪些在线。

> 查看我的测试设备共享了哪些目录、允许哪些操作。不要修改文件或执行命令。

确认 `list_devices` 显示目标设备在线，并核对 `device_info` 中的权限。找不到设备时请检查授权账户。使用共享设备时还需检查邀请和付费订阅状态。详见[授权排查](https://rdh.easelian.com/docs/zh/authorization-troubleshooting)。

## 日常使用

设备配对后，再次运行 `rdh-agent` 会沿用已有绑定和共享目录。切换工作目录不会改变共享范围。按 Ctrl+C 停止前台 Agent，保留绑定。

多个区域开放注册时，Agent 会在显示配对码前测量连接延迟。批准配对时，服务端会再检查区域准入和容量。已有账号新增设备后，额度仍由原来的账号归属区扣减。服务器计划升级后，如果原节点持续更快，Agent 会在空闲时自动切回。

| 任务 | 操作 |
| --- | --- |
| 登录时自动启动 | 默认关闭。设备在线时，所有者可在「设备概览」中开启「登录时自动启动」。 |
| 管理本地 MCP 工具 | 运行 `rdh-agent mcp list` 查看服务，或用 `rdh-agent mcp check NAME` [检查导出](docs/configuration-zhCN.md#本地-mcp-工具)。 |
| 查看安装信息 | 运行 `rdh-agent doctor` 核对路径与版本。 |
| 升级 | [按安装来源更新](#更新)，无需解绑。 |
| 关闭操作展示 | 启动时使用 `rdh-agent --quiet`。运行 `rdh-agent --help` 查看全部选项。 |
| 解绑 | [卸载](#卸载)前运行 `rdh-agent unbind`。 |

## 接入本地 MCP 工具

例如，你可以让 AI 在开发机上查询工单或搜索内部文档。只需在设备上配置一次，多个接入 RDH 的 AI 客户端就能使用你授权的工具。

本地 MCP 默认关闭，仅设备所有者可用。建议使用 `rdh-agent` 0.9.0-rc.24 或更新版本。按[配置指南](docs/configuration-zhCN.md#本地-mcp-工具)添加 stdio 或回环地址上的 Streamable HTTP 服务，只把愿意立即授权的工具加入白名单。工具使用服务自身的权限。

在[设备](https://rdh.easelian.com/devices)中选择设备并打开 **MCP**。首次保存前，加入白名单的工具自动获准。点击 **保存权限** 后，新增工具需勾选并再次保存。[查看授权模式](https://rdh.easelian.com/docs/zh/permissions#section-2)。

## 安装选项

脚本默认在 Linux 和 macOS 安装到 `$HOME/.local/bin/rdh-agent`，在 Windows 安装到 `%LOCALAPPDATA%\RemoteDeviceAgent\rdh-agent.exe`。已有程序不会被覆盖，请按[更新](#更新)操作。

发布版本提供自解压包时，安装脚本和 `rdh-agent update` 会自动使用它，分别校验下载包和解压后的程序。无需安装解压工具，安装后的 Agent 启动时直接运行。

<details>
<summary>通过 npm 安装</summary>

通过 npm 安装需要 Node 22.14 或更高版本。请选择一个渠道。如果 `latest` 低于 0.9.0-rc.24 且需要管理本地 MCP，请使用 `next`。运行 `rdh-agent --version` 检查安装版本。

**默认渠道（`latest`）**

```sh
npm install -g @easelian/remote-device-agent
```

**预发布渠道（`next`）**

```sh
npm install -g @easelian/remote-device-agent@next
```

主包包含 Node 启动器，npm 按系统和 CPU 安装可选的平台包。Linux 分 glibc 和 musl 两种构建，x64 和 ARM64 的 GNU 构建要求 glibc 2.35 或更高版本。

独立程序和引导安装脚本不依赖 Node 或 npm。通过 npm 安装后，请运行 `rdh-agent`。独立版安装脚本会自动在前台启动 Agent，即使没有交互式终端也可通过输出的链接配对。配对后请保持进程运行。仅安装时设置 `RDH_NO_START=1`。

</details>

<details>
<summary>指定版本、目录和启动方式</summary>

以下选项供安装脚本使用。请在运行脚本前设置环境变量。

| 选项 | 作用 |
| --- | --- |
| `RDH_VERSION` | 指定版本。未指定版本或离线程序时，即使设置了 `RDH_BASE`，仍优先向 GitHub 查询版本。 |
| `RDH_BASE` | 指定 HTTPS 镜像或本地产物目录。 |
| `RDH_INSTALL_DIR` | 指定绝对安装目录。 |
| `RDH_LIBC=gnu` | 在 Linux 上选择 GNU 构建，默认使用 musl。 |
| `RDH_NO_START=1` | 安装后不启动（`--no-start` 或 `-NoStart`）。 |
| `RDH_NO_MODIFY_PATH=1` | 不修改 PATH（`--no-modify-path` 或 `-NoModifyPath`）。 |

POSIX 可用 `RDH_SHELL_RC` 指定 Shell 启动文件，新终端会加载更新后的 PATH。Windows 同时更新当前 PowerShell 会话。无人值守安装可同时禁用启动和 PATH 修改。

</details>

<details>
<summary>离线安装与自定义镜像</summary>

从 RDH 下载的脚本默认也优先查询 GitHub。查询失败后使用 RDH 索引，下载失败后尝试镜像上的同一版本。以下示例在仓库根目录执行。平台命名见[发布产物](docs/maintenance-zhCN.md#发布产物)。

将目标平台的 `.sfx` 或 `.sfx.exe` 与同一版本的 `SHA256SUMS` 放在同一目录。旧版本可使用原始程序和对应的 `SHA256SUMS` 或同名 `.sha256` 文件。请替换示例中的版本和绝对路径。

Linux x64 musl 示例

```sh
RDH_INSTALL_DIR=/absolute/new-bin sh packaging/install.sh \
  --offline /absolute/artifacts/rdh-VERSION-linux-x64-musl.sfx --no-start
```

GNU Linux 加 `--libc gnu`，macOS 使用对应的 `darwin` 文件名。以下是 Windows x64 示例。

```powershell
$env:RDH_INSTALL_DIR = 'C:\Path\NewInstall'
.\packaging\install.ps1 -Offline 'C:\Artifacts\rdh-VERSION-win32-x64.sfx.exe' -NoStart
```

HTTPS 镜像使用 `--version VERSION --base HTTPS_URL` 或 `-Version VERSION -Base HTTPS_URL`。下载及重定向要求 HTTPS。安装前会检查文件名、大小、SHA-256 和版本。来自同一来源的校验值可验证内容一致性，仍需信任产物来源。

</details>

## 更新

先运行 `rdh-agent doctor` 确认安装来源。如有未完成的解绑，请先完成。升级保留绑定和启动设置。

**独立版**　在设备页升级，或在另一个终端运行下方命令。在线升级成功后无需重启。停机更新后请重新运行 `rdh-agent`。

```sh
rdh-agent update
```

**npm**　用 `rdh-agent --version` 和 `npm view @easelian/remote-device-agent dist-tags` 比较版本。确认渠道有新版本后，停止 Agent，按原渠道重新执行 [npm 安装](#安装选项)，然后重新启动。

<details>
<summary>旧版本、升级中断与代理</summary>

- 原命令为 `rdh` 时请重新安装，并将自定义启动项改为 `rdh-agent`。Linux 用户服务为 `rdh-agent.service`。
- 旧版启动器可能需要先停机更新一次。直连 Gateway 时需要停机更新。有任务或回执待处理时，等处理结束后再试。
- 连续 30 秒无进展会提示等待。15 分钟后命令停止等待，后台升级可能仍在继续。再次运行 `rdh-agent update` 可跟踪进度。
- 用 `rdh-agent doctor` 核对安装版本与运行版本。启动器版本可保留至下次重启。Linux 断连升级报告 `installed-local` 时只确认了本机安装，请检查设备是否重新上线。
- Agent 运行时，`rdh-agent update` 可通过 `RDH_USE_ENV_PROXY=1` 使用当前终端的 HTTPS 代理。启动器明确指定的代理策略优先。旧启动器在以新版本重启前仍只使用自己的环境。详见[配置指南](docs/configuration-zhCN.md#代理和信任设置)。

</details>

<details>
<summary>修复 Windows 安装</summary>

停止 Agent，独立运行当前的安装器。

```powershell
& ([scriptblock]::Create((irm https://rdh.easelian.com/agent/release/install.ps1))) -Update -NoStart
rdh-agent --version
rdh-agent
```

`-Force` 是 `-Update` 的别名，仍需验证文件。已保存脚本时可运行以下命令。

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -Update -NoStart
```

安装器仅使用 ASCII，Windows PowerShell 5.1 无需 UTF-8 BOM 即可读取。使用 `irm ... | iex` 时可设置 `RDH_UPDATE=1` 允许替换，结束后清除此变量。

安装器使用 `RDH_INSTALL_DIR` 或默认安装目录，检查 SHA-256 和版本，拒绝链接或占用中的目标。原程序保存在 `rdh-agent.exe` 旁的 `.rdh-previous-<random>.exe`。安装器不会运行旧更新器，也不会修改绑定、设置或存储 ACL。移动旧程序后若替换失败，会尝试恢复并报告保留的备份。确认版本和连接正常后可删除该备份。支持同版本修复，只有明确指定版本时才使用 `-Version`。

</details>

## 卸载

卸载前请先结束正在执行的任务。运行 `rdh-agent doctor` 确认安装来源，再运行 `rdh-agent unbind` 停止受管任务、撤销访问并取消已记录的自启动。离线时请恢复网络并再次执行解绑命令，完成后再卸载。

解绑完成后，如果用脚本安装，只需删除已安装的可执行文件。npm 全局安装请执行 `npm uninstall -g @easelian/remote-device-agent`。解绑后会保留共享目录设置。

## 使用指南

- [配置与诊断](docs/configuration-zhCN.md)
- [浏览器任务与工具](docs/browser-zhCN.md)
- [架构、构建与发布](docs/maintenance-zhCN.md)

## 许可证

本项目采用 Apache License 2.0，完整条款见 [LICENSE](LICENSE)。随附依赖保留各自的许可证，记录在原生产物的清单和许可证目录中。
