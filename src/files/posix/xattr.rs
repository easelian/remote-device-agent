//! Descriptor-only checks for metadata on an atomic replacement. Never reopen
//! the target, use a `/proc` fd path, or change process credentials to list it.
use std::{fs::File, io, os::fd::AsRawFd};

const UNSAFE_METADATA: &str = "Cannot safely preserve file extended attributes";

// ENOTSUP/EOPNOTSUPP on the initial list call can mean that this filesystem
// has no xattr interface. Do not reinterpret permission errors, ERANGE, or a
// get/set failure for an observed attribute as evidence that it is absent.
fn list_result(n: libc::ssize_t) -> Result<Option<usize>, String> {
    if n >= 0 {
        return Ok(Some(n as usize));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOTSUP) || err.raw_os_error() == Some(libc::EOPNOTSUPP) {
        Ok(None)
    } else {
        Err(super::io_error(err))
    }
}

#[cfg(target_os = "macos")]
pub(super) fn preserve(source: &File, target: &File) -> Result<(), String> {
    const PROVENANCE: &std::ffi::CStr = c"com.apple.provenance";
    fn read_provenance(file: &File) -> Result<Vec<u8>, String> {
        let fd = file.as_raw_fd();
        let mut names = [0u8; PROVENANCE.to_bytes_with_nul().len()];
        // SAFETY: the open descriptor and buffers stay live for each call.
        let listed = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0) };
        if listed != names.len() as isize || names != PROVENANCE.to_bytes_with_nul() {
            return Err(UNSAFE_METADATA.into());
        }
        // SAFETY: the name is NUL terminated; a null buffer queries the size.
        let size =
            unsafe { libc::fgetxattr(fd, PROVENANCE.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
        if !(0..=64 * 1024).contains(&size) {
            return Err(UNSAFE_METADATA.into());
        }
        let mut value = vec![0u8; size as usize];
        // SAFETY: the value buffer holds the requested number of bytes.
        let read = unsafe {
            libc::fgetxattr(
                fd,
                PROVENANCE.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if read != size {
            return Err(UNSAFE_METADATA.into());
        }
        Ok(value)
    }
    let list_size = |file: &File| {
        // SAFETY: the fd is live; a null buffer and size zero query length.
        list_result(unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) })
    };
    match (list_size(source)?, list_size(target)?) {
        (Some(0), Some(0)) | (None, None) => Ok(()),
        // macOS may stamp both files itself. Accept only a naturally equal
        // provenance value; never copy it or discard other visible attributes.
        (Some(src), Some(dst))
            if src == PROVENANCE.to_bytes_with_nul().len()
                && dst == src
                && read_provenance(source)? == read_provenance(target)? =>
        {
            Ok(())
        }
        _ => Err(UNSAFE_METADATA.into()),
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux::preserve;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{collections::BTreeMap, ffi::CStr};

    // Kernel names and values are byte strings, not UTF-8. Bound allocation,
    // syscall count and work even on filesystems with many empty attributes.
    const MAX_NAMES: usize = 64;
    const MAX_LIST: usize = MAX_NAMES * 256;
    const MAX_VALUE: usize = 64 * 1024;
    const MAX_TOTAL: usize = 256 * 1024;
    const LIMIT: &str = "File extended attributes exceed preservation limits";

    fn ordinary(name: &[u8]) -> bool {
        // Overlay upper-layer metadata may carry filesystem semantics even in
        // the otherwise unprivileged user namespace on rootless mounts.
        name.starts_with(b"user.")
            && !name.starts_with(b"user.overlay.")
            && !name.starts_with(b"user.fuseoverlayfs.")
    }

    type Attributes = BTreeMap<Vec<u8>, Vec<u8>>;

    fn snapshot(file: &File) -> Result<Option<Attributes>, String> {
        let mut names = vec![0u8; MAX_LIST];
        // SAFETY: the kernel receives an open fd and a buffer of exactly the
        // given size. A too-large inventory fails without a resizing loop.
        let n =
            unsafe { libc::flistxattr(file.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
        let Some(n) = list_result(n)? else {
            return Ok(None);
        };
        let names = names.get(..n).ok_or(LIMIT)?;
        let mut attrs = Attributes::new();
        if names.is_empty() {
            return Ok(Some(attrs));
        }
        let mut buf = vec![0u8; MAX_VALUE];
        let mut remaining = MAX_TOTAL;
        for raw in names.split_inclusive(|&byte| byte == 0) {
            let name = CStr::from_bytes_with_nul(raw).map_err(|_| UNSAFE_METADATA)?;
            if attrs.len() >= MAX_NAMES {
                return Err(LIMIT.into());
            }
            // SELinux is special only for comparison, never for fsetxattr.
            // Refuse ACLs (including those inherited by the private temp),
            // capabilities, signatures, and unknown/privileged namespaces.
            if !ordinary(name.to_bytes()) && name != c"security.selinux" {
                return Err(UNSAFE_METADATA.into());
            }
            // SAFETY: the name is NUL terminated and both fd and buffer live
            // through the call. ERANGE and concurrent removal fail closed.
            let n = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(super::super::io_error(io::Error::last_os_error()));
            }
            let value = buf.get(..n as usize).ok_or(LIMIT)?;
            remaining = remaining.checked_sub(value.len()).ok_or(LIMIT)?;
            if attrs.insert(raw.to_vec(), value.to_vec()).is_some() {
                return Err(UNSAFE_METADATA.into());
            }
        }
        Ok(Some(attrs))
    }

    pub(in super::super) fn preserve(source: &File, target: &File) -> Result<(), String> {
        let (src, dst) = match (snapshot(source)?, snapshot(target)?) {
            (None, None) => return Ok(()),
            (Some(src), Some(dst)) => (src, dst),
            _ => return Err(UNSAFE_METADATA.into()),
        };
        // Don't remove or overwrite labels supplied by the kernel. Accept a
        // naturally equal SELinux label, never transfer it to new content.
        if dst.iter().any(|(k, v)| src.get(k) != Some(v)) {
            return Err(UNSAFE_METADATA.into());
        }
        for (raw, value) in src {
            if dst.contains_key(&raw) {
                continue;
            }
            let name = CStr::from_bytes_with_nul(&raw).map_err(|_| UNSAFE_METADATA)?;
            if !ordinary(name.to_bytes()) {
                return Err(UNSAFE_METADATA.into());
            }
            // SAFETY: both pointers remain valid for this call (including
            // zero-length values); CREATE does not overwrite a raced value.
            if unsafe {
                libc::fsetxattr(
                    target.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    libc::XATTR_CREATE,
                )
            } < 0
            {
                return Err(super::super::io_error(io::Error::last_os_error()));
            }
        }
        Ok(())
    }
}
