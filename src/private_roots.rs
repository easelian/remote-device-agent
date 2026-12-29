//! Reject overlapping shares before constructing the file/search service. Check
//! directory identities, not user-visible path prefixes (case, junctions, etc.).
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::config::{config_base, home_directory, state_base};
use crate::error::{Error, Result};

// No file contents, directory listings or tokens are needed for admission.
#[cfg(unix)]
fn directory_id(path: &Path) -> io::Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.metadata()?;
    Ok((metadata.dev(), metadata.ino().into()))
}

#[cfg(all(windows, feature = "experimental-windows-files"))]
use crate::files::directory_id;

#[cfg(not(any(unix, all(windows, feature = "experimental-windows-files"))))]
fn directory_id(_: &Path) -> io::Result<(u64, u128)> {
    Err(io::Error::other(
        "Cannot verify private directory identities on this platform",
    ))
}

#[derive(Default)]
struct Boundaries {
    // A root may not contain a state location, even before that location is
    // created. Existing *trees* additionally exclude roots beneath them.
    containers: HashSet<(u64, u128)>,
    trees: HashSet<(u64, u128)>,
}

impl Boundaries {
    fn reserve(&mut self, path: &Path, tree: bool) -> io::Result<()> {
        if path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::Error::other("Use a private state path without '..'"));
        }
        let absolute = std::path::absolute(path)?;
        for ancestor in absolute.ancestors() {
            match ancestor.canonicalize() {
                Ok(resolved) => {
                    if tree && ancestor == absolute {
                        self.trees.insert(directory_id(&resolved)?);
                    }
                    for parent in resolved.ancestors() {
                        self.containers.insert(directory_id(parent)?);
                    }
                    return Ok(());
                }
                // Only skip genuinely missing components. A dangling symlink
                // is not evidence that this state will live below its parent.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match ancestor.symlink_metadata() {
                        Err(missing) if missing.kind() == io::ErrorKind::NotFound => (),
                        _ => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("Cannot resolve Agent private state"))
    }

    fn overlaps(&self, root: &Path) -> io::Result<bool> {
        let resolved = root.canonicalize()?;
        if self.containers.contains(&directory_id(&resolved)?) {
            return Ok(true);
        }
        for ancestor in resolved.ancestors() {
            // POSIX lock recovery can temporarily quarantine a lock directory
            // under a random name. Only reserve its exact generated suffix,
            // not project names that happen to include '.rdh-lock'.
            #[cfg(unix)]
            if ancestor
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.to_ascii_lowercase()
                        .rsplit_once(".rdh-lock.stale-")
                        .is_some_and(|(_, nonce)| {
                            nonce.len() == 32 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                })
            {
                return Ok(true);
            }
            if self.trees.contains(&directory_id(ancestor)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn private_trees() -> Result<Vec<PathBuf>> {
    let home = home_directory()?;
    // Protect earlier installations as well when XDG directories are overridden.
    let mut bases = vec![
        config_base()?,
        state_base()?,
        home.join(".config"),
        home.join(".local/state"),
    ];
    #[cfg(windows)]
    {
        bases.push(home.join("AppData/Local"));
        for key in ["LOCALAPPDATA", "APPDATA"] {
            if let Some(path) = std::env::var_os(key).filter(|path| !path.is_empty()) {
                bases.push(path.into());
            }
        }
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|path| !path.is_empty()) {
            bases.push(Path::new(&profile).join(".config"));
        }
    }
    bases.sort();
    bases.dedup();
    let mut trees = Vec::new();
    for base in bases {
        for name in ["remote-device-hub", "remote-device-host"] {
            trees.push(base.join(name));
        }
    }
    #[cfg(unix)]
    trees.push(PathBuf::from("/etc/remote-device-hub"));
    #[cfg(windows)]
    trees.push(
        std::env::var_os("ProgramData")
            .filter(|path| !path.is_empty())
            .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
            .join("RemoteDeviceHubStartupGrants"),
    );
    Ok(trees)
}

/// Personal file access excludes private system/application folders. Project
/// bindings retain their existing policy, including the overlap rejection.
pub(crate) fn personal_entry(name: &str) -> bool {
    let key = name.to_ascii_lowercase();
    !(key.starts_with('.')
        || key.starts_with("ntuser.")
        || matches!(
            key.as_str(),
            "appdata" | "library" | "remote-device-hub" | "remote-device-host"
        )
        || (cfg!(windows) && name.contains('~')))
}

fn protected_home(home: &Path, config: Option<&Path>) -> Result<()> {
    let canonical = home.canonicalize()?;
    if canonical.parent().is_none() || canonical != home_directory()?.canonicalize()? {
        return Err(Error::message(
            "Personal access requires the current user profile",
        ));
    }
    // A relocated state directory must still be outside the visible tree.
    let mut paths = private_trees()?;
    if let Some(parent) = config.and_then(Path::parent) {
        paths.push(parent.to_owned());
    }
    for path in paths {
        let reject =
            || Error::message("Private Agent state overlaps personal files. Use --work-dir PATH.");
        if path
            .components()
            .any(|p| p == std::path::Component::ParentDir)
        {
            return Err(reject());
        }
        let mut prefix = path.as_path();
        let resolved = loop {
            match prefix.canonicalize() {
                Ok(p) => break p.join(path.strip_prefix(prefix).map_err(|_| reject())?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    prefix = prefix.parent().ok_or_else(reject)?
                }
                Err(e) => return Err(e.into()),
            }
        };
        for candidate in [&path, &resolved] {
            for base in [home, &canonical] {
                if base.starts_with(candidate) {
                    return Err(reject());
                }
                if let Ok(relative) = candidate.strip_prefix(base)
                    && let Some(part) = relative.iter().next()
                    && personal_entry(part.to_str().ok_or_else(reject)?)
                {
                    return Err(reject());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check(roots: &BTreeMap<String, String>, config: Option<&Path>) -> Result<()> {
    if let Some(root) = roots.get("rdh_personal") {
        if roots.len() != 1 {
            return Err(Error::message(
                "Personal and project roots cannot be combined",
            ));
        }
        return protected_home(Path::new(root), config);
    }
    let unresolved = |e: io::Error| {
        Error::message(format!(
            "Cannot verify shared roots against Agent private state ({e}); check local directory paths and permissions"
        ))
    };
    let mut boundaries = Boundaries::default();
    for tree in private_trees()? {
        boundaries.reserve(&tree, true).map_err(unresolved)?;
    }
    if let Some(path) = config {
        let parent = path
            .parent()
            .ok_or_else(|| Error::message("Invalid Agent configuration path"))?;
        // The config, policy, token-bearing pairing state and atomic-write
        // temporaries are siblings. Never share this directory or an ancestor,
        // but a separate project directory *below* it is fine.
        boundaries.reserve(parent, false).map_err(unresolved)?;
        boundaries
            .reserve(&parent.join(".rdh-browser"), true)
            .map_err(unresolved)?;
        for suffix in [
            ".rdh-lock",
            ".startup.json.rdh-lock",
            ".unbind-command.rdh-lock",
        ] {
            let lock = crate::binding::sidecar(path, suffix);
            boundaries.reserve(&lock, true).map_err(unresolved)?;
            boundaries
                .reserve(&crate::binding::sidecar(&lock, ".reclaiming"), true)
                .map_err(unresolved)?;
        }
    }
    for (name, root) in roots {
        if boundaries.overlaps(Path::new(root)).map_err(unresolved)? {
            return Err(Error::message(format!(
                "Shared root '{name}' overlaps Agent private configuration or state. Choose a separate project directory, not the entire home or profile directory. For an existing binding, run {command} unbind and then {command} --work-dir PATH to choose a new directory.",
                command = crate::COMMAND
            )));
        }
    }
    Ok(())
}
