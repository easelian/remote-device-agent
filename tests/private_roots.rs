//! Root admission is all-or-nothing: there must be no file or search service
//! capable of opening an overlapping root, even for a read-only binding.
#![cfg(any(
    target_os = "linux",
    all(target_os = "macos", feature = "experimental-macos-files"),
    all(windows, feature = "experimental-windows-files")
))]

use rdh_agent::{config::DeviceConfig, policy::Policy, rpc::Runtime};
use serde_json::json;
use std::{fs, path::Path, process::Command};

#[test]
fn private_root_admission() {
    let fixture = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "rdh-private-roots-{}",
        rdh_agent::random::hex_token::<8>().unwrap()
    ));
    fs::create_dir(&fixture).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "synthetic_private_root_worker", "--nocapture"])
        .env("RDH_PRIVATE_ROOT_FIXTURE", &fixture)
        .env("HOME", fixture.join("home"))
        .env("USERPROFILE", fixture.join("home"))
        .env("APPDATA", fixture.join("roaming"))
        .env("LOCALAPPDATA", fixture.join("local"))
        .env("ProgramData", fixture.join("system"))
        .env("XDG_CONFIG_HOME", fixture.join("config"))
        .env("XDG_STATE_HOME", fixture.join("state"))
        .output()
        .unwrap();
    fs::remove_dir_all(fixture).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn synthetic_private_root_worker() {
    let Some(fixture) = std::env::var_os("RDH_PRIVATE_ROOT_FIXTURE") else {
        return;
    };
    let base = Path::new(&fixture);
    let home = base.join("home");
    // An ordinary project name can contain a substring used by lock files.
    let work = home.join("project.rdh-locksmith");
    fs::create_dir_all(&work).unwrap();
    let custom = home.join("local binding.conf");
    fs::write(&custom, "synthetic config marker").unwrap();
    fs::write(
        rdh_agent::policy::sidecar_path(&custom),
        "synthetic policy marker",
    )
    .unwrap();
    let check = |root: &Path, config: Option<&Path>| {
        let roots = rdh_agent::config::local_roots(&[
            format!("work={}", work.display()),
            format!("selected={}", root.display()),
        ])
        .unwrap();
        let model = DeviceConfig::parse(json!({"gateway_url":"https://example.invalid", "device_id":"fixture", "token":"x".repeat(32), "roots":roots, "allow_write":false})).unwrap();
        Runtime::with_config_path(model, Policy::default(), None, None, config)
    };
    let denied = |path: &Path, config: Option<&Path>| {
        let err = check(path, config)
            .err()
            .expect("an overlapping root was admitted");
        assert!(err.to_string().contains("overlaps Agent private"), "{err}");
    };

    // Absent state is still reserved. First-run admission must not create it.
    fs::create_dir(base.join("config")).unwrap();
    denied(&base.join("config"), None);
    assert!(!base.join("config/remote-device-hub").exists());
    for private in [
        "config/remote-device-hub",
        "config/remote-device-host",
        "state/remote-device-hub/audit",
        "home/.config/remote-device-host",
    ] {
        let dir = base.join(private);
        let child = dir.join("fixture");
        fs::create_dir_all(&child).unwrap();
        denied(&dir, None);
        denied(&child, None);
    }
    #[cfg(windows)]
    for private in [
        "local/remote-device-hub",
        "roaming/remote-device-host",
        "system/RemoteDeviceHubStartupGrants",
    ] {
        let dir = base.join(private);
        fs::create_dir_all(&dir).unwrap();
        denied(&dir, None);
    }

    // A custom filename, its policy and its transient sidecars are siblings.
    // Check a location outside all built-in private trees as well.
    let custom_dir = base.join("custom");
    fs::create_dir(&custom_dir).unwrap();
    let config = custom_dir.join("not-the-default.conf");
    denied(&custom_dir, Some(&config));
    let lock = custom_dir.join("not-the-default.conf.startup.json.rdh-lock");
    fs::create_dir(&lock).unwrap();
    denied(&lock, Some(&config));
    #[cfg(unix)]
    {
        let alias = base.join("alias-to-custom");
        std::os::unix::fs::symlink(&custom_dir, &alias).unwrap();
        let aliased_config = alias.join("not-the-default.conf");
        denied(&custom_dir, Some(&aliased_config));
    }
    // Neither a shared ancestor of the config nor an entire profile is needed
    // for an ordinary project bound with the default or a custom config.
    let neighboring = base.join("config/remote-device-hub-not-private");
    fs::create_dir(&neighboring).unwrap();
    assert!(check(&neighboring, None).is_ok());
    assert!(check(&work, Some(&custom)).is_ok());

    #[cfg(unix)]
    {
        // An old unsafe choice must require explicit replacement, even without a terminal.
        let settings = base.join("config/remote-device-hub/settings.json");
        let cached = serde_json::to_vec(&json!({"roots":{"work":home}})).unwrap();
        rdh_agent::storage::write_private_new(&settings, &cached).unwrap();
        let error = rdh_agent::binding::prepare_options(true)
            .err()
            .expect("expected a new choice");
        assert!(
            error.to_string().contains("--work-dir")
                && error.to_string().contains("overlaps Agent private"),
            "{error}"
        );
        assert_eq!(fs::read(&settings).unwrap(), cached);
        assert!(!home.join("RDH-Workspace").exists());
    }
}

