//! Replace the standalone executable without changing binding or startup settings.
//! Both stopped and managed updates serialize on the canonical installation.
mod routes;
pub(crate) use routes::RouteHint;
use std::{
    fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use std::process::Stdio;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use url::Url;

use crate::{
    error::{Error, Result},
    network::Network,
    update::{MAX_BINARY_BYTES, compare_versions, valid_version},
};

const RELEASE_API: &str =
    "https://api.github.com/repos/easelian/remote-device-agent/releases?per_page=1";
const RELEASE_BASE: &str = "https://github.com/easelian/remote-device-agent/releases/download";
const INDEX_TIMEOUT: Duration = Duration::from_secs(15);
const CHECKSUM_TIMEOUT: Duration = Duration::from_secs(20);
const GITHUB_BINARY_TIMEOUT: Duration = Duration::from_secs(120);
const MIRROR_BINARY_TIMEOUT: Duration = Duration::from_secs(300);

fn platform() -> Result<String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return Err(Error::message("No release supports this CPU architecture")),
    };
    let platform = match std::env::consts::OS {
        "linux" => format!(
            "linux-{arch}-{}",
            if cfg!(target_env = "musl") {
                "musl"
            } else {
                "gnu"
            }
        ),
        "macos" => format!("darwin-{arch}"),
        "windows" => format!("win32-{arch}"),
        _ => return Err(Error::message("No release supports this operating system")),
    };
    Ok(platform)
}

fn release_version(bytes: &[u8]) -> Result<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let release = value
        .as_array()
        .and_then(|v| v.first())
        .filter(|v| v.get("draft").and_then(|v| v.as_bool()) == Some(false))
        .ok_or_else(|| Error::message("No published release is available"))?;
    let version = release
        .get("tag_name")
        .and_then(|v| v.as_str())
        .and_then(|v| v.strip_prefix('v'))
        .filter(|v| valid_version(v))
        .ok_or_else(|| Error::message("Published release has an invalid version tag"))?;
    Ok(version.to_owned())
}

fn mirror_version(bytes: &[u8]) -> Result<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let version = value
        .get("tag")
        .and_then(|tag| tag.as_str())
        .and_then(|tag| tag.strip_prefix('v'))
        .filter(|version| valid_version(version) && value["version"].as_str() == Some(version))
        .ok_or_else(|| Error::message("The Easelian mirror returned an invalid version tag"))?;
    Ok(version.to_owned())
}

struct ReleaseSource<'a> {
    progress: Option<&'a crate::online_update::Progress<'a>>,
    index: &'a str,
    base: &'a str,
}

impl ReleaseSource<'_> {
    fn switching(&self, line: String) {
        eprintln!("{line}");
        if let Some(p) = self.progress {
            p.switched(line);
        }
    }

    async fn index(&self, network: &Network) -> Result<Vec<u8>> {
        if let Some(p) = self.progress {
            p.report(
                "lookup",
                Url::parse(self.index)
                    .unwrap()
                    .host_str()
                    .unwrap_or("release server"),
                "",
                None,
            );
        }
        network
            .get_update(&Url::parse(self.index).unwrap(), 1024 * 1024, INDEX_TIMEOUT)
            .await
    }

    async fn asset(
        &self,
        network: &Network,
        version: &str,
        file: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let url = Url::parse(&format!("{}/v{version}/{file}", self.base)).unwrap();
        let source = url.host_str().unwrap_or("release server");
        if file == "SHA256SUMS" {
            if let Some(p) = self.progress {
                p.report("checksum", source, version, None);
            }
            eprintln!("Fetching checksums for {version} from {source}...");
            return network.get_update(&url, limit, timeout).await;
        }
        eprintln!(
            "Downloading {file} from {source} ({}s limit)...",
            timeout.as_secs()
        );
        download_progress(
            network,
            &url,
            limit,
            timeout,
            self.progress.map(|p| (p, source, version)),
            self.base == RELEASE_BASE,
        )
        .await
    }
}

pub(crate) fn progress_line(bytes: usize, total: usize, elapsed: Duration) -> String {
    let mib = bytes as f64 / 1048576.0;
    let secs = elapsed.as_secs_f64();
    let rate = mib / secs.max(0.001);
    let amount = if total > 0 {
        let percent = (100u64 * bytes as u64 / total as u64).min(100);
        let bar = "#".repeat(percent as usize / 5);
        format!(
            "[{bar:<20}] {percent:3}%  {mib:.2}/{:.2} MiB",
            total as f64 / 1048576.0
        )
    } else if bytes == 0 {
        "Waiting for data".to_owned()
    } else {
        format!("{mib:.2} MiB")
    };
    if rate > 0.0 && rate < 0.1 {
        format!("{amount}  {:.1} KiB/s  {secs:.1}s", rate * 1024.0)
    } else {
        format!("{amount}  {rate:.2} MiB/s  {secs:.1}s")
    }
}

// The timer also ticks while DNS, redirects or a stalled body are pending.
// The HTTP read loop only updates counters. Formatting is rate-limited.
// Reuse the progress ticker. No throughput sampling on the chunk hot path.
#[derive(Default)]
struct SpeedWindow {
    at: Duration,
    bytes: usize,
}

impl SpeedWindow {
    fn slow(&mut self, now: Duration, bytes: usize, total: usize) -> bool {
        let elapsed = now.saturating_sub(self.at);
        if elapsed < Duration::from_secs(10) {
            return false;
        }
        let delta = bytes.saturating_sub(self.bytes);
        *self = Self { at: now, bytes };
        (total == 0 || total.saturating_sub(bytes) > 512 * 1024)
            && (delta as u64) < 32 * 1024 * elapsed.as_secs()
    }
}

