# Agent development

English | [简体中文](maintenance-zhCN.md) · [README](../README.md)

[Build](#build-and-validate) · [Architecture](#architecture) · [Updates](#updates) · [Release](#prepare-a-release)

## Build and validate

Run from the repository root using Cargo from rustup, Rust 1.93.0 with rustfmt and clippy, the checked-in `Cargo.lock` and the platform linker and SDK.

```sh
cargo +1.93.0 fmt --all -- --check
cargo +1.93.0 clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo +1.93.0 test --release --locked --workspace --all-targets --all-features --no-fail-fast
```

Session tests need local sockets. Platform isolation and startup tests may need
OS facilities or a disposable host. Ignored tests are not covered by an ordinary
run; inspect [Agent CI](../.github/workflows/ci.yml) for platform-specific commands.
Native Rust builds and tests do not require npm; npm packaging checks require
Node and npm. A passing cross-build does not establish runtime behavior.

Release builds use full LTO. The Agent package uses `opt-level = "z"` and
one codegen unit. Dependencies use their normal release settings. Release
artifacts retain symbol names for diagnostics. The `ci` profile uses 16 Agent
codegen units, `opt-level = "s"` and disables LTO for iteration.

Focused lifecycle and bootstrap checks are:

```sh
cargo +1.93.0 test --locked --lib cli::tests
cargo +1.93.0 test --locked --test pairing_session
cargo +1.93.0 test --locked --test lifecycle_recovery
cargo +1.93.0 test --locked --lib self_update::tests
cargo +1.93.0 test --locked --test native_bootstrap
```

Browser session tests drive a real Chromium and are ignored by an ordinary run.
Name a browser that can start with its sandbox under your account:

```sh
RDH_BROWSER_EXECUTABLE=/opt/google/chrome/chrome \
  cargo +1.93.0 test --locked --features experimental-browser-bidi \
  --test browser_session -- --ignored --test-threads=1
```

Browser sessions exist only in a build with the `experimental-browser-bidi`
feature on Linux x86_64, so these tests need that feature. Results depend on
the browser build. A browser confined by its packaging, such as a snap, may not
reach the test's private profile and upload directories.

The Windows updater tests include a copied test executable that replaces its own
running image. Run that test on Windows; Linux tests cannot validate the Windows
replacement operation. Tests using real startup registrations or user PATH
changes belong on disposable hosts.

To build a development artifact, replace the target with the host target and
choose an unused output directory:

```sh
cargo +1.93.0 run --locked -p xtask -- native-development \
  --target x86_64-unknown-linux-gnu --out .build/native-development
```

The builder records source and toolchain metadata, includes dependency licenses,
and checks the extracted archive against its inventory. A dirty source tree is
recorded as dirty. See [Installation options](../README.md#installation-options) for installing a local
artifact. These commands are validation procedures, not a record of completed
checks.

## Architecture

The Agent opens outbound WSS connections. Dotted arrows show messages on this connection. No inbound HTTP or MCP listener is required. Auth handles sign-in, Gate pairs devices and routes calls, and Core manages connections, admission and receipts.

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

| Source | Responsibility |
| --- | --- |
| [main.rs](../src/main.rs), [cli.rs](../src/cli.rs) | Start, unbind and update use the async runtime. Diagnostics, help and version run synchronously. |
| [app.rs](../src/app.rs), [pairing.rs](../src/pairing.rs), [config.rs](../src/config.rs) | Validate local state, pair or reuse identity, coordinate launch and cleanup. |
| [profile_lock](../src/profile_lock/mod.rs), [process_identity.rs](../src/process_identity.rs), [storage](../src/storage/mod.rs) | Enforce profile exclusion using PID and process start identity, with private platform storage. |
| [session.rs](../src/session.rs), [transport.rs](../src/transport.rs), [rpc.rs](../src/rpc.rs) | Session state, request admission, bounded output, dispatch and deadlines. |
| [files](../src/files/mod.rs), [searches.rs](../src/searches.rs) | Shared file/search contracts with POSIX descriptor and Windows handle backends. |
| [processes/mod.rs](../src/processes/mod.rs) | Own process jobs, pipes, output and POSIX process-group or Windows Job Object cleanup. |
| [policy.rs](../src/policy.rs), [sandbox.rs](../src/sandbox.rs), [audit](../src/audit/mod.rs) | Local restrictions, command isolation, redacted durable audit records. |
| [startup](../src/startup/mod.rs) | Binding-scoped owner authorization, legacy approval and native login startup. |
| [binding](../src/binding/mod.rs), [self_update.rs](../src/self_update.rs) | Durable unbind intent, process coordination and verified binary replacement. |
| [xtask](../xtask/src/main.rs) | Native artifacts, provenance, license collection and archive round-trip checks. |
| [browser](../src/browser/runtime.rs) | Session ownership, human control and browser files. |
| [online_update](../src/online_update.rs) | Worker handover and installation. |

The default configuration directory is `~/.config/remote-device-hub` on POSIX and `%LOCALAPPDATA%\remote-device-hub` on Windows. `XDG_CONFIG_HOME` takes precedence. Windows sign-in startup requires the standard location. Pairing saves the chosen roots in `settings.json`. A valid existing binding reuses its Hub and roots. No shared root may overlap private state.

The Agent authenticates to Gate with its device credential and gets a single-use ticket for Core. The session completes `hello`, `ready`, `ready_ack` and `active` before serving requests. After a disconnect, the Agent requests a fresh ticket. See [Network](configuration.md) for recovery timing.

### Request execution

After validating the envelope and request ID, the Agent admits up to eight ordinary operations. Browser work has two separate slots, selected human control actions have one, and status queries have one. Dispatch checks policy and any required pre-execution audit. Replies carry the original request ID through a bounded queue.

The default RPC response deadline is 20 seconds. Expiring a response or losing its socket does not cancel underlying filesystem I/O; that operation keeps its concurrency slot until it settles. An expired mutation can still have effects. Inspect the target state before retrying an operation with an unknown outcome.

During a disconnect, already admitted work can finish while the Agent reconnects. Pending receipts are replayed after activation. The Agent keeps up to 1,024 receipts, evicting acknowledged, settled records first. It retains managed processes and bounded output for up to 5 minutes offline. After a crash, jobs and output cannot be recovered. External commands may still be running. Check effects before retrying.

### Browser backends

| Backend | Requirements | Page model |
| --- | --- | --- |
| Chromium CDP | Linux x86_64, `experimental-browser-bidi`, `browser.enabled`, `browser.capability_v2` not set to `false`, Chromium installed | `semantic_dom_v1` plus advertised extensions |
| Firefox BiDi | Same build and policy, absolute `browser.firefox_executable` path, Linux namespaces and pidfd | Same model with backend-specific coverage and capabilities |

`open` defaults to Chromium. Specify `"browser": "firefox"` when creating a session to choose Firefox. Inspect `available` and `reason` in `device_info.capabilities.browser`, then check `v2.backends[]`.

See [browser tools](browser.md#browser-tools). [Step parsing](../src/browser/runtime/v2/front.rs) calls [session logic](../src/browser/runtime/v2.rs) and [page semantics](../src/browser/semantic/page.rs). [Control](../src/browser/control.rs) checks ownership before input and delivery. Review [file limits](../src/browser/files.rs) and [profile storage](../src/browser/profiles.rs) before changing cleanup.

## Updates

On Linux, a previously paired standalone `rdh-agent` normally starts in one process. First pairing, `--trace` and a newer selected worker use a child process. After handover the foreground PID supervises the new worker until restart.

If Core disconnects after a successful connection in this run, the Linux CLI can request an update while the release source is reachable. The request expires on reconnection. Active work or unacknowledged operation receipts block handover. The candidate must acquire the instance lock and pass local identity and version checks. The `installed-local` result confirms installation only. The worker continues trying to reconnect. Device-page requests and updates started while connected always require Core confirmation.

The [launcher](../src/online_update.rs) verifies the download and probes Core before it pauses the idle worker. The candidate waits before dispatching new calls. The launcher checks its PID, process start time, device, version, Core connection and executable digest. It then replaces the installed executable under an installation lock. A failure before publication stops the candidate and requests that the old worker resume.

The installed file determines the next launch. A legacy selected worker newer than the installation can still start. Updating to that same release verifies its digest and installs the matching file without disconnecting it. After a successful online update, `rdh-agent doctor` shows matching installed and running versions. The original launcher process keeps its version until restart. If acknowledgement fails after publication, check the installed and running versions before retrying.

A stopped update takes both the instance and installation locks. Unix uses atomic rename and synchronizes the parent directory. Windows uses `ReplaceFileW` with a backup under `.rdh-previous-*`. If the command path is missing after interruption, inspect that backup or reinstall. See [Update and recovery](../README.md#update).

## Release artifacts

Archives include the executable, provenance and dependency licenses. Match the target OS, CPU and libc. A cross-build alone does not establish native runtime support.

| Platform suffix | Rust target | Archive |
| --- | --- | --- |
| `linux-x64-gnu` | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| `linux-arm64-gnu` | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| `linux-x64-musl` | `x86_64-unknown-linux-musl` | `.tar.gz` |
| `linux-arm64-musl` | `aarch64-unknown-linux-musl` | `.tar.gz` |
| `darwin-x64` | `x86_64-apple-darwin` | `.tar.gz` |
| `darwin-arm64` | `aarch64-apple-darwin` | `.tar.gz` |
| `win32-x64` | `x86_64-pc-windows-msvc` | `.zip` |
| `win32-arm64` | `aarch64-pc-windows-msvc` | `.zip` |

The public command is `rdh-agent`. Raw downloads use `rdh-VERSION-PLATFORM` with `.exe` on Windows. Verify against `SHA256SUMS`. The npm launcher invokes the internal `rdh` or `rdh.exe` file in its platform package.

The [package builder](../packaging/sfx/build.py) uses Node 24 and a pinned Zstandard source archive. Native CI builds a standalone decoder with musl on Linux, the system compiler on macOS and the static CRT on Windows. Windows release builds also link the Agent's CRT statically. CI rejects packages over 5,000,000 bytes and checks that extraction with an empty PATH reproduces the exact executable.

Scripts and updated Agents select `.sfx` (Windows `.sfx.exe`) from `SHA256SUMS`, verify the package before execution and verify the output before checking its version. A mirror must match both known digests. Keep the raw asset for old clients and releases. An older launcher may still fetch the raw file until restarted.

## Prepare a release

[prepare-release.cjs](../packaging/prepare-release.cjs) assembles the eight native
platform artifacts after checking their versions, source commits, inventories,
checksums and licenses. It includes self-extracting packages, raw binaries, archives, bootstrap scripts,
nine npm tarballs and `SHA256SUMS`. Additional generated metadata is not the source
used by `rdh-agent update`.

Daily pushes and PRs select Linux plus affected native platforms. Browser
changes include semantic fixtures. Installation and update changes include
the archive round trip. Scheduled (18:17 UTC), manual, release, shared build
and unclassified changes run full regression. Pushes compare with the last
successful main push so cancelling a superseded run preserves its coverage.

The [release workflow](../.github/workflows/release.yml) checks the tag against the
workspace version and invokes [Agent CI](../.github/workflows/ci.yml). Full runs
validate eight native targets, Chrome and Firefox, assemble the candidate once
and smoke-test its npm installation. The release job downloads that same
candidate, checks its SHA256SUMS, attests the assets and creates
a draft release. Review the actual native test results, artifacts and version
before publication. The manifest's `release_ready: false` field does not indicate
publication status.

The [npm workflow](../.github/workflows/npm-publish.yml) runs when a GitHub
Release is published. To retry a split-package release with the current workflow,
run it manually from `main` and provide the published release tag. The workflow verifies
all nine tarballs against the release checksums and GitHub attestations. It
publishes the eight platform versions first and verifies their registry
integrities before publishing the launcher to `latest` or `next`. A retry
reuses published versions with matching integrity.

After publication, a read-only job installs both the unqualified package and
`@next` into temporary directories and runs `rdh-agent --version` for each. A stable
release must match the default install. A prerelease must match `@next`.
Publishing a prerelease does not move `latest`. After promoting a prerelease
to both channels, run `bash packaging/npm/verify-install.sh both VERSION` on
Linux or macOS, replacing `VERSION` with the version without the leading `v`.

All nine versions share the npm package name `@easelian/remote-device-agent`.
Platform versions add a suffix such as `-linux-x64-gnu`; the launcher pins
these versions by npm alias. The workflow publishes platform versions under
the `native` dist-tag. The launcher uses the ordinary release version and is
the installation entry point.

For a new npm package, a maintainer with access to the npm organization can
create it by publishing one verified split platform tarball to `native`.
Configure Trusted Publishing on the package for
`easelian/remote-device-agent` and `npm-publish.yml`, with permission for
direct publish, then retry the npm workflow for that release.

To rename the public command use Python 3.11 or later and `python3 packaging/rename-command.py NEW_NAME`. Add `--server ../remote-device-server` for the website. Keep the download prefix and npm internal filenames listed in [Release artifacts](#release-artifacts).
