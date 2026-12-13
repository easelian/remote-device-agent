//! The public CLI has start, lifecycle, and diagnostic commands.
use crate::error::{Error, Result};

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Help,
    Version,
    Launch,
    Unbind,
    Update,
    Doctor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Quiet,
    Normal,
    Verbose,
    Debug,
}

impl Level {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Normal => "normal",
            Self::Verbose => "verbose",
            Self::Debug => "debug",
        }
    }
    fn resolve(flag: Option<&str>, env: Option<&str>, legacy: bool, tty: bool) -> Self {
        match flag {
            Some("--quiet") => return Self::Quiet,
            Some("--debug") => return Self::Debug,
            Some("--verbose") => return Self::Verbose,
            _ => {}
        }
        match env {
            Some("normal") => Self::Normal,
            Some("verbose") => Self::Verbose,
            Some("debug") => Self::Debug,
            Some("quiet") => Self::Quiet,
            _ if legacy => Self::Verbose,
            _ if tty => Self::Normal,
            _ => Self::Quiet,
        }
    }
}

pub(crate) fn level() -> Level {
    use std::io::IsTerminal;
    Level::resolve(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(|v| v.to_str()),
        std::env::var("RDH_LOG_LEVEL").ok().as_deref(),
        std::env::var_os("RDH_VERBOSE").is_some_and(|v| v == "1"),
        std::io::stderr().is_terminal(),
    )
}

pub fn verbose() -> bool {
    matches!(level(), Level::Verbose | Level::Debug)
}

pub fn parse(argv: &[String]) -> Result<Action> {
    match argv
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["--quiet" | "--verbose" | "--debug"] => Ok(Action::Launch),
        ["unbind"] => Ok(Action::Unbind),
        ["update"] => Ok(Action::Update),
        ["doctor"] => Ok(Action::Doctor),
        ["--help" | "-h"] => Ok(Action::Help),
        ["--version" | "-V"] => Ok(Action::Version),
        _ => Err(Error::message("Unknown command or option. Use rdh --help")),
    }
}

pub fn help() -> String {
    format!(
        "Remote Device Agent {}\n\n  rdh          Start; open the browser and wait for approval when unbound\n  rdh --quiet    Hide live activity (default for redirected stderr)\n  rdh --verbose  Show detailed activity and connection events\n  rdh --debug    Also show RPC timing and request metadata\n  RDH_LOG_LEVEL=quiet|normal|verbose|debug (normal on a terminal)\n  rdh unbind   Revoke access, disable automatic startup, and stop the Agent\n  rdh update   Update a native installation\n  rdh doctor   Show installation and automatic startup paths\n  rdh --help   Show this help\n  rdh --version  Show the version\n",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).into()).collect()
    }
    #[test]
    fn activity_level_precedence() {
        assert_eq!(Level::resolve(None, None, false, true), Level::Normal);
        assert_eq!(Level::resolve(None, None, false, false), Level::Quiet);
        assert_eq!(Level::resolve(None, None, true, false), Level::Verbose);
        assert_eq!(
            Level::resolve(None, Some("normal"), true, false),
            Level::Normal
        );
        assert_eq!(
            Level::resolve(Some("--quiet"), Some("debug"), true, true),
            Level::Quiet
        );
    }
    #[test]
    fn only_the_small_public_interface_is_accepted() {
        for (argv, expected) in [
            (vec![], Action::Launch),
            (vec!["--quiet"], Action::Launch),
            (vec!["--debug"], Action::Launch),
            (vec!["--verbose"], Action::Launch),
            (vec!["unbind"], Action::Unbind),
            (vec!["update"], Action::Update),
            (vec!["doctor"], Action::Doctor),
            (vec!["--help"], Action::Help),
            (vec!["--version"], Action::Version),
        ] {
            assert_eq!(parse(&args(&argv)).unwrap(), expected);
        }
        for removed in [
            "--server",
            "--config",
            "--profile",
            "--root",
            "--name",
            "--no-browser",
            "--pair-only",
            "--recover-lock",
            "startup",
            "install-native",
            "install-service",
            "upgrade",
            "rollback",
            "validate-config",
            "service-run",
            "startup-run",
            "service-update-protocol",
            "bind",
            "rebind",
        ] {
            assert!(parse(&args(&[removed])).is_err(), "{removed}");
            assert!(parse(&args(&[removed, "--help"])).is_err(), "{removed}");
        }
        assert!(parse(&args(&["unbind", "--server", "https://other.example"])).is_err());
    }
}
