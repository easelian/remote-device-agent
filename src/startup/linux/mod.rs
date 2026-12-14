use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use super::posix::{Created, stable_executable};
use crate::config::{DeviceConfig, config_base};
use crate::error::{Error, Result};
use crate::startup::{Binding, Mode, StartupBackend};

pub(crate) struct NativeStartup {
    config: PathBuf,
    executable: PathBuf,
    config_base: PathBuf,
    systemctl: PathBuf,
    timeout: Duration,
}

impl NativeStartup {
    pub(crate) fn new(config: PathBuf) -> Result<Self> {
        let executable = stable_executable()?;
        let base = config_base()?;
        if !config.is_absolute()
            || !executable.is_absolute()
            || !base.is_absolute()
            || [config.as_path(), executable.as_path(), base.as_path()]
                .iter()
                .any(|path| {
                    path.to_str()
                        .is_none_or(|value| value.chars().any(|character| character.is_control()))
                })
        {
            return Err(Error::message(
                "Startup requires absolute Unicode paths without control characters",
            ));
        }
        Ok(Self {
            config,
            executable,
            config_base: base,
            systemctl: PathBuf::from("/usr/bin/systemctl"),
            timeout: Duration::from_secs(12),
        })
    }
    pub(super) fn stop_for_unbind(&self, binding: &Binding) -> Result<()> {
        // Disabling a unit does not suppress its active Restart= policy.
        // Queue an explicit stop. A revoked Agent can invoke this while it is
        // still the unit's main PID, so waiting here would wait for itself.
        let mut args = vec!["--no-ask-password", "--no-block"];
        if binding.mode == Mode::User {
            args.push("--user");
        }
        args.extend(["stop", binding.name.as_str()]);
        self.checked(&args)
    }

    pub(crate) fn configured_executable(&self, binding: &Binding) -> Result<PathBuf> {
        let wrapper = crate::binding::sidecar(&self.config, ".startup-run");
        let mut args = Vec::new();
        if binding.mode == Mode::User {
            args.push("--user");
        }
        args.extend(["show", "--property=ExecStart", "--value", &binding.name]);
        let entry = match self.run(&args) {
            Ok((status, output)) if status.success() && !output.is_empty() => {
                unit_executable(&output)
            }
            _ if binding.mode == Mode::User
                && matches!(binding.name.as_str(), "rdh-agent.service" | "rdh.service") =>
            {
                // A non-interactive shell may not have access to the user bus.
                // Only recognize the unit the Agent writes for this profile.
                let directory = self.config_base.join("systemd/user");
                let unit = crate::storage::read_private(&directory.join(&binding.name))?;
                let expected =
                    format!(
                        "ExecStart=\"{}\"",
                        unit_quote(wrapper.to_str().ok_or_else(|| Error::message(
                            "Startup wrapper path is not Unicode"
                        ),)?)
                    );
                let unit = String::from_utf8_lossy(&unit);
                if unit
                    .lines()
                    .filter(|line| line.starts_with("ExecStart="))
                    .eq([expected.as_str()])
                {
                    Ok(wrapper.clone())
                } else {
                    Err(Error::message(
                        "Startup unit does not match the recorded profile",
                    ))
                }
            }
            _ => Err(Error::message(
                "Startup manager could not read the registration",
            )),
        }?;
        if entry != wrapper {
            return Ok(entry);
        }
        let script = crate::storage::read_private(&wrapper)?;
        wrapper_executable(&script)
    }

    fn run(&self, args: &[&str]) -> Result<(ExitStatus, String)> {
        super::posix::run(&self.systemctl, args, self.timeout)
    }
    fn checked(&self, args: &[&str]) -> Result<()> {
        let (status, _) = self.run(args)?;
        if !status.success() {
            return Err(Error::message("Startup manager operation failed"));
        }
        Ok(())
    }
}

fn unit_executable(output: &str) -> Result<PathBuf> {
    let path = output
        .strip_prefix("{ path=")
        .filter(|value| !value.contains("{ path="))
        .and_then(|value| value.split_once(" ; argv[]="))
        .map(|(path, _)| PathBuf::from(path))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Error::message("Unrecognized systemd ExecStart value"))?;
    Ok(path)
}

