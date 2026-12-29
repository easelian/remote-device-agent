# Agent 配置与诊断

[English](configuration.md) | 简体中文 · [README](../README-zhCN.md)

[代理](#代理和信任设置) · [排查断连](#排查断连) · [策略文件](#策略文件) · [终端展示](#终端实时展示) · [RPC 跟踪](#跟踪一次运行) · [审计日志](#审计日志)

配对和 Hub 连接默认直连。在启动环境中设置 `RDH_USE_ENV_PROXY=1` 可为这些连接启用代理。更改启动环境后需重启 Agent。始终验证 TLS。

配对时，Agent 会等待 Hub 通知批准结果。等待中断或服务仅支持轮询时，Agent 会定期查询同一份申请，直到取得结果或申请过期。普通轮询确认服务支持通知后，Agent 会重新等待通知。无需重复批准。

## 代理和信任设置

启用代理后，HTTPS/WSS 使用 `HTTPS_PROXY`，HTTP/WS 使用 `HTTP_PROXY`，`NO_PROXY` 指定直连目标。小写变量优先，请清除冲突项。支持 HTTP 和 HTTPS 代理端点，不自动读取桌面代理配置。

**原生升级**下载公开发布文件时单独选择网络路径。

| `RDH_USE_ENV_PROXY` | 下载路径 |
|---|---|
| 未设置 | 默认直连，本机升级命令可显式启用代理。 |
| `0` | 只直连。 |
| `1` | 必须配置 `HTTPS_PROXY`，仅 `NO_PROXY` 指定的目标直连。 |

启动器明确指定的策略优先。执行 `RDH_USE_ENV_PROXY=1 rdh-agent update` 时，终端可通过本机私有请求向启动器传递不含凭据的代理地址和 `NO_PROXY` 列表，仅供本次升级使用。双方明确指定的模式冲突时会报错。需要认证的代理和受信任的 CA 请配置在启动环境中。网页升级使用启动器的设置。旧启动器需要在安装后重启一次才能使用这一机制。

更新器先访问 GitHub，再尝试 RDH 镜像。等待响应头或下一块数据达到 5 秒时结束当前下载尝试。若 10 秒内平均速度低于 32 KiB/s，且还有备用下载源，仅在剩余超过 512 KiB 或总大小未知时切换。每次只下载一份，切换时保持版本和已取得的 GitHub 校验值不变。

以前台方式启动时，将下方地址换成本地代理端点。

```sh
RDH_USE_ENV_PROXY=1 HTTPS_PROXY=http://proxy.example.invalid:3128 \
  NO_PROXY=localhost,127.0.0.1,::1 rdh-agent
```

Agent 使用平台信任的根证书。`RDH_CA_BUNDLE` 可指定本地 PEM 文件以添加私有信任根，原有根证书、证书和主机名验证仍然有效。

安装脚本由 curl 或 PowerShell 下载文件。浏览器流量单独使用[浏览器代理](browser-zhCN.md#浏览器代理)。

## 托管服务

在实际服务或登录任务中设置环境变量。安装服务不会复制安装终端的环境。Linux 可通过 systemd 覆盖配置引用私有环境文件。

```ini
[Service]
EnvironmentFile=/absolute/private/agent-network.env
```

环境文件示例

```ini
RDH_USE_ENV_PROXY=1
HTTPS_PROXY=http://proxy.example.invalid:3128
NO_PROXY=localhost,127.0.0.1,::1
RDH_CA_BUNDLE=/absolute/private/company-ca.pem
```

文件权限设为 `0600`，由相应服务管理器可访问的账户拥有。重新加载实际单元并在本机重启服务，用户单元使用 `systemctl --user`。macOS 和 Windows 在对应启动机制中配置。保护含凭据的文件，变更后重新确认 Hub 连接。`rdh-agent update` 保留程序路径和启动注册。

## 排查断连

首次启动时，`Device bound` 表示本地已保存配对结果，`Device … connected` 表示设备已上线。等候超过 5 秒时，`Still connecting to the Hub...` 只表示连接尚未完成。开启 `--verbose` 后，`Pairing timing` 显示轮询耗时和 HTTP 状态，`202` 表示仍在等候。查看 `Connection timing` 中的线路探测和分配耗时，以及 `ready` 事件中的 WebSocket 建连、就绪和激活耗时。各段单位为毫秒，`discovery_ms` 已包含探测和分配。

使用 `rdh-agent --verbose` 或 `rdh-agent --debug` 启动才会显示 `Connection lifecycle` 记录。在同一进程内，用后续 `ready` 的 `monotonic_ms` 减去 `disconnected` 的值。该间隔不含检测丢包所需的时间。

检测到断连后，快速恢复预算为 12 秒。发现和连接 Core 各阶段的单次上限为 3 秒。握手与激活还受剩余预算限制。初始快速重试增加 0～199 ms 的随机延迟，之后按 1～30 秒指数退避并额外增加不足 1 秒的随机延迟。恢复依赖 Gate、数据库与可用的 Core。归属冲突不会导致健康的 Core 被标为不可达。

## 策略文件

策略文件与设备主配置保存在同一目录，格式版本为 `1`。

```text
<去掉 .json 的主配置路径>.policy.json
例如 ~/.config/remote-device-hub/<hash>-default.policy.json
```

文件与主配置的权限要求相同。Linux/macOS 由当前用户拥有，模式为 `0600`。Windows 使用当前用户拥有、禁用继承的私有 ACL。禁止符号链接及 Windows 重解析路径，发现后拒绝启动。未知字段会导致验证失败。

Linux 启动时查看 `Local browser policy`，其中显示的就是此策略文件路径。先用 `device_info` 查看根目录名称。仅修改 `mcp` 时可直接保存。修改其他策略时请停止 Agent，将改动合并到已有文件，重新启动后用 `device_info.hardening` 核对结果。

## 将共享目录设为只读

默认个人目录的标识为 `rdh_personal`。配对前用 `--work-dir` 指定的项目目录标识为 `work`。示例中的根目录名称要与 `device_info` 返回的一致。此策略只约束文件工具，Shell 命令仍有当前系统用户的权限。

```json
{
  "version": 1,
  "readonly_roots": ["work"]
}
```

## 操作策略

路径和只读限制只适用于文件工具，请求进入文件层前会先检查策略。

| 字段 | 含义 |
| --- | --- |
| `allowed_operations` | 允许的操作列表，省略时不额外限制。始终允许 `device_info` 和 `get_operation_status`。 |
| `readonly_roots` | 禁止在指定根中执行 `write_file`、`edit_file`、`make_directory` 和 `move_file`。名称必须已在主配置中定义。 |
| `protected_paths` | 路径任意深度出现匹配的连续相对路径段时拒绝写入。`move_file` 同时检查指定 `root` 内的 `source` 和 `destination`。 |

`protected_paths` 按字面匹配，Windows/macOS 忽略大小写。文件层拒绝检测到的符号链接和 Windows 路径别名。其他进程并发替换路径仍可能产生检查与使用之间的竞态。

**文件路径策略不限制 Shell。** `start_process` 以 Agent 用户身份运行，可绕开 `readonly_roots` 和 `protected_paths`。需要限制时请启用沙箱或从 `allowed_operations` 移除 `start_process`。

## 本地 MCP 工具

默认关闭。将下面的 `mcp` 部分合并到私有策略文件，替换为你信任的服务。保存后 Agent 会自动加载本地 MCP 配置。需要配套的 Hub 版本，仅设备所有者可用。如果设置了 `allowed_operations`，还要在其中列出需要开放的操作。

**权限按服务分别保存。** 启用本地 MCP 时，请只把愿意立即授权给 AI 的工具写入 `allow_tools`。

- **首次保存权限前**，本地白名单就是授权范围。以后加入白名单的工具也会自动获准，无需网页确认。
- **保存权限后**，只有同时在白名单和已保存选择中的工具才获准。即使保留全选，也可以点击 **保存权限**。此后新加入白名单的工具需要勾选并再次保存。移出白名单的工具在策略生效后即不可用。

网页显示当前服务的授权模式。**跟随本地白名单** 表示新增工具自动获准。**仅允许已选工具** 表示新增工具需另行授权。**需要重新授权** 表示无法核实原授权，请先核对设备和服务配置。Agent 0.9.0-rc.24 不报告授权模式，全选时无法判断是否保存过。可以直接保存当前选择，明确限制以后新增的工具。

通过 `mcp disable` 或 `mcp enable` 改变服务开关时，也会保存当前工具选择。重复设置相同状态不会写入授权记录。

```json
{
  "version": 1,
  "mcp": {
    "enabled": true,
    "mcpServers": {
      "issues": {
        "description": "Issue tracker",
        "command": "/opt/issues/bin/issues-mcp",
        "args": [],
        "allow_tools": ["get_issue", "search_issues"]
      },
      "docs": {
        "url": "http://127.0.0.1:9000/mcp",
        "allow_tools": ["search"]
      }
    }
  }
}
```

1. `list_mcp_servers` 只读取获准服务的名称、说明和清单状态。启动 Agent、重新加载策略、重连 Hub 和枚举服务都不会启动进程或连接服务。
2. `list_mcp_tools` 接收 `device_id` 和 `server`。没有有效缓存时，Agent 只启动指定服务的 stdio 子进程或连接其 Streamable HTTP 地址，执行 `tools/list`。返回的工具定义和输入参数结构来自服务，且同时符合本地白名单和所有者授权。按 `next_offset` 翻页，直到返回 null。
3. `call_mcp_tool` 接收 `device_id`、`server`、`tool` 和对象类型的 `arguments`。除投递状态外还要检查 `result.isError`。保留响应中的操作 ID。仅在发送前就需要确切 ID 时提前申请。超时后先查回执，回执不保存工具输出。

每个服务都必须配置非空的 `allow_tools` 白名单。即使关闭了 Shell 和文件写入，获准调用的工具仍拥有其服务自身的权限。请将可执行文件、脚本和服务配置放在可写共享目录之外。输入和输出会经 Hub 传给 AI 客户端，原始跟踪文件也能看到这些内容。请勿将密钥放在参数或说明中。

stdio 使用绝对路径的可执行文件、固定参数和最小环境，工作目录为可执行文件所在目录。配置 Shell 沙箱时不能使用 stdio 服务。Streamable HTTP 仅支持回环 IP 地址，不接受 URL 凭据和查询参数，不跟随重定向，不使用代理。Agent 只支持工具发现和调用。每个服务同一时间只处理一次工具调用或导出检查，查询清单可以并发进行。最多配置 16 个服务，每个服务最多授权 256 个工具。调用参数上限 64 KiB，单次响应或合并后的工具目录上限 512 KiB。

通过 `catalog` 字段和 `rdh-agent mcp list` 可查看清单状态，包括未发现（`pending`）、发现中（`initializing`）、可用（`ready`）、过期（`stale`）和失败（`failed`）。同一服务的并发查询共用一次刷新。所有分页校验通过后，清单只保存在内存中。有效期取各页最短的 `ttlMs`，最长 60 秒。值为零或新协议未提供有效期时，下次请求重新查询。旧协议未提供时按 60 秒处理。各页 `cacheScope` 必须一致，即使标记为公开也仅限设备所有者使用。到期、收到 `notifications/tools/list_changed` 或重启 Agent 后，下次查询或调用时重新发现，不在后台轮询。

可以直接调用工具。每次新建会话都会读取实际工具清单，调用前校验权限和参数。输入参数结构发生变化时，先重新查询清单，再决定是否提交。连接或发现失败后，重试间隔从 2 秒逐步增加到 60 秒。调用结果未知时，Agent 不自动重放。

连续 5 分钟没有工具调用，Agent 关闭自己启动的子进程的标准输入并等待退出。Unix 下若超时会先发送 SIGTERM，仍未退出才强制终止。HTTP 只释放客户端连接。查询清单不会延长空闲计时。

### 在设备上管理和检查

```sh
rdh-agent mcp list
rdh-agent mcp tools issues
rdh-agent mcp check issues
rdh-agent mcp disable issues
rdh-agent mcp enable issues
rdh-agent mcp reload
```

`list` 和 `tools` 只读配置，不启动服务。`check` 按需启动或连接服务，重新核对已授权工具，不调用工具。检查结束后会关闭为此次检查新建的会话。清单缺少已授权工具时会显示 `missing`，并以非零状态退出。`disable` 和 `enable` 与网页共用同一份授权记录，重新启用会保留已选范围。Agent 停止时也可以在已绑定的设备上使用这些命令。

仅修改 `mcp` 时，Agent 保留未变服务的连接和缓存，等待进行中的调用完成后再应用变更。开关整个 MCP 功能会短暂重连 Hub。若配置无效，原设置继续生效。用 `reload` 立即检查并应用当前文件，Agent 停止时只校验。修改 `allowed_operations`、沙箱等其他策略后需重启。不要用无效配置撤销权限。

如果 AI 客户端缺少上述三个 RDH 工具，请先刷新客户端工具清单或重新连接 RDH，再检查插件和 Server 版本。若已能调用接口，请按返回结果排查。

- `mcp_disabled` 表示设备未向 AI 开放本地 MCP。请在设备上运行 `rdh-agent mcp list`，检查私有策略中的 `mcp.enabled`、`mcpServers` 和各服务的 `allow_tools`。如设置了 `allowed_operations`，还需允许所需操作。
- `mcp_unsupported` 表示 Agent 未声明本地 MCP 能力。请检查版本和私有策略。`policy_operation_denied` 表示策略不允许该操作。
- `list_mcp_servers` 成功但列表为空，表示当前没有对 AI 开放的服务。请检查服务开关和已获准的工具。

### 在网页管理工具权限

设备所有者打开 **设备 → 选择设备 → MCP**，选择服务，勾选允许 AI 调用的工具并保存。停用服务会将它隐藏，保留已选权限。查看权限只读取本地白名单，不会启动服务。工具能否使用还取决于服务实际提供的能力。添加服务、修改命令或地址、扩大本地白名单时，请在设备上编辑私有策略。

点击 **检查导出** 会按需启动或连接所选服务，重新读取工具清单并核对已保存的授权。检查不执行工具。每个服务两次检查至少间隔 2 秒，Agent 最多等待 7 秒。服务列出了某个工具，实际调用时仍可能失败。没有获准工具的服务对 AI 隐藏。

如果设置了 `allowed_operations`，查看权限需要 `get_mcp_settings`，编辑还需要 `set_mcp_settings`。检查导出需要 `get_mcp_settings`、`check_mcp_export` 和 `list_mcp_tools`。AI 客户端无法调用这些私有管理操作。

Agent 在配置文件名后追加 `.mcp-access.json`，将授权保存在同目录私有文件中。已保存的授权仅适用于相同的设备绑定、服务名、命令、参数和 URL。如果这些信息变化，或旧授权缺少来源指纹，请在网页重新核对并保存授权。发现过程中撤权会取消本次刷新。工具已在执行时，请在执行结束后重试权限变更。若降级到不支持网页设置的旧版本，请先将限制写入本地策略。

## Shell 沙箱

`sandbox.mode` 默认 `"none"`。`"bwrap"` 仅用于 Linux，要求 bubblewrap 与可用的用户命名空间。探测失败时 Agent 拒绝启动，不会自动关闭隔离。

- 根文件系统只读，`/tmp` 使用私有 tmpfs。
- PID、IPC 和 UTS 命名空间独立，Agent 退出时终止命令。
- 必须显式设置 `network`。设为 `false` 时仅允许回环。
- `hide_home` 默认开启，用空 tmpfs 覆盖 `$HOME`。`expose` 列出的绝对路径以只读方式重新挂载，跳过不存在的路径。
- 挂载工作目录后隐藏配置、审计目录、自定义主配置和策略文件，以及配置旁的 `.rdh-browser`。包括首次创建的审计目录，未创建的目录保持原样。
- 工作根按 `allow_write` 和 `readonly_roots` 挂载。重复或重叠路径优先只读，处于只读根内的可写子根仍只读。`expose` 的目录也保持只读。

Windows 配置 bubblewrap 或 POSIX 资源限制时拒绝启动。macOS 不支持 bubblewrap。

POSIX 使用 Shell 的 `ulimit` 实施 `limits`，也可在 `"mode": "none"` 下单独使用。支持 `cpu_seconds`、`memory_kb`（虚拟内存）、`open_files`、`file_size_blocks`。后者遵循 `ulimit -f`，dash 与 POSIX sh 使用 512 字节块。限制无法生效时命令以状态 126 退出。

## 子进程环境

子进程继承标准系统、区域与临时目录变量。Windows 保留用户、会话和程序目录变量，补齐 `SystemRoot`、`WINDIR`、`COMSPEC`，在 `PATHEXT` 中保留自定义项并补充必要扩展。Linux/macOS 普通执行时保留已有的 `XDG_RUNTIME_DIR`、`DBUS_SESSION_BUS_ADDRESS`、`DISPLAY` 和 `WAYLAND_DISPLAY`。不会创建桌面会话或加载交互式 Shell 配置。

要传递应用变量，请在策略文件中明确指定。

```json
{
  "version": 1,
  "inherit_env": ["BUILD_PROFILE", "PROJECT_MODE"]
}
```

`inherit_env` 最多列出 64 个变量名，允许字母、数字和下划线，不能以数字开头。值来自 Agent 启动环境，不在设备信息和审计记录中展示。修改后用新环境重启，`device_info.hardening.inherit_env` 仅报告名称。

Windows 的 `HOMEDRIVE`、`HOMEPATH`、`LOGONSERVER` 和 `SYSTEMDRIVE` 也需显式列出。查找 Shell 时检查子进程工作目录和 `PATH`，未指定扩展名时用 `.exe`。

bubblewrap 默认省略桌面会话变量。`inherit_env` 对沙箱同样生效，只在确需访问宿主会话时添加。

Agent 捕获标准输出和标准错误，包括 Shell 启动错误。进程启动失败时 `start_process` 返回 `process_start_failed`，`list_processes` 保留 `failed` 任务，`read_process` 可查看长度受限且不含命令参数的系统错误字段。成功的任务报告状态与有界输出。默认超时取 300 秒与配置上限的较小值。

重启 Agent 后检查 `device_info.hardening` 中的 `effective_operations`、`readonly_roots`、`protected_paths` 和 `sandbox`。允许的操作仍受具体路径策略约束。请求超时后先检查实际结果，再决定是否重试。

## 终端实时展示

| 命令 | 行为 |
| --- | --- |
| `rdh-agent --quiet` | 关闭实时操作展示，保留启动和连接提示。 |
| `rdh-agent --verbose` | 逐条显示轮询、更多操作字段和连接诊断。 |
| `rdh-agent --debug` | 额外显示请求时间预算、回执和集群标记、执行耗时。 |

终端默认显示本地时间、耗时、分类、动作和摘要。通过任务编号关联后台进程的启动与退出。普通模式隐藏成功轮询。重定向时使用 UTC，`NO_COLOR=1` 可关闭颜色。

### 选择日志级别

`RDH_LOG_LEVEL` 支持 `quiet`、`normal`、`verbose` 和 `debug`。命令行选项优先，其次是该变量，再其次是旧版的 `RDH_VERBOSE=1`。重定向标准错误时默认关闭实时展示，可用 `RDH_LOG_LEVEL=normal rdh-agent` 开启。

### 显示路径和命令

所有日志级别默认隐藏路径、命令、搜索词和浏览器目标。仅在私密环境中设置 `RDH_ACTIVITY_PREVIEWS=1` 开启原文预览，开启后终端和显式开启的重定向操作日志都会展示路径、命令、搜索词和前四个浏览器动作（包括网址和控件名称），不做脱敏，命令中包含的密码或令牌也会显示。控制字符会转义，过长的预览会截断，命令文本最多显示 512 字节。共享屏幕或录屏时可使用 `rdh-agent --quiet`。操作记录不包含文件正文、标准输入、进程输出原文、表单填写值和原始报错。终端过慢时可能丢弃展示记录，本地审计日志独立运行。

### 连接提示

Agent 会自动选择节点并在网络中断后重连。短暂中断默认静默恢复。中断超过 5 秒时，Agent 会提示一次，并在恢复后通知你。重连期间保持 Agent 运行即可。

## 跟踪一次运行

Trace 文件包含未经脱敏的命令、文件正文和执行输出。请在**所有共享目录之外选择新文件**，限制访问并留意磁盘空间。`--quiet` 只关闭终端操作展示。先停止已有实例，再用以下选项启动 Agent。运行前将下方 `FILE` 替换为选定的**绝对路径**。

```sh
rdh-agent --quiet --trace FILE
```

`--trace` 可与任一日志级别组合。已有文件不会被覆盖。每行包含 Unix 时间戳 `ts_us`（微秒）、方向 `direction`（`in` 或 `out`）、消息类型 `frame`（`text` 或 `binary`）和原文 `raw`。解码 `raw` 字符串可以还原含空白符的完整 UTF-8 消息。可用 `jq '.raw | fromjson' FILE` 查看。

Trace 记录收到的 `request`、`operation_ack` 以及成功发出的 `result`、`operation_result`，包括重连后重发的回执。握手和心跳不记录。Agent 收到的是 Hub 转发的设备 RPC，客户端原始 MCP 消息需要在上游查看。工具自身的响应大小限制仍然生效。本地审计继续独立记录摘要并轮转。

正常退出时会写完积压记录。待写队列达到 128 条或 8 MiB 时停止记录并提示文件不完整，RPC 继续运行。写入失败时会提示记录不完整并停止采集。断线重连沿用当前文件，在线升级后的新工作进程会使用带独立后缀的新文件。

## 审计日志

省略策略或 `audit.enabled` 时默认启用。要关闭，在版本 1 策略中设置 `"audit": { "enabled": false }`。日志位于 `$XDG_STATE_HOME/remote-device-hub/audit/<device_id>.jsonl`。未指定时 Linux/macOS 使用 `~/.local/state/remote-device-hub/audit/<device_id>.jsonl`，Windows 使用 `%LOCALAPPDATA%\remote-device-hub\audit\<device_id>.jsonl`。Linux/macOS 目录模式为 `0700`，文件为 `0600`。Windows 使用仅所有者可访问的私有 ACL。

每行记录请求、结果和耗时摘要。按原请求 ID 关联 `process_exit`。不保存命令、文件内容、标准输入、查询词和进程输出原文。需要原始消息时再启用 Trace。

每台设备跨重启最多保留 1,000 条，大小和轮转限制可能进一步缩短历史。通过 `device_info.hardening.local_audit` 查看 `written`、`dropped` 和 `last_error`。默认写入失败不会中止操作。

设置 `audit.required: true` 后，日志无法打开时拒绝启动。执行操作前先写入并同步 `started`。只读诊断 `device_info` 和 `get_operation_status` 使用独立的尽力记录方式。完成记录写入失败（`audit_write_failed`）不会撤销已产生的效果，重试前先核对结果。
