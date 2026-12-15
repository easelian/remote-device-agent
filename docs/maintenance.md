# Agent maintenance

Use this guide to build the Agent, update its executable, and complete a binding
removal. The user commands are `rdh-agent`, `rdh-agent unbind`, `rdh-agent update`, `rdh-agent doctor`,
`rdh-agent --help` and `rdh-agent --version`. Local state is resolved by the Agent.

## Build and validate

Use Rust 1.93.0, the checked-in `Cargo.lock`, and the target platform's linker and
SDK. Run from the repository root:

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

Build both sides of a size comparison with identical profile settings. Save
each `cargo build --release --bin rdh-agent` executable and its hash before building
tests. Cargo can relink the CLI with development dependency features when it
builds integration tests. Use `cargo test --release --lib --no-run` to build
the native browser measurement harness separately.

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
recorded as dirty. See [Distribution](distribution.md) for installing a local
artifact. These commands are validation procedures, not a record of completed
checks.

## Browser maintenance

Update the [implementation guide](browser-implementation-zhCN.md) when capabilities, ownership, resource limits or rollback procedures change. User-facing changes also belong in the browser guides. Keep one-off test outputs with the build artifacts.

## Update the Agent

### Online updates

The device owner can update a standalone Agent connected to Core through the device page or `rdh-agent update`. Both use the same launcher request. If the device still has a worker-only launcher, stop it and update the installed executable locally once. npm installations use npm. Direct Gateway connections require a stopped Agent.

On Linux, a previously paired standalone `rdh-agent` normally starts in one process. First pairing, tracing and a newer selected worker use a child process. After handover the foreground PID supervises the new worker until restart.

If Core disconnects after a successful connection in this run, the Linux CLI can request an update while the release source is reachable. The request expires on reconnection. Active work or unacknowledged operation receipts block handover. The candidate must acquire the instance lock and pass local identity and version checks. The `installed-local` result confirms installation only. The worker continues trying to reconnect. Device-page requests and updates started while connected always require Core confirmation.

The [launcher](../src/online_update.rs) verifies the download and probes Core before it pauses the idle worker. The candidate waits before dispatching new calls. The launcher checks its PID, process start time, device, version, Core connection and executable digest. It then replaces the installed executable under an installation lock. A failure before publication stops the candidate and requests that the old worker resume.

The installed file determines the next launch. A legacy selected worker newer than the installation can still start. Updating to that same release verifies its digest and installs the matching file without disconnecting it. After a successful online update, `rdh-agent doctor` shows matching installed and running versions. The original launcher process keeps its version until restart. If acknowledgement fails after publication, check the installed and running versions before retrying.

### Local updates

Run `rdh-agent doctor` to see which executable you invoked and the startup executable
for the selected profile. It also lists other commands found on `PATH` and in
known installer directories, without running them. An active Core-managed Agent
uses the same online update request as the device page. The command follows
the request for up to 15 minutes. After 30 seconds without a phase or byte-count change, it prints a notice. Download progress includes source, bytes and average rate. A timeout stops the local wait only. Run the command again to follow an ongoing update of this installation. The launcher keeps the eight most recent results in private storage.

A failed handover reports whether the old worker resumed. If the executable was installed but activation could not be confirmed, use `rdh-agent doctor` to compare installed and running versions before retrying. A successful online update requires no manual restart.

```sh
rdh-agent update
```

Pending unbind blocks both paths. Direct Gateway connections require a stopped Agent. The native installer update uses the
newest published GitHub release, including prereleases, and proceeds only when
its version is newer. It selects the current OS, CPU and Linux libc, bounds the
download, checks SHA256SUMS, and executes the candidate's version check before
replacement. The binding, shared-directory settings and startup configuration
are retained. After a stopped update, run `rdh-agent --version`, then `rdh-agent`, and confirm the
expected device reconnects.

Upgrade an npm installation with `npm install -g @easelian/remote-device-agent`.
Use `@next` to follow the prerelease channel. `rdh-agent update` directs npm users to
npm without replacing the npm-managed executable.

Download, checksum and candidate-check failures leave the installed executable
in place. On Unix, replacement uses an atomic rename and retains the original
until the directory change is synchronized; a synchronization failure attempts
to restore it. A restoration failure names the retained original in its error.
Windows requires atomic replacement support and refuses an unsupported or denied
operation without moving the installed executable aside. No successful update
message is printed when replacement fails.

Inspect the actual executable and any file named in an error before retrying an
uncertain replacement. Retain diagnostic material if restoration fails. These
filesystem operations do not establish a tested power-loss guarantee.

## Complete unbinding

Run `rdh-agent unbind` to stop the active Agent and managed work, revoke its device
access at the Hub, and cancel automatic startup recorded for that binding. Local
revocation intent is persisted so an interrupted or offline command cannot make
the old identity available for a normal restart.

If the command cannot finish, retain the configuration and pending records.
Restore connectivity, then run `rdh-agent unbind` again. A manual `rdh-agent` also completes
pending revocation and exits with instructions to run again. It does not pair a
new device in that cleanup invocation. After successful unbinding, the next
ordinary `rdh-agent` begins pairing using the saved shared-directory settings.

An ordinary restart checks both the previous Agent's PID and its process start
identity. It can reclaim ownership after that process exits, including after a
forced termination, while a live matching instance still prevents a second
runtime. An unreadable or invalid identity prevents automatic recovery.

Recovery does not rerun old operations or restore their in-memory results.
Commands started before a crash can still be running, especially on POSIX.
Inspect those commands and their effects before retrying an uncertain operation;
successful restart or unbinding does not establish that such commands stopped.
Keep pending unbind records so revocation can finish.

Once unbinding succeeds, removing the installed executable removes the program.
It does not require deleting shared directories, unrelated PATH entries, audit
records or the saved shared-directory settings.

## Release boundary

The workspace version is defined in `Cargo.toml`. Generated artifacts and logs
belong under ignored `.build/` directories or external artifact storage. Building
an artifact does not publish or deploy it. Release preparation is described in
[Distribution](distribution.md#prepare-a-release); signing and notarization are
separate from checksums and build provenance.

### Recover a Windows installation when the old updater fails

Stop the Agent and use the current installer independently of the old updater:

```powershell
& ([scriptblock]::Create((irm https://rdh.easelian.com/agent/release/install.ps1))) -Update -NoStart
rdh-agent --version
rdh-agent
```

`-Force` is an alias for `-Update`; it does not bypass verification. For a saved
script, run:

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

### Windows exFAT shared directories

Shared directories may be on exFAT while private binding/configuration storage
remains on a volume that meets the existing ACL requirements. File operations
retain directory handles and validate handle identities, including after renames.
On FAT-family drivers without the required atomic replacement support, updating
an existing file is refused with an explicit error and the original is retained.
Creating a new file, reading, listing and moving files do not require that
replacement facility. Use NTFS when atomic overwrite is required.