fn wrapper_executable(contents: &[u8]) -> Result<PathBuf> {
    let invalid = || Error::message("Unrecognized Agent startup wrapper");
    let script = std::str::from_utf8(contents).map_err(|_| invalid())?;
    let quoted = script
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("exec "))
        .ok_or_else(invalid)?;
    let executable = quoted
        .strip_prefix("'")
        .and_then(|value| value.strip_suffix("'"))
        .ok_or_else(invalid)?
        .replace("'\\''", "'");
    let path = PathBuf::from(&executable);
    if !path.is_absolute() || shell_quote(&executable) != quoted {
        return Err(invalid());
    }
    Ok(path)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn unit_quote(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$")
}

impl StartupBackend for NativeStartup {
    fn enabled(&self, binding: &Binding) -> Result<bool> {
        let mut args = Vec::new();
        if binding.mode == Mode::User {
            args.push("--user");
        }
        args.extend(["is-enabled", binding.name.as_str()]);
        let (status, output) = self.run(&args)?;
        if status.success() {
            Ok(output == "enabled")
        } else if status.code() == Some(1) && output == "disabled" {
            Ok(false)
        } else {
            Err(Error::message(
                "Startup registration is missing or its state is unavailable",
            ))
        }
    }
    fn set(&self, binding: &Binding, enabled: bool) -> Result<()> {
        let mut args = vec!["--no-ask-password"];
        if binding.mode == Mode::User {
            args.push("--user");
        }
        args.extend([
            if enabled { "enable" } else { "disable" },
            binding.name.as_str(),
        ]);
        self.checked(&args)?;
        if self.enabled(binding)? != enabled {
            return Err(Error::message(
                "Startup manager did not confirm the requested state",
            ));
        }
        Ok(())
    }
    fn create_user(&self) -> Result<Binding> {
        DeviceConfig::read(&self.config)?;
        if !self.executable.is_file() {
            return Err(Error::message("A persistent Agent executable is required"));
        }
        let directory = self.config_base.join("systemd/user");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != (unsafe { libc::getuid() })
            || metadata.mode() & 0o022 != 0
        {
            return Err(Error::message(
                "User startup directory must be owned by the current user and not writable by others",
            ));
        }
        let executable = self
            .executable
            .to_str()
            .ok_or_else(|| Error::message("Startup executable path is not Unicode"))?;
        let parent = self
            .config
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| Error::message("Invalid startup config parent"))?;
        let wrapper_path = crate::binding::sidecar(&self.config, ".startup-run");
        let wrapper = wrapper_path
            .to_str()
            .ok_or_else(|| Error::message("Startup wrapper path is not Unicode"))?;
        let script = format!(
            "#!/bin/sh\ncd {} || exit 1\nexport XDG_CONFIG_HOME={}\nexec {}\n",
            shell_quote(parent),
            shell_quote(
                self.config_base
                    .to_str()
                    .ok_or_else(|| Error::message("Invalid configuration directory"))?
            ),
            shell_quote(executable)
        );
        let mut wrapper_created = Created::write(&wrapper_path, script.as_bytes(), 0o700)?;
        let unit_path = directory.join("rdh-agent.service");
        let unit = format!(
            "[Unit]\nDescription=Remote Device Agent\n[Service]\nExecStart=\"{}\"\nRestart=on-failure\nRestartSec=5\n[Install]\nWantedBy=default.target\n",
            unit_quote(wrapper)
        );
        let mut unit_created = Created::write(&unit_path, unit.as_bytes(), 0o600)?;
        self.checked(&["--user", "daemon-reload"])?;
        File::open(&directory)?.sync_all()?;
        File::open(self.config.parent().unwrap())?.sync_all()?;
        wrapper_created.retain = true;
        unit_created.retain = true;
        Ok(Binding {
            mode: Mode::User,
            name: "rdh-agent.service".into(),
        })
    }
    fn service_authority(&self) -> bool {
        (unsafe { libc::getuid() }) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    #[test]
    fn ordinary_startup_changes_do_not_stop_but_unbind_stops_the_exact_unit() {
        let root = std::env::temp_dir().join(format!(
            "rdh-native-startup-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let executable = root.join("systemctl");
        fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.calls\"\ncase \"$*\" in *is-enabled*) echo enabled;; esac\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let backend = NativeStartup {
            config: root.join("config"),
            executable: root.join("rdh-agent"),
            config_base: root.clone(),
            systemctl: executable,
            timeout: Duration::from_secs(1),
        };
        let binding = Binding {
            mode: Mode::User,
            name: "rdh-agent.service".into(),
        };
        backend.set(&binding, true).unwrap();
        let calls = fs::read_to_string(root.join("systemctl.calls")).unwrap();
        assert_eq!(
            calls,
            "--no-ask-password --user enable rdh-agent.service\n--user is-enabled rdh-agent.service\n"
        );
        assert!(!calls.contains("--now") && !calls.contains("restart") && !calls.contains("stop"));
        backend.stop_for_unbind(&binding).unwrap();
        assert!(
            fs::read_to_string(root.join("systemctl.calls"))
                .unwrap()
                .ends_with("--no-ask-password --no-block --user stop rdh-agent.service\n")
        );
        fs::write(&backend.systemctl, "#!/bin/sh\nexit 23\n").unwrap();
        assert!(backend.stop_for_unbind(&binding).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paired_owner_can_toggle_login_startup_across_agent_restarts() {
        use crate::startup::Startup;
        use std::sync::{Arc, atomic::AtomicBool};
        use std::time::Instant;

        let root = std::env::temp_dir().join(format!(
            "rdh-login-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let config = root.join("device.json");
        let mut value = serde_json::json!({"gateway_url":"http://localhost:8111","device_id":"test",
            "token":"a".repeat(32),"roots":{"work":root}});
        crate::storage::write_private_new(&config, &serde_json::to_vec(&value).unwrap()).unwrap();
        let manager = root.join("systemctl");
        fs::write(
            &manager,
            r#"#!/bin/sh
case "$*" in
    "--user daemon-reload") exit 0 ;;
    "--no-ask-password --user enable rdh-agent.service") touch "$0.enabled" ;;
    "--no-ask-password --user disable rdh-agent.service") rm -f "$0.enabled" ;;
    "--user is-enabled rdh-agent.service")
        if test -e "$0.enabled"; then echo enabled; else echo disabled; exit 1; fi ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&manager, fs::Permissions::from_mode(0o700)).unwrap();
        let open = || {
            let mut startup = Startup::new(&config).unwrap();
            let mut backend = NativeStartup::new(config.clone()).unwrap();
            backend.systemctl = manager.clone();
            backend.config_base = root.clone();
            startup.backend = Arc::new(backend);
            startup.granted = Arc::new(|_, _| Ok(false));
            startup
        };
        let change = |mode| {
            open()
                .set(
                    mode,
                    false,
                    Instant::now() + Duration::from_secs(5),
                    &AtomicBool::new(false),
                )
                .unwrap()
        };
        open().record_owner_permission().unwrap();
        assert!(!root.join("systemd/user/rdh-agent.service").exists());
        assert_eq!(change(Mode::User)["mode"], "user");
        assert_eq!(open().status().unwrap()["mode"], "user");
        assert_eq!(change(Mode::None)["mode"], "none");
        assert_eq!(open().status().unwrap()["mode"], "none");
        assert_eq!(change(Mode::User)["mode"], "user");
        change(Mode::None);
        value["token"] = serde_json::json!("b".repeat(32));
        crate::storage::write_private_replace(&config, &serde_json::to_vec(&value).unwrap())
            .unwrap();
        assert_eq!(change(Mode::User)["status"], "pending_local_approval");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_user_unit_executes_native_binary_with_exact_quoted_arguments() {
        let root = std::env::temp_dir().join(format!(
            "rdh-agent unit '$ %-{}",
            crate::random::hex_token::<8>().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let config = root.join("device ' %.json");
        let value = serde_json::json!({"gateway_url":"http://localhost:8111", "device_id":"fixture",
                "token":"x".repeat(32), "roots":{"work":root}, "allow_write":false});
        crate::storage::write_private_new(&config, &serde_json::to_vec(&value).unwrap()).unwrap();
        let executable = root.join("native rdh-agent '$");
        fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let systemctl = root.join("systemctl");
        fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
        let backend = NativeStartup {
            config: config.clone(),
            executable,
            config_base: root.join("xdg"),
            systemctl,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(
            backend.create_user().unwrap(),
            Binding {
                mode: Mode::User,
                name: "rdh-agent.service".into()
            }
        );
        let wrapper = PathBuf::from(format!("{}.startup-run", config.display()));
        assert_eq!(
            fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let output = Command::new(&wrapper).env_clear().output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "\n");
        let unit = fs::read_to_string(root.join("xdg/systemd/user/rdh-agent.service")).unwrap();
        assert!(unit.contains("ExecStart=") && unit.contains("%%") && unit.contains("$$"));
        let before = fs::read(&wrapper).unwrap();
        assert!(backend.create_user().is_err());
        assert_eq!(fs::read(&wrapper).unwrap(), before);
        fs::remove_dir_all(root).unwrap();
    }
}