async fn download_progress(
    network: &Network,
    url: &Url,
    limit: usize,
    timeout: Duration,
    report: Option<(&crate::online_update::Progress<'_>, &str, &str)>,
    can_switch: bool,
) -> Result<Vec<u8>> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let tty = std::io::stderr().is_terminal();
    let period = if report.is_some() {
        Duration::from_secs(1)
    } else if tty {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(10)
    };
    let started = tokio::time::Instant::now();
    if let Some((p, source, version)) = report {
        p.report("download", source, version, Some((0, 0, Duration::ZERO)));
    }
    let mut speed = SpeedWindow::default();
    let mut timer = tokio::time::interval_at(started + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let received = AtomicUsize::new(0);
    let total = AtomicUsize::new(0);
    let transfer = network.get_update_reporting(url, limit, timeout, |n, len| {
        if n == 0 {
            total.store(len.unwrap_or(0) as usize, Relaxed);
        }
        received.store(n, Relaxed);
    });
    tokio::pin!(transfer);
    loop {
        let result = tokio::select! {
            result=&mut transfer=>Some(result),
            _=timer.tick()=>None,
        };
        if can_switch
            && result.is_none()
            && speed.slow(
                started.elapsed(),
                received.load(Relaxed),
                total.load(Relaxed),
            )
        {
            if tty {
                eprintln!();
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Update download too slow for 10s",
            )
            .into());
        }
        if let Some((p, source, version)) = report {
            if let Some(Ok(bytes)) = &result {
                let line = progress_line(bytes.len(), bytes.len(), started.elapsed());
                let _ = p.summary.set(format!("{source}  {version}  {line}"));
            } else {
                p.report(
                    "download",
                    source,
                    version,
                    Some((
                        received.load(Relaxed),
                        total.load(Relaxed),
                        started.elapsed(),
                    )),
                );
            }
            if !tty && result.is_none() && !started.elapsed().as_secs().is_multiple_of(10) {
                continue;
            }
        }
        let line = progress_line(
            received.load(Relaxed),
            total.load(Relaxed),
            started.elapsed(),
        );
        if tty {
            eprint!("\r{line:<76}");
            if result.is_some() {
                eprintln!();
            }
        } else {
            eprintln!("{line}");
        }
        if let Some(result) = result {
            return result;
        }
    }
}

async fn select_release(
    network: &Network,
    github: &ReleaseSource<'_>,
    mirror: &ReleaseSource<'_>,
) -> Result<(String, bool)> {
    match github
        .index(network)
        .await
        .and_then(|bytes| release_version(&bytes))
    {
        Ok(version) => Ok((version, false)),
        Err(error) => {
            github.switching(format!(
                "GitHub release lookup failed ({error}). Checking the Easelian mirror."
            ));
            let bytes = mirror.index(network).await?;
            Ok((mirror_version(&bytes)?, true))
        }
    }
}

async fn download_release(
    network: &Network,
    github: &ReleaseSource<'_>,
    mirror: &ReleaseSource<'_>,
    version: &str,
    name: &str,
    use_mirror: bool,
) -> Result<(Vec<u8>, Assets)> {
    let mut github_hash = None;
    if !use_mirror {
        let sums = github
            .asset(network, version, "SHA256SUMS", 65536, CHECKSUM_TIMEOUT)
            .await;
        let error = match sums {
            Ok(sums) => {
                let expected = Assets::parse(&sums, name)?;
                let (file, limit) = expected.download(name);
                match github
                    .asset(network, version, file, limit, GITHUB_BINARY_TIMEOUT)
                    .await
                {
                    Ok(binary) => return Ok((binary, expected)),
                    Err(error) => {
                        github_hash = Some(expected);
                        error
                    }
                }
            }
            Err(error) => error,
        };
        github.switching(format!(
            "GitHub download failed ({error}). Trying the Easelian mirror for {version}."
        ));
    }
    let sums = mirror
        .asset(network, version, "SHA256SUMS", 65536, CHECKSUM_TIMEOUT)
        .await?;
    let expected = Assets::parse(&sums, name)?;
    let (file, limit) = expected.download(name);
    if github_hash.is_some_and(|hash| hash != expected) {
        return Err(Error::message(
            "Easelian mirror checksum differs from GitHub",
        ));
    }
    let binary = mirror
        .asset(network, version, file, limit, MIRROR_BINARY_TIMEOUT)
        .await?;
    Ok((binary, expected))
}

// Older manifests only list the raw executable. With a package, pin both
// digests before switching sources so a mirror cannot downgrade the transfer.
#[derive(Debug, PartialEq)]
struct Assets {
    raw: String,
    package: Option<(String, String)>,
}

const MAX_PACKAGE: usize = 5_000_000;

impl Assets {
    fn parse(bytes: &[u8], name: &str) -> Result<Self> {
        let package_name = match name.strip_suffix(".exe") {
            Some(base) => format!("{base}.sfx.exe"),
            None => format!("{name}.sfx"),
        };
        let mut raw = None;
        let mut package = None;
        let text =
            std::str::from_utf8(bytes).map_err(|_| Error::message("Invalid checksum record"))?;
        for line in text.lines() {
            let Some((digest, file)) = line.split_once("  ") else {
                return Err(Error::message("Invalid checksum record"));
            };
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || file.is_empty()
                || file.bytes().any(|b| b.is_ascii_whitespace())
            {
                return Err(Error::message("Invalid checksum record"));
            }
            let slot = if file == name {
                &mut raw
            } else if file == package_name {
                &mut package
            } else {
                continue;
            };
            if slot.replace(digest.to_owned()).is_some() {
                return Err(Error::message("Duplicate checksum record"));
            }
        }
        Ok(Self {
            raw: raw.ok_or_else(|| Error::message("Release has no checksum for this platform"))?,
            package: package.map(|hash| (package_name, hash)),
        })
    }

