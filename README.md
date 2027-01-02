# Remote Device Agent

English | [简体中文](README-zhCN.md)

Remote Device Hub (RDH) lets AI assistants like ChatGPT, Claude and Codex search files, edit code, run commands and call approved local MCP tools on your remote devices.

Install `rdh-agent` on each Linux, macOS or Windows device you want to connect
to RDH. The Agent runs tasks with the permissions of the local user who starts it.

<a name="install-and-run"></a>

## Quick start

<a name="install-with-a-script"></a>

### 1. Install the Agent

Remote Device Agent is [open source on GitHub](https://github.com/easelian/remote-device-agent) under the [Apache 2.0 license](LICENSE). Review the [shell script](packaging/install.sh) or [PowerShell script](packaging/install.ps1) before running it.

**Linux and macOS** require `curl` and either `sha256sum` or `shasum`.

```sh
curl -fsSL https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/easelian/remote-device-agent/main/packaging/install.ps1 | iex
```

<details>
<summary>If GitHub is unavailable, install from the RDH mirror</summary>

**Linux and macOS**

```sh
curl -fsSL https://rdh.easelian.com/agent/release/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://rdh.easelian.com/agent/release/install.ps1 | iex
```

</details>

The script selects the latest published release, including prereleases. It verifies the SHA-256 checksum and version before installing and starting the Agent. For npm or offline setup, see [Installation options](#installation-options).

<a name="pair-and-connect"></a>

### 2. Pair your device

A pairing code is valid for 10 minutes. If the connection drops, leave the Agent running. It retries automatically and checks whether you already approved the request before getting a new code. If you stopped the Agent, run `rdh-agent` again. A paired device reconnects without a new code.

If you closed the pairing page, run `rdh-agent` again to reopen the current request. Running the install command again starts an existing copy only if its checksum matches the selected release. Keep the original terminal open. If the Agent did not start, open a new terminal and run `rdh-agent`. You can also use the full path printed by the installer.

1. New pairings use your home directory by default. Check `File roots` in the terminal. File tools exclude top-level dot entries, `Library`, `AppData` and private Agent directories. Only the owner can access personal files. Existing bindings keep their original directories.
2. Open the printed link if the browser does not open. Sign in and check the device, directory and permissions. **Shared directories limit file tools. If you allow shell access, commands can reach other files with your OS account’s permissions.**
3. Review the device and file scope. The default, “View only”, allows reading and searching files. “Manage device” also allows file changes and shell commands. Select “Approve pairing” to confirm. Leave the Agent running.

While the device is online, its owner can open [Devices](https://rdh.easelian.com/devices), select the device and save changes under Permissions without pairing again. Changes take effect when confirmed by the Agent. Members keep their original access limits.

To share an existing project, run `rdh-agent --work-dir "/path/to/project"` before pairing. If pairing has already started or the device is bound, run `rdh-agent unbind` first and wait for it to finish. This stops managed tasks and revokes the old binding. A normal restart keeps the saved folder.

<a name="connect-an-ai-client"></a>

### 3. Connect an AI client

Connect Remote Device Hub in your AI client and authorize the account you used for pairing. For a shared device, accept the invitation and use your own account.

<details>
<summary>Setup for ChatGPT, Codex, Claude, VS Code, DeepSeek Harness and Antigravity</summary>

| Client | Setup |
| --- | --- |
| ChatGPT | Open Remote Device Hub from the App entry available to your account, choose **Connect**, and authorize RDH. Access to the registered App depends on your OpenAI account. [Setup guide](https://rdh.easelian.com/docs/en/connect-ai) |
| Codex | Install the Remote Device Hub plugin from an entry you can access, open it in the plugin manager, and connect its required App. Your OpenAI account needs access to that App. Start a new chat after connecting. [Plugin guide](https://github.com/easelian/remote-device-plugin-codex#installable-plugin) |
| Claude and Cowork | Add a custom connector in **Settings > Connectors** with the MCP URL below. Alternatively, [build the plugin ZIP](https://github.com/easelian/remote-device-plugin-claude#validate-and-package), upload `remote-device-hub-plugin-<version>.zip` under **Customize > Plugins > Add > Upload plugin**, then connect RDH on the plugin's **Connectors** tab. |
| Claude Code | Add the RDH marketplace and install the plugin using the commands below. Restart Claude Code, check the plugin in `/plugin`, then authorize the RDH entry in `/mcp`. [Plugin guide](https://github.com/easelian/remote-device-plugin-claude#claude-code) |
| VS Code and GitHub Copilot | In VS Code 1.118 or later, install the [Remote Device Hub VSIX](https://github.com/easelian/remote-device-plugin-vscode/releases/latest) on the extension host (the SSH host for Remote SSH). Accept the sign-in prompt or run `Remote Device Hub: Sign In`. Enable RDH tools in Copilot Chat with a model that supports tools. [Extension guide](https://github.com/easelian/remote-device-plugin-vscode#get-started) |
| DeepSeek Harness | In **Plugins**, install the bundle from Git using `git+https://github.com/easelian/remote-device-plugin-dsh.git`. Enable it, approve loading if prompted, and authorize RDH when the browser opens. Requires DeepSeek Harness 0.2.0 or later. [Bundle guide](https://github.com/easelian/remote-device-plugin-dsh#install) |
| Google Antigravity | Run `agy plugin install https://github.com/easelian/remote-device-plugin-antigravity`. In the App, open **Customizations > Installed > MCP Servers** and authenticate `remote-device-hub_rdh`. In the CLI, use `/mcp`. [Plugin guide](https://github.com/easelian/remote-device-plugin-antigravity#install) |

**Claude Code**

```sh
claude plugin marketplace add https://github.com/easelian/remote-device-plugin-claude.git
claude plugin install remote-device-hub@easelian-rdh --scope user
```

</details>

For Claude custom connectors and other Streamable HTTP MCP clients with OAuth and token refresh, use this URL. If prompted for a scope, enter `devices:control`.

```text
https://rdh.easelian.com/mcp
```

### 4. Verify the connection

Send these read-only requests one at a time. Replace “my test device” with a device name from the first reply.

> Use Remote Device Hub to list my authorized devices and tell me which are online.

> Show the shared directories and permissions on my test device. Do not change files or run commands.

Check that `list_devices` shows the device online and `device_info` reports the expected access. If the device is missing, check the authorized account and, for shared devices, the invitation and paid subscription. See [Authorization troubleshooting](https://rdh.easelian.com/docs/en/authorization-troubleshooting).

## Everyday use

Run `rdh-agent` to reconnect with the saved device and directories. Changing the current directory does not change the share. Ctrl+C stops the foreground Agent without unbinding it.

When several regions are open for registration, the Agent measures their connection latency before showing the pairing code. The Hub checks capacity and eligibility again when you approve. Pairing a new device leaves the billing region of an existing account unchanged. After a planned server upgrade, the Agent can switch back to a faster connection once the route is stable and the device is idle.

| Task | What to do |
| --- | --- |
| Start at sign-in | As the owner, enable **Start automatically at sign-in** on the online device’s overview. It is off by default. |
| Manage local MCP tools | Run `rdh-agent mcp list` to see services or `rdh-agent mcp check NAME` to [check an export](docs/configuration.md#local-mcp-tools). |
| Check the installation | Run `rdh-agent doctor` to see paths and versions. |
| Update | [Check your installation and update](#update) without unbinding. |
| Hide activity | Use `rdh-agent --quiet`. Run `rdh-agent --help` for all options. |
| Unbind | Run `rdh-agent unbind` before [removing the Agent](#uninstall). |

## Connect local MCP tools

Ask AI to look up issues or search internal docs from your development machine. Configure services once on the device and use approved tools across AI clients connected to RDH.

Local MCP is off by default and available only to the device owner. We recommend `rdh-agent` 0.9.0-rc.24 or later. Follow the [configuration guide](docs/configuration.md#local-mcp-tools) to add a stdio service or a Streamable HTTP service on a loopback address. Only allowlist tools you are ready to authorize immediately. Tools run with the service’s own permissions.

Choose your device in [Devices](https://rdh.easelian.com/devices) and open **MCP**. Before the first save, additions to the allowlist are approved automatically. After you click **Save permissions**, select new tools and save again to approve them. [Learn about grant modes](https://rdh.easelian.com/docs/en/permissions#section-2).

## Installation options

The scripts install `$HOME/.local/bin/rdh-agent` on Linux and macOS or `%LOCALAPPDATA%\RemoteDeviceAgent\rdh-agent.exe` on Windows. They preserve existing commands. For an existing installation, see [Update](#update).

When the release includes a self-extracting download, the scripts and `rdh-agent update` use it automatically. They verify both the package and the extracted executable. No decompression utility is required. The installed Agent runs directly.

<details>
<summary>Use npm instead of the script</summary>

Node 22.14 or later is required for npm. Choose one channel. If `latest` is older than 0.9.0-rc.24 and you need local MCP settings, use `next`. Check the installed version with `rdh-agent --version`.

**Default (`latest`)**

```sh
npm install -g @easelian/remote-device-agent
```

**Prerelease (`next`)**

```sh
npm install -g @easelian/remote-device-agent@next
```

The main package contains a Node launcher. npm installs the optional native build for
the current operating system and CPU, with separate glibc and musl builds on
Linux. The Linux GNU builds for x64 and ARM64 target glibc 2.35 or later.

The native binaries and bootstrap installers run independently of Node and npm. After npm installation, run `rdh-agent` to pair. The standalone install script starts the Agent in the foreground even without a terminal. Approve pairing in your browser and keep the process running. For install-only jobs, set `RDH_NO_START=1`.

</details>

<details>
<summary>Choose the version, directory or startup behavior</summary>

These options apply to the installer. Set environment variables before running it.

| Setting | Effect |
| --- | --- |
| `RDH_VERSION` | Pin a release. Without a version or offline binary, discovery still tries GitHub first, even with `RDH_BASE`. |
| `RDH_BASE` | Use an HTTPS mirror or local artifact directory. |
| `RDH_INSTALL_DIR` | Set an absolute installation directory. |
| `RDH_LIBC=gnu` | Choose GNU instead of the default musl build on Linux. |
| `RDH_NO_START=1` | Skip launch (`--no-start` or `-NoStart`). |
| `RDH_NO_MODIFY_PATH=1` | Leave PATH unchanged (`--no-modify-path` or `-NoModifyPath`). |

On POSIX, `RDH_SHELL_RC` selects a shell startup file. Open a new terminal to load PATH. Windows also updates the current PowerShell session. For unattended installation, disable launch and PATH changes.

</details>

<details>
<summary>Offline installation and custom mirrors</summary>

Even if you download the script from RDH, it normally queries GitHub first. If lookup fails it checks the RDH index. If a download fails it tries the same version on the mirror. Run the examples from the repository root. See [Release artifacts](docs/maintenance.md#release-artifacts) for platform names.

Save the appropriate `.sfx` or `.sfx.exe` and the same release's `SHA256SUMS` in one directory.
For older releases, use the raw executable and its `SHA256SUMS` or adjacent `.sha256` file.
Replace the version and absolute paths in the examples below.

For Linux x64 musl:

```sh
RDH_INSTALL_DIR=/absolute/new-bin sh packaging/install.sh \
  --offline /absolute/artifacts/rdh-VERSION-linux-x64-musl.sfx --no-start
```

For a GNU Linux binary, add `--libc gnu`. On macOS use the matching `darwin`
filename. For Windows x64:

```powershell
$env:RDH_INSTALL_DIR = 'C:\Path\NewInstall'
.\packaging\install.ps1 -Offline 'C:\Artifacts\rdh-VERSION-win32-x64.sfx.exe' -NoStart
```

For an HTTPS mirror, use `--version VERSION --base HTTPS_URL` or
`-Version VERSION -Base HTTPS_URL`. The scripts require HTTPS for network downloads
and redirects. They verify the selected filename, size, SHA-256 and reported
version before publishing the command. Checksums from the same source establish
content consistency; access to the artifact source remains part of the trust
boundary.

</details>

## Update

Run `rdh-agent doctor` to check how the Agent was installed. Finish any pending unbind first. Updates preserve the binding and startup settings.

**Standalone** — Use the device page or run the command below in another terminal. A successful online update needs no restart. If the Agent was stopped, start it again with `rdh-agent`.

```sh
rdh-agent update
```

**npm** — Compare `rdh-agent --version` and `npm view @easelian/remote-device-agent dist-tags`. If your channel has a newer version, stop the Agent, repeat the [npm installation](#installation-options) for that channel and restart.

<details>
<summary>Older versions, interrupted updates and proxies</summary>

- If you used `rdh`, reinstall and change startup entries to `rdh-agent`. The Linux user unit is `rdh-agent.service`.
- Older launchers may require one stopped update. Direct Gateway connections always require a stopped update. If work is active or receipts are pending, let them finish first.
- After 30 seconds without progress the CLI prints a notice. After 15 minutes it stops waiting. Run `rdh-agent update` again to follow a background update.
- Compare installed and running versions with `rdh-agent doctor`. The launcher may show its previous version until restart. On Linux, `installed-local` after a disconnection confirms installation only. Check that the device comes back online.
- `rdh-agent update` can use the shell's HTTPS proxy with `RDH_USE_ENV_PROXY=1` while the Agent is running. The launcher enforces its explicit proxy policy. Older launchers use their own environment until restarted with the new version. See [Configuration](docs/configuration.md#proxy-and-trust-settings).

</details>

<details>
<summary>Repair a Windows installation</summary>

Stop the Agent and use the current installer independently of the old updater:

```powershell
& ([scriptblock]::Create((irm https://rdh.easelian.com/agent/release/install.ps1))) -Update -NoStart
rdh-agent --version
rdh-agent
```

`-Force` is an alias for `-Update`; it does not bypass verification. For a saved script, run the following command.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -Update -NoStart
```

The installer is ASCII-only so Windows PowerShell 5.1 can read it without relying
on a UTF-8 BOM. `RDH_UPDATE=1` also enables updates
when using `irm ... | iex`; remove that environment variable afterward.

The installer uses `RDH_INSTALL_DIR` or the default installation directory,
checks the candidate's SHA-256 and version, rejects linked or busy targets, and
retains the original executable as `.rdh-previous-<random>.exe` beside `rdh-agent.exe`.
It does not run the old updater or modify binding files, settings, or storage
ACLs. If replacement fails after moving the original to its backup, it attempts
to restore the original and reports any retained backup. After checking the new
version and reconnection, the named backup can be removed. A same-version repair
is supported; specify `-Version` only when deliberately selecting a release.

</details>

## Uninstall

Finish active tasks first. Run `rdh-agent doctor` to identify the installation, then `rdh-agent unbind` to stop managed work, revoke access and cancel recorded startup. If offline, reconnect and repeat the unbind command before removing anything.

Once unbinding completes, remove only the installed executable for a script installation. For a global npm installation, run `npm uninstall -g @easelian/remote-device-agent`. Unbinding preserves the shared directory settings.

## Guides

- [Configuration and diagnostics](docs/configuration.md)
- [Browser tasks and tools](docs/browser.md)
- [Architecture, build and release](docs/maintenance.md)

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
Bundled dependencies retain their own licenses in each native artifact's
manifest and license directory.
