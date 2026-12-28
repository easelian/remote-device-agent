use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::MAX_PRIVATE_FILE_BYTES;
use crate::error::{Error, Result};
use crate::random;

pub fn verify_metadata(metadata: &Metadata, directory: bool) -> Result<()> {
    let correct_kind = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    // SAFETY: getuid has no preconditions and cannot mutate Rust memory.
    let uid = unsafe { libc::getuid() };
    if !correct_kind || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(Error::message(
            "Private storage must be owned by the current user with no group/other access",
        ));
    }
    Ok(())
}

pub fn private_metadata(path: &Path, directory: bool) -> Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(Error::message("Private storage cannot be a symbolic link"));
    }
    verify_metadata(&metadata, directory)?;
    Ok(metadata)
}

pub fn ensure_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::message("A private storage parent directory is required"))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    Ok(())
}

pub fn create_private_dir(path: &Path) -> Result<Metadata> {
    DirBuilder::new().mode(0o700).create(path)?;
    private_metadata(path, true)
}

fn verify_stream_file(file: &File, path: &Path) -> Result<()> {
    let metadata = file.metadata()?;
    verify_metadata(&metadata, false)?;
    let current = private_metadata(path, false)?;
    if metadata.nlink() != 1
        || current.nlink() != 1
        || metadata.dev() != current.dev()
        || metadata.ino() != current.ino()
    {
        return Err(Error::message(
            "Private file must have one link and retain its identity while opened",
        ));
    }
    Ok(())
}

/// Exclusively create a private, write-only stream. The caller bounds its size.
pub fn create_private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    verify_stream_file(&file, path)?;
    Ok(file)
}

/// Open a checked stream without truncating it or imposing a content-size limit.
pub fn open_private_file(path: &Path, writable: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    verify_stream_file(&file, path)?;
    Ok(file)
}

fn open_reader(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

pub fn read_private(path: &Path) -> Result<Vec<u8>> {
    read_checked(path, 0, open_reader)
}

// The running Agent atomically publishes a new instance record on disconnect,
// including when this reader just requested unbind. Never read the old inode.
pub(crate) fn read_instance(path: &Path) -> Result<Vec<u8>> {
    read_checked(path, 2, open_reader)
}

fn read_checked(
    path: &Path,
    mut reopens: usize,
    mut open: impl FnMut(&Path) -> std::io::Result<File>,
) -> Result<Vec<u8>> {
    let (file, metadata) = loop {
        let file = open(path)?;
        let metadata = file.metadata()?;
        verify_metadata(&metadata, false)?;
        let path_metadata = private_metadata(path, false)?;
        if metadata.dev() == path_metadata.dev() && metadata.ino() == path_metadata.ino() {
            break (file, metadata);
        }
        if reopens == 0 {
            return Err(Error::message(
                "Private storage changed while it was opened",
            ));
        }
        reopens -= 1;
    };
    if metadata.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(Error::message(
            "Private storage file exceeds the size limit",
        ));
    }
    let mut contents = Vec::new();
    file.take(MAX_PRIVATE_FILE_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(Error::message(
            "Private storage file exceeds the size limit",
        ));
    }
    Ok(contents)
}

struct Temporary {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.is_file()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn write_private_new(path: &Path, data: &[u8]) -> Result<()> {
    if data.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(Error::message(
            "Private storage file exceeds the size limit",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::message("A private storage parent directory is required"))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::message("A private storage filename is required"))?;
    let mut temporary_name = name.to_os_string();
    temporary_name.push(format!(".{}.tmp", random::hex_token::<16>()?));
    let temporary_path = parent.join(temporary_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary_path)?;
    let metadata = file.metadata()?;
    verify_metadata(&metadata, false)?;
    let temporary = Temporary {
        path: temporary_path,
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    file.write_all(data)?;
    file.sync_all()?;
    let current = private_metadata(&temporary.path, false)?;
    if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Err(Error::message(
            "Private temporary file changed during creation",
        ));
    }
    // link() is atomic and fails if the destination exists; unlike rename(),
    // it cannot overwrite an existing pairing created by another Agent.
    fs::hard_link(&temporary.path, path)?;
    drop(file);
    drop(temporary);
    if let Err(error) = File::open(parent).and_then(|directory| super::sync_directory(&directory)) {
        return Err(Error::message(format!(
            "Configuration was written, but its directory could not be synchronized: {error}"
        )));
    }
    Ok(())
}

/// Replace a private sidecar under the caller's cross-process lock. The
/// temporary file is durable before rename; a new path is installed with
/// exclusive link semantics so an unexpected existing file is not lost.
pub fn write_private_replace(path: &Path, data: &[u8]) -> Result<()> {
    if data.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(Error::message(
            "Private storage file exceeds the size limit",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::message("A private storage parent directory is required"))?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::message("A private storage filename is required"))?;
    let existing = match private_metadata(path, false) {
        Ok(metadata) => Some(metadata),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut temporary_name = name.to_os_string();
    temporary_name.push(format!(".{}.tmp", random::hex_token::<16>()?));
    let temporary_path = parent.join(temporary_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary_path)?;
    let metadata = file.metadata()?;
    verify_metadata(&metadata, false)?;
    let temporary = Temporary {
        path: temporary_path,
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    file.write_all(data)?;
    file.sync_all()?;
    let current = private_metadata(&temporary.path, false)?;
    if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Err(Error::message(
            "Private temporary file changed during creation",
        ));
    }
    if let Some(existing) = existing {
        let current = private_metadata(path, false)?;
        if current.dev() != existing.dev() || current.ino() != existing.ino() {
            return Err(Error::message(
                "Private sidecar changed while being updated",
            ));
        }
        fs::rename(&temporary.path, path)?;
    } else {
        fs::hard_link(&temporary.path, path)?;
    }
    drop(file);
    drop(temporary);
    super::sync_directory(&File::open(parent)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn concurrent_instance_publication_reopens_only_checked_private_files() {
        let dir =
            std::env::temp_dir().join(format!("rdh-record-{}", random::hex_token::<12>().unwrap()));
        create_private_dir(&dir).unwrap();
        let record = dir.join("agent.instance.json");
        write_private_new(&record, b"ready").unwrap();

        let mut attempts = 0;
        let current = read_checked(&record, 2, |path| {
            let file = open_reader(path)?;
            attempts += 1;
            if attempts == 1 {
                write_private_replace(path, b"disconnected").unwrap();
            }
            Ok(file)
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(current, b"disconnected");

        for reopens in [0, 2] {
            let mut attempts = 0;
            let error = read_checked(&record, reopens, |path| {
                let file = open_reader(path)?;
                attempts += 1;
                write_private_replace(path, b"changing").unwrap();
                Ok(file)
            })
            .unwrap_err();
            assert!(error.to_string().contains("changed while it was opened"));
            assert_eq!(attempts, reopens + 1);
        }

        let mut attempts = 0;
        assert!(
            read_checked(&record, 2, |path| {
                let file = open_reader(path)?;
                attempts += 1;
                write_private_replace(path, b"invalid").unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
                Ok(file)
            })
            .is_err()
        );
        assert_eq!(attempts, 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