    fn download<'a>(&'a self, name: &'a str) -> (&'a str, usize) {
        match &self.package {
            Some((file, _)) => (file, MAX_PACKAGE),
            None => (name, MAX_BINARY_BYTES as usize),
        }
    }

    async fn unpack(&self, target: &Path, bytes: Vec<u8>) -> Result<Vec<u8>> {
        let Some((_, expected)) = &self.package else {
            return Ok(bytes);
        };
        if bytes.len() > MAX_PACKAGE {
            return Err(Error::message("Agent package exceeds 5 MB"));
        }
        // stage verifies SHA-256 before creating an executable. The helper takes
        // no paths, writes only to stdout and never runs the embedded Agent.
        let package = stage(target, &bytes, expected)?;
        eprintln!("Extracting verified Agent package...");
        run_candidate(&package.0, "--extract", &bytes, MAX_BINARY_BYTES).await
    }
}

struct Candidate(PathBuf);
impl Drop for Candidate {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn stage_with(
    target: &Path,
    bytes: &[u8],
    expected: &str,
    create: impl FnOnce(&Path) -> Result<fs::File>,
) -> Result<Candidate> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_BINARY_BYTES {
        return Err(Error::message("Update executable has an invalid size"));
    }
    if format!("{:x}", Sha256::digest(bytes)) != expected {
        return Err(Error::message("Update executable checksum mismatch"));
    }
    let parent = target
        .parent()
        .ok_or_else(|| Error::message("Executable has no parent directory"))?;
    let path = parent.join(format!(
        ".rdh-stage-{}{}",
        crate::random::hex_token::<16>()?,
        if cfg!(windows) { ".exe" } else { "" }
    ));
    let mut file = create(&path)?;
    let candidate = Candidate(path);
    // Private Windows handles deny sharing, including deletion on error.
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    written?;
    Ok(candidate)
}

fn stage(target: &Path, bytes: &[u8], expected: &str) -> Result<Candidate> {
    stage_with(target, bytes, expected, |path| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o700);
        }
        Ok(options.open(path)?)
    })
}

fn publish_worker(image: &Path, bytes: &[u8], expected: &str) -> Result<()> {
    // A worker lives in private storage. On Windows an inherited ACL
    // cannot satisfy the protected DACL check used before launching it.
    #[cfg(windows)]
    let copy = stage_with(image, bytes, expected, crate::storage::create_private_file)?;
    #[cfg(not(windows))]
    let copy = stage(image, bytes, expected)?;
    fs::rename(&copy.0, image)?;
    Ok(())
}

#[cfg(all(windows, feature = "experimental-windows-processes"))]
async fn validate_version(candidate: &Path, version: &str, _bytes: &[u8]) -> Result<()> {
    let candidate = candidate.to_owned();
    let version = version.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::processes::check_update_program(
            &candidate,
            &["--version"],
            &version,
            false,
            Duration::from_secs(15),
        )
    })
    .await
    .map_err(|error| Error::message(error.to_string()))??;
    Ok(())
}

#[cfg(not(all(windows, feature = "experimental-windows-processes")))]
async fn validate_version(candidate: &Path, version: &str, bytes: &[u8]) -> Result<()> {
    let output = run_candidate(candidate, "--version", bytes, 1024).await?;
    if std::str::from_utf8(&output).map(str::trim) != Ok(version) {
        return Err(Error::message(
            "Update executable version mismatch or self-check failed",
        ));
    }
    Ok(())
}

async fn run_candidate(
    candidate: &Path,
    argument: &str,
    bytes: &[u8],
    limit: u64,
) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::new(candidate);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    if argument == "--extract" {
        command.env_clear();
        #[cfg(windows)]
        {
            for key in ["SystemRoot", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
    }
    command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // A concurrent fork can briefly retain the staging writer until exec.
    // Retry only an unstarted process, after checking the staged bytes again.
    let mut delays = [10, 30, 80].into_iter();
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                let Some(ms) = delays.next() else {
                    return Err(error.into());
                };
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let file = fs::File::open(candidate)?;
                let mut staged = std::io::Read::take(file, bytes.len() as u64 + 1);
                let mut hash = Sha256::new();
                std::io::copy(&mut staged, &mut hash)?;
                if hash.finalize() != Sha256::digest(bytes) {
                    return Err(Error::message("Update executable checksum mismatch"));
                }
            }
            Err(error) => return Err(error.into()),
        }
    };
    let mut stdout = child.stdout.take().expect("piped stdout").take(limit + 1);
    let check = async {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await?;
        if output.len() as u64 > limit {
            return Err(Error::message("Update executable output is too large"));
        }
        if !child.wait().await?.success() {
            return Err(Error::message(
                "Agent package extraction or self-check failed",
            ));
        }
        Ok(output)
    };
    match tokio::time::timeout(Duration::from_secs(15), check).await {
        Ok(Ok(output)) => Ok(output),
        failed => {
            let _ = child.kill().await;
            failed.unwrap_or_else(|_| Err(Error::message("Update executable timed out")))
        }
    }
}

