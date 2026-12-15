//! Only a successful ReplaceFileW may enqueue an old executable.
//! Never enumerate the installation directory or delete recursively.
use super::*;
use crate::{binding, storage};
use serde::{Deserialize, Serialize};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ,
};

#[derive(Serialize, Deserialize)]
struct Backup {
    name: String,
    digest: String,
}

fn ledger(config: &Path, target: &Path) -> PathBuf {
    let key = Sha256::digest(target.as_os_str().as_encoded_bytes());
    binding::sidecar(config, &format!(".previous-{key:x}"))
}

fn entries(path: &Path) -> Result<Vec<Backup>> {
    let Some(bytes) = binding::read_optional(path)? else {
        return Ok(Vec::new());
    };
    let items: Vec<Backup> = serde_json::from_slice(&bytes)?;
    if items.len() > 16 {
        return Err(Error::message("Invalid backup count"));
    }
    Ok(items)
}

pub(super) fn record(update: &PreparedUpdate, directory: &Path) -> Result<()> {
    let path = ledger(&update.config, &update.target);
    let mut items = entries(&path)?;
    if items.len() == 16 {
        return Err(Error::message("Previous executable list full"));
    }
    items.push(Backup {
        name: directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        digest: update.original.clone(),
    });
    storage::write_private_replace(&path, &serde_json::to_vec(&items)?)
}

fn pinned(path: &Path, dir: bool) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .access_mode(DELETE | 0x80000000) // GENERIC_READ and DELETE
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.is_dir() != dir
        || (!dir && !meta.is_file())
    {
        return Err(Error::message("Unexpected backup object"));
    }
    Ok(file)
}

fn remove(target: &Path, item: &Backup) -> Result<()> {
    if !item
        .name
        .strip_prefix(".rdh-previous-")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(Error::message("Invalid backup name"));
    }
    let directory = target.with_file_name(&item.name);
    let dir = match pinned(&directory, true) {
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let path = directory.join(target.file_name().unwrap());
    match pinned(&path, false) {
        Ok(mut file) => {
            if file.metadata()?.len() > MAX_BINARY_BYTES {
                return Err(Error::message("Unexpected backup size"));
            }
            let mut hash = Sha256::new();
            std::io::copy(&mut file, &mut hash)?;
            if format!("{:x}", hash.finalize()) != item.digest {
                return Err(Error::message("Previous executable changed"));
            }
            storage::windows::delete_open_object(&file)?;
        }
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    storage::windows::delete_open_object(&dir)
}

// Caller holds the installation lock and has validated the installed image.
pub(super) fn cleanup(config: &Path, target: &Path) -> Result<()> {
    let path = ledger(config, target);
    let mut items = entries(&path)?;
    let count = items.len();
    items.retain(|entry| remove(target, entry).is_err());
    if count == items.len() {
        return Ok(());
    }
    if items.is_empty() {
        binding::remove_private(&path)
    } else {
        storage::write_private_replace(&path, &serde_json::to_vec(&items)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_is_scoped_and_preserves_modified_backups() {
        let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
        storage::create_private_dir(&root).unwrap();
        let config = root.join("binding");
        let target = root.join("rdh-agent.exe");
        fs::write(&target, b"new").unwrap();
        let dir = root.join(format!(".rdh-previous-{}", "a".repeat(32)));
        fs::create_dir(&dir).unwrap();
        let backup = dir.join("rdh-agent.exe");
        fs::write(&backup, b"old").unwrap();
        cleanup(&config, &target).unwrap();
        assert!(backup.exists());
        let item = Backup {
            name: dir.file_name().unwrap().to_str().unwrap().into(),
            digest: digest(&backup).unwrap(),
        };
        storage::write_private_new(
            &ledger(&config, &target),
            &serde_json::to_vec(&vec![item]).unwrap(),
        )
        .unwrap();
        fs::write(&backup, b"modified").unwrap();
        cleanup(&config, &target).unwrap();
        assert!(backup.exists());
        fs::write(&backup, b"old").unwrap();
        fs::write(dir.join("other"), b"keep").unwrap();
        cleanup(&config, &target).unwrap();
        assert!(!backup.exists() && dir.join("other").exists());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }
}