#[test]
fn first_pairing_without_a_terminal() {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "rdh-first-pair-{}",
        rdh_agent::random::hex_token::<8>().unwrap()
    ));
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "first_pairing_worker", "--nocapture"])
        .current_dir(&home)
        .env("RDH_FRESH_PROFILE_TEST", &base)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("ProgramData", base.join("system"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .output()
        .unwrap();
    fs::remove_dir_all(base).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn first_pairing_worker() {
    use rdh_agent::binding::{prepare_options, select_work_dir};
    use rdh_agent::storage::write_private_new;
    let Some(base) = std::env::var_os("RDH_FRESH_PROFILE_TEST") else {
        return;
    };
    let home = Path::new(&base).join("home");
    let workspace = home.join("RDH-Workspace");
    let config = prepare_options(false).unwrap().config;
    assert!(!workspace.exists());
    let selected = prepare_options(true).unwrap();
    assert_eq!(selected.roots.len(), 1);
    assert_eq!(
        Path::new(&selected.roots["rdh_personal"])
            .canonicalize()
            .unwrap(),
        home.canonicalize().unwrap()
    );
    assert!(!workspace.exists());
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("unrelated"), b"keep").unwrap();
    assert_eq!(prepare_options(true).unwrap().roots, selected.roots);
    assert_eq!(fs::read(workspace.join("unrelated")).unwrap(), b"keep");

    #[cfg(any(
        target_os = "linux",
        all(target_os = "macos", feature = "experimental-macos-files"),
        all(windows, feature = "experimental-windows-files")
    ))]
    {
        let files = rdh_agent::files::Files::new(&selected.roots, true).unwrap();
        let hidden = home.join(".private-fixture");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("private.txt"), b"private-contents").unwrap();
        let invoke = |op: &str, mut args: serde_json::Value| {
            args["root"] = "rdh_personal".into();
            files.dispatch(op, &args)
        };
        let search = invoke(
            "search_files",
            json!({"path":"./", "query":"private-contents","content":true}),
        )
        .unwrap();
        assert_eq!(search["matches"], json!([]));
        for (op, args) in [
            (
                "read_multiple_files",
                json!({"paths":["RDH-Workspace/unrelated","./.private-fixture/private.txt"]}),
            ),
            (
                "write_file",
                json!({"path":".private-fixture/new","content":"denied","expected_sha256":""}),
            ),
            (
                "move_file",
                json!({"source":"RDH-Workspace/unrelated","destination":".private-fixture/new"}),
            ),
            (
                "move_file",
                json!({"source":".private-fixture/private.txt","destination":"visible"}),
            ),
        ] {
            assert!(
                invoke(op, args).unwrap_err().contains("Private folders"),
                "{op}"
            );
        }
        assert_eq!(
            fs::read(hidden.join("private.txt")).unwrap(),
            b"private-contents"
        );
        assert!(!hidden.join("new").exists());
        assert_eq!(fs::read(workspace.join("unrelated")).unwrap(), b"keep");
        drop(files);
    }
    let project = home.join("my project");
    fs::create_dir(&project).unwrap();
    assert!(select_work_dir(&home).is_err());
    assert!(select_work_dir(&home.join("missing")).is_err());
    select_work_dir(&project).unwrap();
    let settings = config.with_file_name("settings.json");
    let saved = fs::read(&settings).unwrap();
    let roots = prepare_options(true).unwrap().roots;
    assert_eq!(
        Path::new(&roots["work"]).canonicalize().unwrap(),
        project.canonicalize().unwrap()
    );
    let pending = config.with_file_name(format!(
        "{}.pairing.json",
        config.file_name().unwrap().to_str().unwrap()
    ));
    write_private_new(
        &pending,
        &serde_json::to_vec(&json!({
            "server":"https://example.invalid","token":"x".repeat(32),"roots":roots,"response":{}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(select_work_dir(&workspace).is_err());
    assert_eq!(fs::read(&settings).unwrap(), saved);
    fs::remove_file(&settings).unwrap();
    assert_eq!(prepare_options(true).unwrap().roots, roots);
    fs::remove_file(&pending).unwrap();
    write_private_new(&config, &serde_json::to_vec(&json!({
        "gateway_url":"https://example.invalid","device_id":"fixture","token":"x".repeat(32),"roots":roots
    })).unwrap()).unwrap();
    assert!(select_work_dir(&workspace).is_err());
    assert_eq!(prepare_options(true).unwrap().roots, roots);
    assert!(!settings.exists());
    assert!(!home.join("RDH-Workspace-4").exists());
}
