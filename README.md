# Remote Device Agent

English | [简体中文](README-zhCN.md)

Connect a Linux, macOS or Windows device to Remote Device Hub for remote file,
search and process operations under the device user's authority. The Agent is a
standalone native executable named `rdh-agent`. Remote Device Hub (RDH) is the product;
Remote Device Server provides its five backend services: Auth, Gate, Core,
Business and Admin. The Agent pairs through Gate and opens an outbound WSS
connection to the assigned Core. See [Terminology](docs/terminology.md).

## Install and run

Native and npm installations use `rdh-agent`. If you previously used `rdh`, reinstall the Agent and update any startup commands to use `rdh-agent`. The Linux user unit is `rdh-agent.service`.

### Install with a script

Remote Device Agent is [open source on GitHub](https://github.com/easelian/remote-device-agent) under the [Apache 2.0 license](LICENSE). Review the [shell script](packaging/install.sh) or [PowerShell script](packaging/install.ps1) before running it.

**Linux and macOS** require `curl` and either `sha256sum` or `shasum`:

```sh
curl -fsSL https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.sh | sh
```

**Windows** uses PowerShell:

```powershell
irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1 | iex
```

<details>
<summary>If GitHub is unavailable, install from the RDH mirror</summary>

**[Linux and macOS](https://rdh.easelian.com/agent/release/install.sh)**

```sh
curl -fsSL https://rdh.easelian.com/agent/release/install.sh | sh
```

**[Windows (PowerShell)](https://rdh.easelian.com/agent/release/install.ps1)**

```powershell
irm https://rdh.easelian.com/agent/release/install.ps1 | iex
```

</details>

The scripts select the newest published GitHub release, including prereleases,
verify the platform binary's SHA-256 and reported version, and install one file:
`~/.local/bin/rdh-agent` on Linux/macOS or
`%LOCALAPPDATA%\RemoteDeviceAgent\rdh-agent.exe` on Windows. Linux defaults to the musl
build. x86_64 and ARM64 artifacts are supported.

The installer saves the command directory in your user PATH and launches `rdh-agent`.
Without a terminal, the POSIX installer finishes installation and asks you to run
`rdh-agent` interactively.
New POSIX terminals load the saved PATH; Windows also updates the current
PowerShell session. Existing command files are preserved by default. Use `RDH_NO_START=1`
for installation only or `RDH_NO_MODIFY_PATH=1` to leave PATH unchanged.
`RDH_INSTALL_DIR` selects another absolute installation directory.
If an older Windows `rdh-agent update` fails, stop the Agent and run the installer with
`-Update` (`-Force` is an alias). This verifies the download, replaces only the
executable and retains a backup; binding and settings are preserved:

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1))) -Update -NoStart
rdh-agent --version
rdh-agent
```

See [Distribution](docs/distribution.md#bootstrap-installation) for offline
artifacts, mirrors and installer options.

### Pair and connect

Run the Agent in an interactive terminal:

```sh
rdh-agent
```

On first run, choose a project directory to share. Press Enter only if a default
is displayed. The Agent refuses to share a directory containing its private
binding or state, or a directory inside a private state tree, even read-only.
For example, share the project rather than your entire home directory.
The Agent saves this selection in local `settings.json`,
prints a pairing code and verification link, and attempts to open the browser.
Review the device, shared directory and permissions there before approving.
If the browser does not open, use the printed link.

A bound Agent reuses its saved identity and roots without opening the browser.
It stays connected in the foreground until Ctrl+C or termination. Running `rdh-agent`
from a different directory does not change the saved shared directory. After an
upgrade, a binding whose root overlaps private state is refused, not silently
narrowed. To replace this binding, finish any running work, use `rdh-agent unbind` to
revoke it, then run `rdh-agent` in a local terminal and choose a separate project
when prompted. The replacement requires browser approval again.

The public commands are:

| Command | Behavior |
| --- | --- |
| `rdh-agent` | Start the Agent; request browser approval when unbound. |
| `rdh-agent unbind` | Stop the Agent and managed work, revoke the binding, and cancel recorded automatic startup. |
| `rdh-agent update` | Update the active managed Agent or the stopped native launcher. |
| `rdh-agent --quiet` | Hide live activity. Startup and connection notices remain visible. |
| `rdh-agent --verbose` | Show each poll, extra activity fields and connection diagnostics. |
| `rdh-agent --debug` | Also show request budgets, receipt and cluster flags, and execution time. |
| `rdh-agent --trace ./rpc.jsonl` | Write complete RPC payloads to a new, private JSONL file. Can be combined with any activity level. |
| `rdh-agent doctor` | Show the command entry, installation source, other installations, and recorded startup executable. |
| `rdh-agent --help` | Show command help. |
| `rdh-agent --version` | Show the executable version. |

Terminal activity defaults to five columns showing local time, duration, category, action and a summary. Ordinary calls appear once when the Agent prepares its response, before network delivery. Background processes show a local task number and a dash on start. The exit line repeats the number and command preview with total job duration and exit status. Normal mode hides successful process, search, receipt and update polls. Processes and searches have independent local numbers. List operations show returned counts. Verbose and debug modes keep the same columns and append the call number, phase and diagnostics. Redirected logs use UTC. Set `NO_COLOR=1` to disable colors. A timeout can leave the outcome unknown.

Set `RDH_LOG_LEVEL` to `quiet`, `normal`, `verbose` or `debug`. An explicit flag takes precedence, followed by this variable, then the legacy `RDH_VERBOSE=1`. Redirected stderr defaults to quiet. Use `RDH_LOG_LEVEL=normal rdh-agent` to include activity in redirected output.

Activity hides paths, commands, queries and browser targets by default at every level. Only set `RDH_ACTIVITY_PREVIEWS=1` in a private terminal. With previews enabled, activity logs display paths, shell commands, search queries and up to four browser actions including URLs and control names without redaction. Inline credentials are visible. Control characters are escaped and long previews are truncated (up to 512 bytes of command text). Use `rdh-agent --quiet` when sharing or recording a terminal. Activity never includes file contents, stdin, raw process output, form values or raw error messages. A slow terminal can drop activity lines. Local audit logging remains independent.

Use `rdh-agent --quiet --trace ./rpc.jsonl` to diagnose a single run without printing activity. The file must not exist. Choose a directory outside shared roots. Each line includes `ts_us` (Unix microseconds), `direction` (`in` or `out`), `frame` (`text` or `binary`) and `raw`. Decoding the JSON string `raw` yields the original UTF-8 WebSocket message payload, including whitespace. Inspect a message with `jq '.raw | fromjson' rpc.jsonl`.

Trace records incoming `request` and `operation_ack` messages and successfully sent `result` and `operation_result` messages, including replays. It excludes handshake and heartbeat traffic. The Agent sees the Hub's device RPC protocol. Original MCP client messages are only available upstream. Tool response limits still apply. Local audit summaries and rotation remain independent.

Trace files contain unredacted data including commands, file contents and outputs. They grow without rotation. Stop the Agent normally to drain the queue. If the queue fills (128 messages or 8 MiB), recording stops with an incomplete trace warning so RPCs can continue. A write error reports incomplete capture and stops tracing. Reconnects continue in the same file. An online update starts a separate file with a worker-specific suffix.

The Agent automatically selects a Core and reconnects after a network interruption. Brief recoveries are silent by default. If an interruption lasts more than five seconds, the Agent reports it once and confirms when service returns. Leave the Agent running during recovery.

### Unbind or remove the Agent

Run `rdh-agent unbind` before removing the executable. If the Hub cannot be reached,
the Agent retains a durable unbind request and blocks reuse of the old binding.
Restore connectivity and run `rdh-agent unbind` again. A manual `rdh-agent` also completes
pending revocation, then exits; run it once more to pair again.

Once unbinding completes, remove only the installed executable. Keep shared
command directories and unrelated PATH entries. Removing a program file alone
does not revoke its device identity. Local shared-directory settings are retained
for a later pairing.

### Update

For a standalone Agent connected to Core, use the device page or the command below. Both update the running worker and the installed executable. The launcher process keeps its original version until restart. Run `rdh-agent doctor` to compare all three versions.

On Linux, a previously paired native `rdh-agent` normally starts in one process. After an update the original process supervises the new worker until restart. If Core disconnects after a successful connection, you can still run `rdh-agent update` while the release source is reachable. Local installation does not confirm reconnection.

If you have an older launcher, stop the Agent and update it locally once to enable this behavior. Direct Gateway connections also require a stopped Agent. Keep the existing binding. See [online updates](docs/maintenance.md#online-updates).

```sh
rdh-agent update
```

The CLI reports the download source, progress, average speed and elapsed time. Run the command again to follow an ongoing online update. A CLI timeout leaves the background update running. It connects directly by default. With an HTTPS proxy configured, use `RDH_USE_ENV_PROXY=1 rdh-agent update` for this invocation. Online updates use the running launcher’s network settings.

The updater selects the newest published GitHub release, including prereleases,
and verifies the candidate before replacing the executable. Binding and startup
settings are preserved. If the Agent was stopped, run `rdh-agent` to reconnect.
For an npm installation, check `rdh-agent --version` and
`npm view @easelian/remote-device-agent dist-tags` before stopping the Agent.
Choose a newer version on your channel. Use `npm install -g @easelian/remote-device-agent`
for `latest` or `npm install -g @easelian/remote-device-agent@next` for `next`.
Restart `rdh-agent` after the upgrade. Run `rdh-agent doctor` to compare the
command you invoked with the executable configured for automatic startup. It
also looks for other `rdh-agent` commands on `PATH` and in known installer directories.
See [Maintenance](docs/maintenance.md#update-the-agent) for failure handling.

## Connect an AI client

Keep `rdh-agent` running and check that the device is online on the
[Devices page](https://rdh.easelian.com/devices). Choose a setup below and
authorize the client in your browser with the RDH account that paired the device.
For a device shared with you, accept the invitation and authorize the client
with your own RDH account.

| Client | Setup |
| --- | --- |
| ChatGPT | Open Remote Device Hub from the App entry available to your account, choose **Connect**, and authorize RDH. Access to the registered App depends on your OpenAI account. [Setup guide](https://rdh.easelian.com/docs/en/connect-ai) |
| Codex | Install the Remote Device Hub plugin from an entry you can access, open it in the plugin manager, and connect its required App. Your OpenAI account needs access to that App. Start a new chat after connecting. [Plugin guide](https://github.com/easelian/remote-device-plugin-codex#installable-plugin) |
| Claude and Cowork | Add a custom connector in **Settings > Connectors** with the MCP URL below. Alternatively, [build the plugin ZIP](https://github.com/easelian/remote-device-plugin-claude#validate-and-package), upload `remote-device-hub-plugin-<version>.zip` under **Customize > Plugins > Add > Upload plugin**, then connect RDH on the plugin's **Connectors** tab. |
| Claude Code | Add the RDH marketplace and install the plugin using the commands below. Restart Claude Code, check the plugin in `/plugin`, then authorize the RDH entry in `/mcp`. [Plugin guide](https://github.com/easelian/remote-device-plugin-claude#claude-code) |
| VS Code and GitHub Copilot | In VS Code 1.118 or later, install the [Remote Device Hub VSIX](https://github.com/easelian/remote-device-plugin-vscode/releases/latest) on the extension host (the SSH host for Remote SSH). Accept the sign-in prompt or run `Remote Device Hub: Sign In`. Enable RDH tools in Copilot Chat with a model that supports tools. [Extension guide](https://github.com/easelian/remote-device-plugin-vscode#get-started) |
| DeepSeek Harness | In **Plugins**, install the bundle from Git using `git+https://github.com/easelian/remote-device-plugin-dsh.git`. Enable it, approve loading if prompted, and authorize RDH when the browser opens. Requires DeepSeek Harness 0.2.0 or later. [Bundle guide](https://github.com/easelian/remote-device-plugin-dsh#install) |
| Google Antigravity | Run `agy plugin install https://github.com/easelian/remote-device-plugin-antigravity`. In the App, open **Customizations > Installed > MCP Servers** and authenticate `remote-device-hub_rdh`. In the CLI, use `/mcp`. [Plugin guide](https://github.com/easelian/remote-device-plugin-antigravity#install) |

Install the Claude Code plugin from a terminal.

```sh
claude plugin marketplace add https://github.com/easelian/remote-device-plugin-claude.git
claude plugin install remote-device-hub@easelian-rdh --scope user
```

For Claude custom connectors and other clients that support **Streamable HTTP MCP**
with OAuth authorization and token refresh, add this server URL in the client.
If the client asks for an OAuth scope, use `devices:control`.

```text
https://rdh.easelian.com/mcp
```

**Verify the connection.** Ask the client “Use Remote Device Hub to list my
authorized devices.” Check that `list_devices` returns the expected device and
that it is online. Then use `device_info` to check its shared roots and
permissions. If the device is missing, check which RDH account you authorized.
For shared devices, also check the invitation and your paid subscription. If the tools are unavailable, see
[Authorization troubleshooting](https://rdh.easelian.com/docs/en/authorization-troubleshooting).

## Permissions, startup and network

File roots and path policies constrain file tools. Shell commands run with the
Agent OS user's permissions; sharing a directory does not confine shell access
to that directory. Review shell permission separately when approving a device.
A timeout does not prove an operation had no effect; inspect uncertain write or
process outcomes before retrying.

Automatic startup is off by default. After pairing, the device owner can turn on **Start automatically at sign-in** in the device overview while the device is online. The Agent reconnects the next time the same OS user signs in. Turning it off keeps the current connection open. Shared members cannot change this setting. System services are managed locally.

An older binding may require local approval. If prompted, run `rdh-agent` on the device, approve and refresh the status. The updated Agent remembers approval for this binding until you unbind. Windows automatic startup uses the standard `LOCALAPPDATA` configuration directory.
Unbinding cancels startup registrations recorded for the binding. The public CLI
contains only the commands listed above.

The configuration directory is normally `~/.config/remote-device-hub` on POSIX
and `%LOCALAPPDATA%\remote-device-hub` on Windows. POSIX honors `XDG_CONFIG_HOME`.
It contains private binding state and `settings.json`; permissions are checked
before use. Keep credentials and pending lifecycle records private.

New pairings use the Hub address compiled into
[deployment_defaults.rs](src/deployment_defaults.rs). An existing binding keeps
its saved Hub. Connections are direct by default; `RDH_USE_ENV_PROXY=1` enables
local proxy variables and `RDH_CA_BUNDLE` adds PEM trust roots.
See [Network configuration](docs/network.md) and [Hardening](docs/hardening.md).

## Browser tasks

Browser sessions require an active Pro period and a Linux x86_64 Agent built with `experimental-browser-bidi`. Only the device owner can use the browser. Enable it on the device page and in the local policy, then check `device_info.capabilities.browser.available`. See the [browser guide](docs/browser.md).

## Development and documentation

Use Rust 1.93.0 and the checked-in lockfile. Build and test instructions are in
[Maintenance](docs/maintenance.md#build-and-validate); platform execution requires
the corresponding OS, linker and SDK. Source inspection and cross-compilation do
not establish native runtime behavior or power-loss durability.

- [Code navigation](docs/code-structure.md) ([简体中文](docs/code-structure-zhCN.md)): source ownership and reading order.
- [Lifecycle](docs/native-lifecycle.md) ([简体中文](docs/native-lifecycle-zhCN.md)): startup, unbinding and executable replacement.
- [Architecture](docs/architecture.md): connections, requests and work lifetimes.
- [Browser implementation and maintenance](docs/browser-implementation-zhCN.md) covers backend selection, page actions, diagnostics, human control and rollback.
- [Browser tool reference](docs/browser-ai-interface-zhCN.md) covers page actions, file approvals and results.
- [Distribution](docs/distribution.md): artifacts, installers and release preparation.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
Bundled dependencies retain their own licenses in each native artifact's
manifest and license directory.