#[cfg(all(windows, feature = "experimental-windows-private-storage"))]
mod backups;
fn replace(candidate: &Path, target: &Path, _update: Option<&PreparedUpdate>) -> Result<()> {
    // Never replace a directory or follow a newly substituted symlink.
    if !fs::symlink_metadata(target)?.file_type().is_file() {
        return Err(Error::message(
            "The installed executable is not a regular file",
        ));
    }
    #[cfg(unix)]
    replace_unix(candidate, target, crate::storage::sync_directory)?;
    #[cfg(windows)]
    replace_windows(candidate, target, _update)?;
    #[cfg(not(any(unix, windows)))]
    return Err(Error::message("Executable replacement is unsupported"));
    Ok(())
}

#[cfg(unix)]
fn replace_unix(
    candidate: &Path,
    target: &Path,
    mut sync_directory: impl FnMut(&fs::File) -> std::io::Result<()>,
) -> Result<()> {
    fs::set_permissions(candidate, fs::metadata(target)?.permissions())?;
    fs::File::open(candidate)?.sync_all()?;
    let directory = fs::File::open(target.parent().unwrap())?;
    // Keep the original reachable until the replacement directory entry is
    // durable. Neither publication nor restoration ever removes target first.
    let backup = target.with_file_name(format!(
        ".rdh-previous-{}",
        crate::random::hex_token::<16>()?
    ));
    fs::hard_link(target, &backup)?;
    if let Err(error) = sync_directory(&directory).and_then(|()| fs::rename(candidate, target)) {
        let _ = fs::remove_file(&backup);
        return Err(error.into());
    }
    if let Err(error) = sync_directory(&directory) {
        if let Err(restore) = fs::rename(&backup, target) {
            return Err(Error::message(format!(
                "Update durability check failed ({error}); restoration failed ({restore}). Original executable is preserved at {}",
                backup.display()
            )));
        }
        let durability = sync_directory(&directory);
        return Err(Error::message(format!(
            "Update durability check failed ({error}); original executable restored (directory sync: {durability:?})"
        )));
    }
    if let Err(error) = fs::remove_file(&backup) {
        eprintln!(
            "Updated executable is durable; temporary file {} could not be removed: {error}",
            backup.display()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn windows_path(path: &Path) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    if name.len() > 32767 || name.contains(&0) {
        return Err(Error::message("Invalid executable replacement path"));
    }
    name.push(0);
    Ok(name)
}

#[cfg(windows)]
fn restore_windows_backup(backup: &Path, target: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let source = windows_path(backup)?;
    let destination = windows_path(target)?;
    // SAFETY: both path buffers are terminated and live for the call. Omitting
    // REPLACE_EXISTING protects a new file that appeared at the original name.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(windows)]
fn replace_windows(
    candidate: &Path,
    target: &Path,
    _update: Option<&PreparedUpdate>,
) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, Storage::FileSystem::ReplaceFileW,
    };
    // An image section prevents deleting the running executable. Ask Windows
    // to retain the old file under a backup name while publishing the candidate.
    // A newly created directory reserves the backup name without overwriting
    // an existing file. All three paths remain on the same volume.
    let directory = target.with_file_name(format!(
        ".rdh-previous-{}",
        crate::random::hex_token::<16>()?
    ));
    let backup = directory.join(target.file_name().unwrap());
    let target_name = windows_path(target)?;
    let candidate_name = windows_path(candidate)?;
    let backup_name = windows_path(&backup)?;
    fs::create_dir(&directory)?;
    // SAFETY: the terminated path buffers remain alive throughout the call;
    // optional reserved arguments are null. Flags=0 preserves original ACLs.
    let replaced = unsafe {
        ReplaceFileW(
            target_name.as_ptr(),
            candidate_name.as_ptr(),
            backup_name.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced == 0 {
        let error = std::io::Error::last_os_error();
        let message = if error.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 as i32) {
            // The documented partial outcome leaves the original at backup.
            match restore_windows_backup(&backup, target) {
                Ok(()) => format!("Update failed ({error}); original executable restored"),
                Err(restore) => format!(
                    "Update failed ({error}); restoration failed ({restore}). Original executable is preserved at {}",
                    backup.display()
                ),
            }
        } else {
            format!("Executable replacement failed; the installed executable is unchanged: {error}")
        };
        let _ = fs::remove_dir(&directory);
        return Err(Error::message(message));
    }
    if let Err(error) = fs::remove_file(&backup) {
        #[cfg(feature = "experimental-windows-private-storage")]
        if let Some(update) = _update {
            match backups::record(update, &directory) {
                Ok(()) => {
                    eprintln!(
                        "Previous executable is in use. Cleanup will be retried on the next update."
                    );
                    return Ok(());
                }
                Err(e) => eprintln!("Could not schedule backup cleanup: {e}"),
            }
        }
        eprintln!(
            "Updated executable installed; previous executable is retained at {} and may be removed after this command exits: {error}",
            backup.display()
        );
    }
    let _ = fs::remove_dir(&directory);
    Ok(())
}

// Preparing a replacement must leave both the running image and the installed
// entry point intact. Dropping a prepared update removes only the candidate.
pub(crate) struct PreparedUpdate {
    candidate: Candidate,
    target: PathBuf,
    config: PathBuf,
    original: String,
    _lock: crate::profile_lock::ProfileLocks,
    pub(crate) version: String,
    pub(crate) digest: String,
}

pub(crate) fn digest(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verify_target(config: &Path, target: &Path, original: &str) -> Result<()> {
    let required = if cfg!(windows) {
        concat!(env!("RDH_COMMAND"), ".exe")
    } else {
        crate::COMMAND
    };
    if crate::installation::npm_managed_at(target) {
        return Err(Error::message(
            "This Agent is managed by npm. Run npm install -g @easelian/remote-device-agent to upgrade.",
        ));
    }
    if target.file_name() != Some(std::ffi::OsStr::new(required)) {
        return Err(Error::message(format!(
            "Install the executable as {required} before updating"
        )));
    }
    if target.canonicalize()? != target || digest(target)? != original {
        return Err(Error::message(
            "Agent installation changed. Restart before updating.",
        ));
    }
    if let Some(binding) = crate::startup::diagnostic_binding(config)?
        && crate::startup::diagnostic_executable(config, &binding)?.canonicalize()? != target
    {
        return Err(Error::message(
            "Automatic startup uses another installation. Check doctor before updating.",
        ));
    }
    if crate::binding::pending_unbind(config)? {
        return Err(Error::message("Cannot update while unbind is pending"));
    }
    Ok(())
}

impl PreparedUpdate {
    // Run a private copy. The verified staging file remains beside the real
    // executable, even when the profile is on another filesystem.
    pub(crate) fn worker_image(&self, root: &Path) -> Result<PathBuf> {
        let image = root.join(format!(
            "rdh-{}-{}{}",
            self.version,
            crate::random::hex_token::<8>()?,
            std::env::consts::EXE_SUFFIX
        ));
        publish_worker(&image, &fs::read(&self.candidate.0)?, &self.digest)?;
        Ok(image)
    }

    pub(crate) fn commit(&self, check: impl FnOnce() -> Result<()>) -> Result<()> {
        let _intent =
            crate::binding::acquire(&[crate::binding::sidecar(&self.config, ".unbind-command")])?;
        verify_target(&self.config, &self.target, &self.original)?;
        if digest(&self.candidate.0)? != self.digest {
            return Err(Error::message("Staged Agent changed before installation"));
        }
        check()?;
        replace(&self.candidate.0, &self.target, Some(self))
    }
}

pub(crate) async fn prepare(
    config: &Path,
    target: &Path,
    original: &str,
    current: &str,
    progress: Option<&crate::online_update::Progress<'_>>,
    hint: Option<RouteHint>,
) -> Result<Option<PreparedUpdate>> {
    let lock = crate::binding::acquire(&[target.to_owned()])?;
    verify_target(config, target, original)?;
    #[cfg(all(windows, feature = "experimental-windows-private-storage"))]
    if let Err(e) = backups::cleanup(config, target) {
        eprintln!("Cannot clean previous executables: {e}");
    }
    eprintln!("Checking GitHub for updates (current {current})...");
    let platform = platform()?;
    let network = routes::network(hint)?;
    let github = ReleaseSource {
        progress,
        index: RELEASE_API,
        base: RELEASE_BASE,
    };
    let mirror_base = format!(
        "{}/agent/release",
        crate::deployment_defaults::PUBLIC_URL.trim_end_matches('/')
    );
    let mirror_index = format!("{mirror_base}/latest.json");
    let mirror = ReleaseSource {
        progress,
        index: &mirror_index,
        base: &mirror_base,
    };
    let (version, use_mirror) = select_release(&network, &github, &mirror).await?;
    if compare_versions(&version, current)? != std::cmp::Ordering::Greater {
        return Ok(None);
    }
    let name = format!(
        "rdh-{version}-{platform}{}",
        if cfg!(windows) { ".exe" } else { "" }
    );
    let (bytes, assets) =
        download_release(&network, &github, &mirror, &version, &name, use_mirror).await?;
    if let Some(p) = progress {
        p.report(
            "verification",
            if use_mirror { "mirror" } else { "release" },
            &version,
            None,
        );
    }
    eprintln!("Verifying SHA-256 and Agent version {version}...");
    let bytes = assets.unpack(target, bytes).await?;
    let expected = assets.raw;
    let candidate = stage(target, &bytes, &expected)?;
    validate_version(&candidate.0, &version, &bytes).await?;
    Ok(Some(PreparedUpdate {
        candidate,
        target: target.to_owned(),
        version,
        digest: expected,
        config: config.to_owned(),
        original: original.to_owned(),
        _lock: lock,
    }))
}

/// Install a verified release when invoked by the stopped-Agent CLI.
pub async fn run() -> Result<()> {
    let config = crate::binding::prepare_options(false)?.config;
    let target = std::env::current_exe()?.canonicalize()?;
    let original = digest(&target)?;
    let (selected, floor) =
        crate::online_update::selected(&crate::binding::sidecar(&config, ".updates"))?;
    let Some(update) = prepare(
        &config,
        &target,
        &original,
        env!("CARGO_PKG_VERSION"),
        None,
        None,
    )
    .await?
    else {
        if selected != target {
            return Err(Error::message(
                "A newer worker is selected. The release source cannot update this installation yet.",
            ));
        }
        println!(
            "Already running {}; no update needed.",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    };
    if selected != target
        && (compare_versions(&update.version, &floor)?.is_lt()
            || (update.version == floor && digest(&selected)? != update.digest))
    {
        return Err(Error::message(
            "The release is older than or differs from the selected Agent",
        ));
    }
    eprintln!("Installing Agent {}...", update.version);
    update.commit(|| Ok(()))?;
    println!(
        "Updated to {}. Run {} to start the Agent.",
        update.version,
        update.target.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_selection_requires_one_raw_and_one_matching_package_digest() {
        for (name, packed) in [
            ("linux", "linux.sfx"),
            ("darwin", "darwin.sfx"),
            ("win.exe", "win.sfx.exe"),
        ] {
            let raw = format!("{}  {name}\r\n", "a".repeat(64));
            let record = format!("{}  {packed}\n", "b".repeat(64));
            let legacy = Assets::parse(raw.as_bytes(), name).unwrap();
            assert_eq!(legacy.download(name), (name, MAX_BINARY_BYTES as usize));
            let manifest = format!("{record}{raw}");
            let selected = Assets::parse(manifest.as_bytes(), name).unwrap();
            assert_eq!(selected.download(name), (packed, 5_000_000));
            assert_ne!(selected, legacy);
            for bad in [
                record.clone(),
                format!("{manifest}{record}"),
                format!("{manifest}{raw}"),
                format!("{raw}bad  {packed}\n"),
            ] {
                assert!(Assets::parse(bad.as_bytes(), name).is_err());
            }
        }
    }

    #[tokio::test]
    async fn mirror_cannot_remove_or_change_an_advertised_package() {
        let raw = format!("{}  agent.exe\n", "a".repeat(64));
        let sums = format!("{raw}{}  agent.sfx.exe\n", "b".repeat(64));
        for mirror_sums in [
            raw.clone(),
            format!("{raw}{}  agent.sfx.exe\n", "c".repeat(64)),
        ] {
            let (url, server) = update_fixture(vec![
                ("/github/v1.0.0/SHA256SUMS", 200, sums.as_bytes().to_vec()),
                ("/github/v1.0.0/agent.sfx.exe", 504, Vec::new()),
                ("/mirror/v1.0.0/SHA256SUMS", 200, mirror_sums.into_bytes()),
            ])
            .await;
            let github = ReleaseSource {
                progress: None,
                index: "",
                base: &format!("{url}/github"),
            };
            let mirror = ReleaseSource {
                progress: None,
                index: "",
                base: &format!("{url}/mirror"),
            };
            let network = Network::new(None, None, "", None).unwrap();
            let error = download_release(&network, &github, &mirror, "1.0.0", "agent.exe", false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("checksum differs from GitHub"));
            server.await.unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn install_guard_rejects_intervening_changes_and_failed_activation() {
        let root = std::env::temp_dir().join(format!(
            "rdh-install-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        crate::storage::create_private_dir(&root).unwrap();
        let target = root.join(crate::COMMAND);
        let config = root.join("device.json");
        fs::write(&target, b"old").unwrap();
        let expected = format!("{:x}", Sha256::digest(b"next"));
        let update = PreparedUpdate {
            candidate: stage(&target, b"next", &expected).unwrap(),
            target: target.clone(),
            config: config.clone(),
            version: "1.0.1".into(),
            original: digest(&target).unwrap(),
            digest: expected,
            _lock: crate::binding::acquire(std::slice::from_ref(&target)).unwrap(),
        };
        assert!(crate::binding::acquire(std::slice::from_ref(&target)).is_err());
        assert!(
            update
                .commit(|| Err(Error::message("candidate unavailable")))
                .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), b"old");
        fs::write(&target, b"external").unwrap();
        assert!(update.commit(|| Ok(())).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"external");
        fs::write(&target, b"old").unwrap();
        fs::write(&update.candidate.0, b"changed").unwrap();
        assert!(update.commit(|| Ok(())).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        fs::write(&update.candidate.0, b"next").unwrap();
        update.commit(|| Ok(())).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"next");
        drop(update);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn progress_handles_unknown_and_known_download_sizes() {
        let second = Duration::from_secs(1);
        assert!(progress_line(0, 0, second).contains("Waiting for data"));
        assert_eq!(
            progress_line(1048576, 0, second),
            "1.00 MiB  1.00 MiB/s  1.0s"
        );
        assert!(progress_line(1048576, 2097152, second).contains("50%  1.00/2.00 MiB"));
        assert!(progress_line(1, 1, Duration::ZERO).contains("100%"));
    }

    #[test]
    fn release_and_checksum_validation() {
        assert_eq!(
            release_version(br#"[{"tag_name":"v1.2.3-rc.1","draft":false}]"#).unwrap(),
            "1.2.3-rc.1"
        );
        for value in [
            br#"[]"#.as_slice(),
            br#"[{"tag_name":"v1.2.3","draft":true}]"#,
            br#"[{"tag_name":"v../bad","draft":false}]"#,
        ] {
            assert!(release_version(value).is_err());
        }
        let record = format!("{}  rdh-agent\n", "a".repeat(64));
        assert!(Assets::parse(record.as_bytes(), "other").is_err());
        assert!(Assets::parse(format!("{record}{record}").as_bytes(), "rdh-agent").is_err());
        assert_eq!(
            Assets::parse(record.as_bytes(), "rdh-agent").unwrap().raw,
            "a".repeat(64)
        );
    }

    async fn update_fixture(
        responses: Vec<(&'static str, u16, Vec<u8>)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for (path, status, body) in responses {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(peer.read_u8().await.unwrap());
                }
                assert!(request.starts_with(format!("GET {path} ").as_bytes()));
                let headers = format!(
                    "HTTP/1.1 {status} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                peer.write_all(headers.as_bytes()).await.unwrap();
                peer.write_all(&body).await.unwrap();
            }
        });
        (endpoint, task)
    }

    #[tokio::test]
    async fn download_progress_preserves_partial_chunks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/agent", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for n in 0..4 {
                if n > 0 {
                    tokio::time::sleep(Duration::from_millis(375)).await;
                }
                stream.write_all(&vec![n; 262144]).await.unwrap();
            }
        });
        let network = Network::new(None, None, "", None).unwrap();
        let data = download_progress(&network, &url, 1048576, Duration::from_secs(6), None, true)
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(data.len(), 1048576);
        for (n, chunk) in data.chunks_exact(262144).enumerate() {
            assert!(chunk.iter().all(|&byte| byte == n as u8));
        }
    }

    #[tokio::test]
    async fn update_mirror_recovers_discovery_and_pins_the_selected_version() {
        let name = "rdh-0.9.0-rc.11-linux-x64-gnu";
        let binary = b"fixture update";
        let digest = format!("{:x}", Sha256::digest(binary));
        let file = "/mirror/v0.9.0-rc.11/rdh-0.9.0-rc.11-linux-x64-gnu";
        let (url, server) = update_fixture(vec![
            ("/github/index", 503, Vec::new()),
            (
                "/mirror/latest.json",
                200,
                br#"{"tag":"v0.9.0-rc.11","version":"0.9.0-rc.11"}"#.to_vec(),
            ),
            (
                "/mirror/v0.9.0-rc.11/SHA256SUMS",
                200,
                format!("{digest}  {name}\n").into_bytes(),
            ),
            (file, 200, binary.to_vec()),
        ])
        .await;
        let github = ReleaseSource {
            progress: None,
            index: &format!("{url}/github/index"),
            base: &format!("{url}/github"),
        };
        let mirror = ReleaseSource {
            progress: None,
            index: &format!("{url}/mirror/latest.json"),
            base: &format!("{url}/mirror"),
        };
        let network = Network::new(None, None, "", None).unwrap();
        let (version, use_mirror) = select_release(&network, &github, &mirror).await.unwrap();
        assert_eq!(version, "0.9.0-rc.11");
        assert!(use_mirror);
        let (data, hash) = download_release(&network, &github, &mirror, &version, name, use_mirror)
            .await
            .unwrap();
        assert_eq!(data, binary);
        assert_eq!(hash.raw, digest);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn update_mirror_requires_the_github_checksum_after_a_binary_failure() {
        let name = "rdh-0.9.0-rc.11-linux-x64-gnu";
        let binary = b"fixture update";
        let digest = format!("{:x}", Sha256::digest(binary));
        for matching in [true, false] {
            let mirror_digest = if matching {
                digest.clone()
            } else {
                "0".repeat(64)
            };
            let mut responses = vec![
                (
                    "/github/v0.9.0-rc.11/SHA256SUMS",
                    200,
                    format!("{digest}  {name}\n").into_bytes(),
                ),
                (
                    "/github/v0.9.0-rc.11/rdh-0.9.0-rc.11-linux-x64-gnu",
                    504,
                    Vec::new(),
                ),
                (
                    "/mirror/v0.9.0-rc.11/SHA256SUMS",
                    200,
                    format!("{mirror_digest}  {name}\n").into_bytes(),
                ),
            ];
            if matching {
                responses.push((
                    "/mirror/v0.9.0-rc.11/rdh-0.9.0-rc.11-linux-x64-gnu",
                    200,
                    binary.to_vec(),
                ));
            }
            let (url, server) = update_fixture(responses).await;
            let github = ReleaseSource {
                progress: None,
                index: "",
                base: &format!("{url}/github"),
            };
            let mirror = ReleaseSource {
                progress: None,
                index: "",
                base: &format!("{url}/mirror"),
            };
            let network = Network::new(None, None, "", None).unwrap();
            let result =
                download_release(&network, &github, &mirror, "0.9.0-rc.11", name, false).await;
            if matching {
                assert_eq!(
                    result.unwrap(),
                    (
                        binary.to_vec(),
                        Assets {
                            raw: digest.clone(),
                            package: None
                        }
                    )
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("checksum differs from GitHub")
                );
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_validation_preserves_installed_executable() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-update-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent");
        fs::write(&target, b"original").unwrap();
        assert!(stage(&target, b"candidate", &"0".repeat(64)).is_err());
        let bytes = b"not an executable";
        let candidate = stage(&target, bytes, &format!("{:x}", Sha256::digest(bytes))).unwrap();
        assert!(
            validate_version(&candidate.0, "1.2.3", bytes)
                .await
                .is_err()
        );
        drop(candidate);
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(replace(&dir.join("missing"), &target, None).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacement_installs_validated_candidate() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-replace-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent");
        fs::write(&target, b"original").unwrap();
        let bytes = b"replacement";
        let candidate = stage(&target, bytes, &format!("{:x}", Sha256::digest(bytes))).unwrap();
        replace(&candidate.0, &target, None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        drop(candidate);
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn self_check_waits_for_a_transient_writer() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-update-busy-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let bytes = b"#!/bin/sh\necho 1.2.3\n";
        let candidate = stage(
            &dir.join("rdh-agent"),
            bytes,
            &format!("{:x}", Sha256::digest(bytes)),
        )
        .unwrap();
        for change in [false, true] {
            let mut writer = fs::OpenOptions::new()
                .write(true)
                .open(&candidate.0)
                .unwrap();
            let release = async move {
                if change {
                    // Same version output, different file content.
                    writer
                        .write_all(b"#!/bin/sh\necho 1.2.3 #changed\n")
                        .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
                drop(writer);
            };
            let (result, ()) =
                tokio::join!(biased; validate_version(&candidate.0, "1.2.3", bytes), release);
            if change {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("checksum mismatch")
                );
            } else {
                result.unwrap();
            }
        }
        drop(candidate);
        fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_mismatch_leaves_binding_and_executable_unchanged() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-version-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent");
        fs::write(&target, b"original").unwrap();
        fs::write(dir.join("binding.json"), b"preserve binding").unwrap();
        let bytes = b"#!/bin/sh\nprintf '1.2.3\\n'\n";
        let candidate = stage(&target, bytes, &format!("{:x}", Sha256::digest(bytes))).unwrap();
        assert!(
            validate_version(&candidate.0, "1.2.4", bytes)
                .await
                .is_err()
        );
        validate_version(&candidate.0, "1.2.3", bytes)
            .await
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(
            fs::read(dir.join("binding.json")).unwrap(),
            b"preserve binding"
        );
        drop(candidate);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_directory_sync_restores_original_without_touching_settings() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-sync-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent");
        fs::write(&target, b"original").unwrap();
        fs::write(dir.join("binding.json"), b"binding").unwrap();
        fs::write(dir.join("startup"), b"startup").unwrap();
        let bytes = b"replacement";
        let candidate = stage(&target, bytes, &format!("{:x}", Sha256::digest(bytes))).unwrap();
        let mut calls = 0;
        let result = replace_unix(&candidate.0, &target, |directory| {
            calls += 1;
            if calls == 2 {
                Err(std::io::Error::other("injected directory sync failure"))
            } else {
                crate::storage::sync_directory(directory)
            }
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("original executable restored")
        );
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(dir.join("binding.json")).unwrap(), b"binding");
        assert_eq!(fs::read(dir.join("startup")).unwrap(), b"startup");
        drop(candidate);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(all(windows, feature = "experimental-windows-private-storage"))]
    #[test]
    fn published_worker_has_private_permissions_and_runs() {
        let root = std::env::temp_dir().join(format!(
            "rdh-worker-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        crate::storage::create_private_dir(&root).unwrap();
        let image = root.join("worker.exe");
        let bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
        let expected = format!("{:x}", Sha256::digest(&bytes));
        publish_worker(&image, &bytes, &expected).unwrap();
        crate::storage::private_metadata(&image, false).unwrap();
        assert_eq!(digest(&image).unwrap(), expected);
        assert!(
            std::process::Command::new(&image)
                .arg("--list")
                .output()
                .unwrap()
                .status
                .success()
        );
        clean_windows_fixture(&root);
    }

    #[cfg(windows)]
    #[test]
    fn denied_windows_replacement_preserves_original_and_settings() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let dir = std::env::temp_dir().join(format!(
            "rdh-denied-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent.exe");
        fs::write(&target, b"original").unwrap();
        fs::write(dir.join("binding.json"), b"binding").unwrap();
        fs::write(dir.join("startup"), b"startup").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&target)
            .unwrap();
        let bytes = b"replacement";
        let candidate = stage(&target, bytes, &format!("{:x}", Sha256::digest(bytes))).unwrap();
        assert!(replace(&candidate.0, &target, None).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(dir.join("binding.json")).unwrap(), b"binding");
        assert_eq!(fs::read(dir.join("startup")).unwrap(), b"startup");
        drop(held);
        drop(candidate);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_restoration_preserves_a_new_target_and_keeps_the_original_recoverable() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-restore-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("rdh-agent.exe");
        let backup = dir.join("previous.exe");
        fs::write(&backup, b"original").unwrap();
        fs::write(&target, b"other creator").unwrap();
        assert!(restore_windows_backup(&backup, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"other creator");
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        fs::remove_file(&target).unwrap();
        restore_windows_backup(&backup, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(!backup.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replaces_running_windows_image_in_disposable_copy() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-running-test-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&dir).unwrap();
        let copy = dir.join("rdh-test.exe");
        fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        let filter = format!(
            "{}::running_image_replacement_child",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(&copy)
            .args(["--exact", &filter, "--ignored"])
            .env("RDH_TEST_REPLACE_COPY", &copy)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(dir.join("replacement-confirmed").exists());
        assert!(copy.is_file());
        assert!(
            std::process::Command::new(&copy)
                .arg("--list")
                .output()
                .unwrap()
                .status
                .success()
        );
        clean_windows_fixture(&dir);
    }

    #[cfg(windows)]
    fn clean_windows_fixture(dir: &Path) {
        // Windows can briefly deny deletion even after a copy exits.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut delay = Duration::from_millis(50);
        for attempt in 1.. {
            match fs::remove_dir_all(dir) {
                Ok(()) => break,
                Err(error)
                    if matches!(error.raw_os_error(), Some(5 | 32 | 145))
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(
                        delay.min(deadline.saturating_duration_since(std::time::Instant::now())),
                    );
                    delay = (delay * 2).min(Duration::from_millis(500));
                }
                Err(error) => panic!(
                    "Cannot clean {} after {attempt} attempts: {error}",
                    dir.display()
                ),
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "helper invoked only against an isolated copied test executable"]
    fn running_image_replacement_child() {
        let Some(copy) = std::env::var_os("RDH_TEST_REPLACE_COPY") else {
            return;
        };
        let target = PathBuf::from(copy).canonicalize().unwrap();
        assert_eq!(
            target,
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
        let mut bytes = fs::read(&target).unwrap();
        // A PE overlay keeps the fixture executable valid while distinguishing
        // the replacement from the image that is currently running.
        bytes.extend_from_slice(b"\nrdh-updated-image-fixture\n");
        let candidate = stage(&target, &bytes, &format!("{:x}", Sha256::digest(&bytes))).unwrap();
        replace(&candidate.0, &target, None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        fs::write(
            target.parent().unwrap().join("replacement-confirmed"),
            b"ok",
        )
        .unwrap();
    }
}
