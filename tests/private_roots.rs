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
        // This child has no terminal. An old cached choice, after unbinding,
        // must request fresh local input rather than silently reusing it.
        let settings = base.join("config/remote-device-hub/settings.json");
        let cached = serde_json::to_vec(&json!({"roots":{"work":home}})).unwrap();
        rdh_agent::storage::write_private_new(&settings, &cached).unwrap();
        let error = rdh_agent::binding::prepare_options(true)
            .err()
            .expect("expected a new choice");
        assert!(
            error.to_string().contains("interactive terminal"),
            "{error}"
        );
        assert_eq!(fs::read(&settings).unwrap(), cached);
    }
}
