//! Exercise the actual write-existing/edit path without tools or privileges.
#![cfg(target_os = "linux")]

use rdh_agent::{config::sha256_hex, files::Files, random};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::PathBuf,
};

struct Fixture {
    dir: PathBuf,
    files: Files,
}

impl Fixture {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("rdh-xattr-{}", random::hex_token::<16>().unwrap()));
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let roots = [("work".into(), dir.to_str().unwrap().into())].into();
        let files = Files::new(&roots, true).unwrap();
        Self { dir, files }
    }

    fn call(&self, op: &str, mut params: Value) -> Result<Value, String> {
        params["root"] = json!("work");
        self.files.dispatch(op, &params)
    }

    fn open(&self) -> File {
        File::open(self.dir.join("file")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: fd, name and bytes stay live through fsetxattr.
    let result = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn get(file: &File, name: &CStr) -> Vec<u8> {
    let mut buf = [0u8; 128];
    // SAFETY: the kernel can write at most buf.len() bytes.
    let n = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    assert!(n >= 0, "fgetxattr: {}", io::Error::last_os_error());
    buf[..n as usize].to_vec()
}

// On a filesystem with no user xattr support, the corresponding fixture
// cannot be built. Don't mask other errors (malformed name, EPERM, etc.).
fn supports(result: io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
            eprintln!("skipping xattr fixture: {e}");
            false
        }
        Err(e) => panic!("set fixture xattr: {e}"),
    }
}

#[test]
fn edit_and_write_existing_preserve_binary_empty_and_non_utf8_attributes() {
    let f = Fixture::new();
    let created = f
        .call("write_file", json!({"path":"file", "content":"old"}))
        .unwrap();
    let original = f.open();
    let attributes: &[(&CStr, &[u8])] = &[
        (c"user.tag", b"\xff\0binary"),
        (c"user.empty", b""),
        (c"user.\xff", b"tag"),
    ];
    for (name, value) in attributes {
        if !supports(set(&original, name, value)) {
            return;
        }
    }
    let edited = f.call("edit_file", json!({"path":"file","old_text":"old","new_text":"edited","expected_sha256":created["sha256"]})).unwrap();
    let after_edit = f.open();
    assert_ne!(
        after_edit.metadata().unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(f.dir.join("file")).unwrap(), b"edited");
    for (name, value) in attributes {
        assert_eq!(get(&after_edit, name), *value);
    }

    f.call(
        "write_file",
        json!({"path":"file","content":"written","expected_sha256":edited["sha256"]}),
    )
    .unwrap();
    let after_write = f.open();
    assert_ne!(
        after_write.metadata().unwrap().ino(),
        after_edit.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(f.dir.join("file")).unwrap(), b"written");
    for (name, value) in attributes {
        assert_eq!(get(&after_write, name), *value);
    }
}

#[test]
fn excessive_attribute_count_refuses_before_rename_and_create_still_works() {
    let f = Fixture::new();
    fs::write(f.dir.join("file"), b"original").unwrap();
    let original = f.open();
    // Empty, short names fit within a single ext4 xattr block. This does
    // not depend on the test process having any particular Linux capability.
    let names: Vec<_> = (0..65)
        .map(|i| CString::new(format!("user.{i}")).unwrap())
        .collect();
    for name in &names {
        if !supports(set(&original, name, b"")) {
            return;
        }
    }
    let error = f
        .call(
            "write_file",
            json!({"path":"file","content":"new","expected_sha256":sha256_hex(b"original")}),
        )
        .unwrap_err();
    assert!(error.contains("preservation limits"), "{error}");
    let still_original = f.open();
    assert_eq!(
        still_original.metadata().unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(f.dir.join("file")).unwrap(), b"original");
    for name in &names {
        assert!(get(&still_original, name).is_empty());
    }
    assert_eq!(fs::read_dir(&f.dir).unwrap().count(), 1);
    f.call("write_file", json!({"path":"other","content":"created"}))
        .unwrap();
    assert_eq!(fs::read(f.dir.join("other")).unwrap(), b"created");
}

#[test]
fn source_access_acl_is_not_transplanted_or_dropped() {
    let f = Fixture::new();
    fs::write(f.dir.join("file"), b"old").unwrap();
    let original = f.open();
    // Linux UAPI posix_acl_xattr_header/version + tagged entries. The named
    // user receives *no* permissions; no privileged xattr writes are needed.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (1u16, 6u16, u32::MAX), // owner: rw
        (2, 0, 65534),          // named user: ---
        (4, 0, u32::MAX),       // owning group
        (16, 0, u32::MAX),      // mask
        (32, 0, u32::MAX),      // other
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    let name = c"system.posix_acl_access";
    if !supports(set(&original, name, &acl)) {
        return;
    }
    let err = f.call("edit_file", json!({"path":"file","old_text":"old","new_text":"replacement","expected_sha256":sha256_hex(b"old")})).unwrap_err();
    assert!(err.contains("Cannot safely preserve"), "{err}");
    assert_eq!(fs::read(f.dir.join("file")).unwrap(), b"old");
    assert_eq!(
        f.open().metadata().unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    assert_eq!(get(&f.open(), name), acl);
    assert_eq!(fs::read_dir(&f.dir).unwrap().count(), 1);
}
