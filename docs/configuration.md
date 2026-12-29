# Agent configuration and diagnostics

English | [简体中文](configuration-zhCN.md) · [README](../README.md)

[Proxy](#proxy-and-trust-settings) · [Connection issues](#diagnose-a-disconnection) · [Policy](#policy-file) · [Activity](#terminal-activity) · [Trace](#capture-a-single-run) · [Audit](#audit-logs)

Pairing and Hub connections use a direct connection by default. Set `RDH_USE_ENV_PROXY=1` in the launch environment to enable the proxy for those connections. Restart the Agent after changing its launch environment. TLS verification stays enabled.

During pairing, the Agent waits for the Hub to report approval. If the wait is interrupted or the Hub only supports polling, the Agent checks the same request periodically until it expires. When polling confirms the Hub supports notifications, the Agent resumes waiting. You do not need to approve it again.

## Proxy and trust settings

With proxy support enabled, `HTTPS_PROXY` applies to HTTPS/WSS and `HTTP_PROXY` to
HTTP/WS. `NO_PROXY` selects destinations that connect directly. Lowercase names
take precedence over uppercase names; remove conflicting entries. HTTP and HTTPS
proxy endpoints are supported. The Agent does not discover desktop proxy settings.

**Native updates** use a separate policy for public release downloads.

| `RDH_USE_ENV_PROXY` | Download route |
|---|---|
| Unset | Connect directly by default. The local update command can opt into a proxy. |
| `0` | Connect directly. |
| `1` | Require `HTTPS_PROXY`. Only destinations listed in `NO_PROXY` connect directly. |

The launcher's explicit policy takes precedence. For one local update, `RDH_USE_ENV_PROXY=1 rdh-agent update` can pass a proxy address without credentials and its `NO_PROXY` list to the launcher in a private request. Conflicting explicit modes fail. Configure authenticated proxies and trusted CAs in the launch environment. Web updates use the launcher's settings. Earlier launchers need a restart after installation to pick up this behavior.

The updater tries GitHub first, then the RDH mirror. A five-second wait for headers or the next chunk ends that download attempt. A download below 32 KiB/s over ten seconds can switch if another source is available and more than 512 KiB remain or the size is unknown. Downloads run sequentially. The selected version and any verified GitHub checksum stay fixed.

For a foreground process, replace the proxy URL below with the local endpoint:

```sh
RDH_USE_ENV_PROXY=1 HTTPS_PROXY=http://proxy.example.invalid:3128 \
  NO_PROXY=localhost,127.0.0.1,::1 rdh-agent
```

The Agent uses the platform's trusted root certificates. Set `RDH_CA_BUNDLE` to a
local PEM file to add private trust roots. The file supplements the normal roots;
it does not disable certificate or hostname validation.

Bootstrap downloads use curl or PowerShell. Browser traffic has a separate [browser proxy setting](browser.md#browser-proxy).

## Managed services

Configure the environment of the actual service or logon task. Installing a
service does not copy the installer's shell environment. On Linux, a local
systemd drop-in can reference a private environment file:

```ini
[Service]
EnvironmentFile=/absolute/private/agent-network.env
```

Example environment file

```ini
RDH_USE_ENV_PROXY=1
HTTPS_PROXY=http://proxy.example.invalid:3128
NO_PROXY=localhost,127.0.0.1,::1
RDH_CA_BUNDLE=/absolute/private/company-ca.pem
```

Use mode `0600`, with ownership suitable for the service manager. Reload the
actual unit and restart it locally; user units use `systemctl --user`. macOS and
Windows require equivalent environment configuration in their local launch
mechanism. Protect any credential-bearing files. Recheck the Hub connection after
changes. `rdh-agent update` preserves the executable path and startup registration.

## Diagnose a disconnection

On first use, `Device bound` means the Agent saved the pairing result. `Device … connected` means the device is online. After five seconds, `Still connecting to the Hub...` means the connection is still pending. With `--verbose`, `Pairing timing` shows the poll duration and HTTP status. A `202` means the decision is pending. Check `Connection timing` for probe and assignment durations and the `ready` event for WebSocket, readiness and activation times. All durations are in milliseconds. `discovery_ms` includes both probes and assignment.

Start the Agent with `rdh-agent --verbose` or `rdh-agent --debug` to see `Connection lifecycle` records. In one process, subtract the `monotonic_ms` of `disconnected` from the subsequent `ready` value. This excludes the time needed to detect packet loss.

The fast recovery budget is 12 seconds from detection. Discovery and Core connection attempts each have a 3-second cap. Handshake and activation also depend on the remaining budget. Initial fast retries add 0–199 ms of jitter. Later retries back off from 1 to 30 seconds with less than one second of additional jitter. Recovery depends on Gate, its database and an available Core. Ownership conflicts do not mark a healthy Core unreachable.

## Policy file

Hardening options are stored in a separate policy file next to the main device configuration. Its schema version is `1`:

```text
<main configuration path without .json>.policy.json
For example: ~/.config/remote-device-hub/<hash>-default.policy.json
```

The file has the same privacy requirements as the main configuration: current-user ownership and mode `0600` on Linux/macOS, or a private ACL owned by the current user with inheritance disabled on Windows. Symbolic links and Windows reparse paths are prohibited; the Agent refuses to start if it encounters them. Fields are strictly validated, and unknown fields cause an error.

On Linux, look for `Local browser policy` at startup. It prints the path of this same policy file. Check root names with `device_info`. For MCP-only changes, save the file directly. For other settings, stop the Agent, merge changes into the existing file, restart and check `device_info.hardening`.

## Make a shared directory read-only

Personal files use the root `rdh_personal`. Projects selected with `--work-dir` use `work`. Match the example to the root reported by `device_info`. This policy restricts file tools only. Shell commands still have the OS user’s permissions.

```json
{
  "version": 1,
  "readonly_roots": ["work"]
}
```

## Operation policy

The policy controls which operations may be called. Path and read-only root rules apply only to **file tools** and are checked before a request reaches the file layer:

| Field | Meaning |
| --- | --- |
| `allowed_operations` | An allowlist; omitted means unrestricted. `device_info` and `get_operation_status` are always allowed. |
| `readonly_roots` | Denies `write_file`, `edit_file`, `make_directory`, and `move_file` in these roots. Each name must identify a root in the main configuration. |
| `protected_paths` | Relative path segments. A write is denied if its path contains one of these contiguous segments at any depth. `move_file` checks both `source` and `destination` within the named `root`. |

`protected_paths` uses literal path matching, ignoring case on Windows/macOS. The file layer rejects observed symbolic links and Windows path aliases. Concurrent path replacement by another local process remains a TOCTOU limitation; these checks do not provide operating-system sandbox isolation.

**File path policies do not constrain the shell.** `start_process` runs as the Agent's user and can bypass `readonly_roots` and `protected_paths`. To constrain shell access, use sandboxing or remove `start_process` from `allowed_operations`.

## Local MCP tools

Local MCP is off by default. Merge the `mcp` section into your private policy file. Replace the examples with trusted services. The Agent reloads local MCP settings when you save. Only the device owner can use these operations through a compatible Hub. If you set `allowed_operations`, include the operations you want to use.

**Permissions are saved separately for each service.** When enabling local MCP, put only tools you are ready to authorize for AI in `allow_tools`.

- **Before the first save**, the local allowlist grants access. New additions are allowed automatically without confirmation on the web.
- **After you save**, a tool must be on both the local allowlist and the saved selection. You can click **Save permissions** with every tool selected. To allow a new tool later, select it and save again. Removing a tool from the allowlist blocks it as soon as the policy takes effect.

The website shows each service’s grant mode. **Follows the local allowlist** approves new additions automatically. **Selected tools only** requires approval for new tools. **Review required** means the previous grant could not be verified. Check the device and service configuration first. Agent 0.9.0-rc.24 does not report a mode, so a full selection may or may not have been saved. Save the current selection to require approval for future additions.

Changing a service’s state with `mcp disable` or `mcp enable` also saves the current tool selection. Repeating the same state does not write a grant.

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

1. `list_mcp_servers` reads permitted service names, descriptions and catalog status. Starting the Agent, reloading its policy, reconnecting to the Hub and listing services never start a process or contact a service.
2. `list_mcp_tools` takes `device_id` and `server`. On a cache miss the Agent starts that stdio child or connects to that Streamable HTTP service and reads `tools/list`. It returns actual definitions and input schemas permitted by both the local allowlist and the owner's selection. Follow `next_offset` until null.
3. `call_mcp_tool` takes `device_id`, `server`, `tool` and an `arguments` object. Check `result.isError` separately from delivery status. Keep the returned operation ID. Reserve one first only if you need the exact ID before dispatch. After a timeout check the receipt before retrying. Receipts do not retain the tool output.

Each server needs an explicit, nonempty `allow_tools` list. A permitted tool runs with its service's privileges even when shell commands and file writes are disabled. Keep executables, scripts and service configuration outside writable shares. Inputs and outputs pass through the Hub to the AI client and are visible in raw traces. Do not put secrets in arguments or descriptions.

Use an absolute executable path for stdio, with fixed arguments and a minimal environment. The working directory is the executable's directory. A configured shell sandbox precludes stdio services. For Streamable HTTP use a literal loopback IP. URL credentials, query strings, redirects and proxies are disabled. The Agent supports tool discovery and calls only. Each service handles one call or export check at a time. List requests can run concurrently. Limits are 16 services, 256 approved tools per service, 64 KiB of arguments and 512 KiB per reply or combined catalog.

The `catalog` field and `rdh-agent mcp list` show `pending`, `initializing`, `ready`, `stale` or `failed`. Concurrent readers share one refresh. A private in-memory snapshot becomes available only after all pages pass validation. The shortest `ttlMs` applies, capped at 60 seconds. Zero or a missing modern TTL requires revalidation. Older protocols without hints use 60 seconds. Pages must agree on `cacheScope`. Even public results stay private to the device owner. After expiry, a received `notifications/tools/list_changed` or an Agent restart, the next lookup or call fetches the list again. There is no background polling.

A direct call can open a session. Each new session reads the live catalog. The Agent checks permissions and arguments before dispatch. If the input schema changed, list tools again before resubmitting. Failed connections and discovery attempts back off from 2 to 60 seconds. The Agent never automatically repeats a call with an unknown outcome.

After five minutes without a tool call, the Agent closes its child's stdin and waits for exit. On Unix it then tries SIGTERM before forcing termination. It only releases the client connection for HTTP. Looking up tools does not extend the idle timer.

### Manage and check exports on the device

```sh
rdh-agent mcp list
rdh-agent mcp tools issues
rdh-agent mcp check issues
rdh-agent mcp disable issues
rdh-agent mcp enable issues
rdh-agent mcp reload
```

`list` and `tools` read settings without starting services. `check` starts or connects to the service as needed and refreshes the approved tool list without calling tools. A check closes any session it opened. It reports `missing` and exits with a nonzero status if an approved tool is absent. `disable` and `enable` share the website’s saved selection. Re-enabling a service preserves its selection. These commands also work on a paired device while the Agent is stopped.

When only `mcp` changes, the Agent waits for active calls to finish and keeps connections and caches for unchanged services. Switching MCP on or off at the top level briefly reconnects to the Hub. Invalid edits leave the previous settings in effect. Run `reload` to check and apply the file immediately. A stopped Agent only validates it. Restart after changing other policies such as `allowed_operations` or sandbox settings. An invalid file cannot revoke access.

If the three RDH tools above are missing in your AI client, refresh its tool list or reconnect RDH, then check the plugin and Server versions. If the tools are present, check the result of the request.

- `mcp_disabled` means the device has not enabled local MCP for AI. Run `rdh-agent mcp list` on the device and check `mcp.enabled`, `mcpServers` and each service’s `allow_tools` in the private policy. If you set `allowed_operations`, include the operations you need.
- `mcp_unsupported` means the Agent did not advertise local MCP support. Check its version and private policy. `policy_operation_denied` means the policy blocks the requested operation.
- If `list_mcp_servers` succeeds with an empty list, no services are currently available to AI. Check which services are enabled and which tools are allowed.

### Manage tool access on the web

Open **Devices → your device → MCP** as the owner. Select a service, choose which tools AI can call and save. Disabling a service hides it and preserves the selection. Viewing permissions reads the local allowlist without starting a service. Tool availability still depends on the running service. To add a service, change its command or URL, or extend the local allowlist, edit the private policy on the device.

**Check export** starts or connects to the selected service if needed and refreshes its tool list. It compares the saved selection with the names the service returns. It never calls tools. Each service allows one check every 2 seconds. The Agent waits up to 7 seconds. A listed tool can still fail at execution time. Services with no permitted tools are hidden from AI.

With `allowed_operations`, viewing requires `get_mcp_settings`. Editing also requires `set_mcp_settings`. Checking requires `get_mcp_settings`, `check_mcp_export` and `list_mcp_tools`. AI clients cannot invoke the private management operations.

The Agent saves selections beside the configuration in a private `.mcp-access.json` sidecar. A saved grant applies only to the same device binding, service name, command, arguments and URL. If these change, or if an older grant lacks a source fingerprint, review and save the selection again on the website. Revoking access during discovery cancels that refresh. If a tool is already executing, retry the change after it finishes. Keep local restrictions in the policy when downgrading to an Agent that predates web settings.

## Shell sandbox

`sandbox.mode` is either `"none"` (the default) or `"bwrap"`. The `bwrap` mode is Linux-only and requires bubblewrap plus working user namespaces. The Agent probes availability at startup and **refuses to start** if isolation is unavailable; it never silently falls back to unisolated execution.

In `bwrap` mode, each command runs with:

- A read-only root filesystem and a private tmpfs at `/tmp`.
- Separate PID, IPC, and UTS namespaces; commands terminate when the Agent process exits.
- No network access except loopback when `network: false`. `network` must be set explicitly and has no default.
- An empty tmpfs over `$HOME` when `hide_home` is enabled (the default). Absolute paths in `expose` are mounted back read-only, for example to expose toolchains. Missing paths are skipped.
- Hidden Agent configuration and audit directories after work-root mounts are applied. Custom main and sidecar configuration files are also hidden, including an audit directory created for the first time. Browser storage, which is kept in `.rdh-browser` beside the config file, is hidden wherever that file is. A hidden directory that does not exist is left alone.
- File roots mounted according to `allow_write` and `readonly_roots`. Read-only restrictions take precedence when directories overlap or multiple roots resolve to the same path. A writable child root within a read-only directory remains read-only. Directories in `expose` also remain read-only.

Windows does not support these bubblewrap or POSIX resource-limit settings and refuses to start if they are configured. macOS does not support bubblewrap.

On POSIX systems, `limits` uses the shell's `ulimit` and can also be used independently with `"mode": "none"`. Supported fields are `cpu_seconds`, `memory_kb` (virtual memory), `open_files`, and `file_size_blocks`. The unit for `file_size_blocks` follows the shell's `ulimit -f`; dash and POSIX sh use 512-byte blocks. If a limit cannot be applied, the command exits with status 126 rather than running without the limit.

## Child process environment

Child processes receive standard OS, locale and temporary-directory variables. On Windows, the Agent preserves user/session and program-directory variables, fills missing `SystemRoot`, `WINDIR` and `COMSPEC` values, and adds essential executable extensions to `PATHEXT` without dropping custom extensions. On ordinary Linux/macOS execution, it also preserves desktop-session variables such as `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY` and `WAYLAND_DISPLAY` when present in the Agent's environment. The Agent does not create a missing desktop session or load interactive shell profiles.

To pass application variables, list them in the policy file.

```json
{
  "version": 1,
  "inherit_env": ["BUILD_PROFILE", "PROJECT_MODE"]
}
```

`inherit_env` accepts at most 64 portable variable names (letters, digits and underscores, beginning with a letter or underscore). Values come from the Agent's environment at process launch and are not exposed in `device_info` or the audit log. Restart the Agent with an updated parent environment when changing application settings. `device_info.hardening.inherit_env` reports the configured names.

On Windows, `HOMEDRIVE`, `HOMEPATH`, `LOGONSERVER` and `SYSTEMDRIVE` also require
explicit `inherit_env` entries. Shell lookup checks the child's working directory
and `PATH`, using the configured extension or `.exe` when no extension is given.

Bubblewrap execution omits desktop-session variables by default. Explicit `inherit_env` names also apply to sandboxed processes, so include a session variable there only when access to that host session is intended.

The Agent captures both stdout and stderr, including shell startup errors. A failed spawn rejects `start_process` with `process_start_failed` and leaves a `failed` job in `list_processes`; `read_process` retains its bounded OS error fields without command arguments. Successful jobs report their process status and bounded output. The default process timeout is the smaller of 300 seconds and the configured maximum.

Restart the Agent and inspect `device_info.hardening`. Check `effective_operations`, `readonly_roots`, `protected_paths` and `sandbox`. The actual operation may have additional path restrictions. If a response times out, inspect the target before retrying.

## Terminal activity

| Command | Behavior |
| --- | --- |
| `rdh-agent --quiet` | Hide live activity. Startup and connection notices remain visible. |
| `rdh-agent --verbose` | Show each poll, extra activity fields and connection diagnostics. |
| `rdh-agent --debug` | Also show request budgets, receipt and cluster flags, and execution time. |

Terminal activity shows local time, duration, category, action and summary. Match background starts and exits by task number. Normal mode skips successful polls. Redirected logs use UTC. Set `NO_COLOR=1` to disable color.

### Select a log level

Set `RDH_LOG_LEVEL` to `quiet`, `normal`, `verbose` or `debug`. An explicit flag takes precedence, followed by this variable, then the legacy `RDH_VERBOSE=1`. Redirected stderr defaults to quiet. Use `RDH_LOG_LEVEL=normal rdh-agent` to include activity in redirected output.

### Show paths and commands

Activity hides paths, commands, queries and browser targets by default at every level. Only set `RDH_ACTIVITY_PREVIEWS=1` in a private terminal. With previews enabled, activity logs display paths, shell commands, search queries and up to four browser actions including URLs and control names without redaction. Inline credentials are visible. Control characters are escaped and long previews are truncated (up to 512 bytes of command text). Use `rdh-agent --quiet` when sharing or recording a terminal. Activity never includes file contents, stdin, raw process output, form values or raw error messages. A slow terminal can drop activity lines. Local audit logging remains independent.

### Connection notices

The Agent automatically selects a node and reconnects after a network interruption. Brief recoveries are silent by default. If an interruption lasts more than five seconds, the Agent reports it once and confirms when service returns. Leave the Agent running during recovery.

## Capture a single run

Trace files contain unredacted commands, file contents and outputs. Choose a **new file outside every shared directory**. Keep it private and watch free disk space. `--quiet` hides terminal activity only. Stop any existing instance first. Replace `FILE` below with the **absolute path** you chose before running the command.

```sh
rdh-agent --quiet --trace FILE
```

You can combine `--trace` with any activity level. Existing files are never overwritten. Each line includes `ts_us` (Unix microseconds), `direction` (`in` or `out`), `frame` (`text` or `binary`) and `raw`. Decoding the JSON string `raw` yields the original UTF-8 WebSocket message payload, including whitespace. Inspect a message with `jq '.raw | fromjson' FILE`.

Trace records incoming `request` and `operation_ack` messages and successfully sent `result` and `operation_result` messages, including replays. It excludes handshake and heartbeat traffic. The Agent sees the Hub's device RPC protocol. Original MCP client messages are only available upstream. Tool response limits still apply. Local audit summaries and rotation remain independent.

Stop the Agent normally to drain the queue. If the queue fills (128 messages or 8 MiB), recording stops with an incomplete trace warning so RPCs can continue. A write error reports incomplete capture and stops tracing. Reconnects continue in the same file. An online update starts a separate file with a worker-specific suffix.

## Audit logs

Local auditing is enabled even when the sidecar file or `audit.enabled` field is omitted. Set `"audit": { "enabled": false }` in the version 1 sidecar to disable it. Logs are written to `$XDG_STATE_HOME/remote-device-hub/audit/<device_id>.jsonl` (by default `~/.local/state/remote-device-hub/audit/<device_id>.jsonl` on Linux/macOS). On Windows, `XDG_STATE_HOME` also takes precedence. Otherwise Windows uses `%LOCALAPPDATA%\remote-device-hub\audit\<device_id>.jsonl`. Linux/macOS directories use mode `0700` and files `0600`; Windows uses private owner-only ACLs.

Each line summarizes a request, its outcome and duration. Connect `process_exit` to the initiating request ID. Commands, file contents, stdin, queries and raw process output are omitted. Use a trace only when you need actual payloads.

Rotation and size limits may retain fewer than 1,000 records per device across restarts. Check `device_info.hardening.local_audit` for `written`, `dropped` and `last_error`. Default audit failures do not stop work.

With `audit.required: true` the Agent refuses to start without a writable log. Before performing an operation it writes and syncs `started`. The read-only diagnostics `device_info` and `get_operation_status` use separate best-effort logging. A completion failure (`audit_write_failed`) cannot undo effects. Inspect the result before retrying.
