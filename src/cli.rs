//! The public CLI has start, lifecycle, and diagnostic commands.
use crate::error::{Error, Result};
pub use crate::mcp::local::{Command as McpCommand, run as run_mcp};

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Mcp(McpCommand),
    Help,
    Version,
    Launch,
    WorkDir(String),
    Trace(String),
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
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    let flag = if first.as_deref() == Some(std::ffi::OsStr::new("--trace")) {
        args.nth(1)
    } else {
        first
    };
    Level::resolve(
        flag.as_deref().and_then(|v| v.to_str()),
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
        ["--work-dir", path] if !path.is_empty() && !path.starts_with('-') => {
            Ok(Action::WorkDir((*path).to_owned()))
        }
        ["--work-dir", ..] => Err(Error::message(format!(
            "Use {} --work-dir PATH with an existing project directory",
            crate::COMMAND
        ))),
        ["--trace", path]
        | ["--trace", path, "--quiet" | "--verbose" | "--debug"]
        | ["--quiet" | "--verbose" | "--debug", "--trace", path]
            if !path.is_empty() && !path.starts_with('-') =>
        {
            Ok(Action::Trace((*path).to_owned()))
        }
        ["--trace", ..] | [_, "--trace", ..] => Err(Error::message(concat!(
            "Use ",
            env!("RDH_COMMAND"),
            " [--quiet|--verbose|--debug] --trace <new-file.jsonl>"
        ))),
        ["mcp", "-h" | "--help"] => Ok(Action::Help),
        ["mcp", args @ ..] => McpCommand::parse(args).map(Action::Mcp),
        ["unbind"] => Ok(Action::Unbind),
        ["update"] => Ok(Action::Update),
        ["doctor"] => Ok(Action::Doctor),
        ["--help" | "-h"] => Ok(Action::Help),
        ["--version" | "-V"] => Ok(Action::Version),
        _ => Err(Error::message(concat!(
            "Unknown command or option. Use ",
            env!("RDH_COMMAND"),
            " --help"
        ))),
    }
}

pub fn help() -> String {
    format!(
        "Remote Device Agent {}\n\n  {command}              Start with saved settings or pair for access to personal files\n  {command} --work-dir PATH  Pair using an existing directory instead of personal files\n  {command} --quiet      Hide live activity (default for redirected stderr)\n  {command} --verbose    Show detailed activity and connection events\n  {command} --debug      Also show RPC timing and request metadata\n  {command} --trace FILE Record complete RPC payloads to a new private JSONL file (may contain secrets)\n  RDH_LOG_LEVEL=quiet|normal|verbose|debug (normal on a terminal)\n  {command} unbind       Revoke access, disable automatic startup, and stop the Agent\n  {command} update       Update the connected Agent or a stopped native installation\n  {command} doctor       Show installation and automatic startup paths\n  {command} mcp list              Show configured services and their effective grants\n  {command} mcp tools SERVER      Show configured tools and permissions without starting the service\n  {command} mcp check SERVER      Refresh the approved tool list without calling tools\n  {command} mcp enable SERVER     Restore the saved selection\n  {command} mcp disable SERVER    Hide the service and close its connection\n  {command} mcp reload            Re-read the local MCP policy now\n  {command} --help       Show this help\n  {command} --version    Show the version\n",
        env!("CARGO_PKG_VERSION"),
        command = crate::COMMAND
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
            (
                vec!["--work-dir", "my project"],
                Action::WorkDir("my project".into()),
            ),
            (vec!["--quiet"], Action::Launch),
            (
                vec!["--trace", "log.jsonl"],
                Action::Trace("log.jsonl".into()),
            ),
            (vec!["--quiet", "--trace", "a"], Action::Trace("a".into())),
            (vec!["--trace", "a", "--debug"], Action::Trace("a".into())),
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
        for args_invalid in [
            vec!["--work-dir"],
            vec!["--work-dir", ""],
            vec!["--work-dir", "--quiet"],
        ] {
            assert!(parse(&args(&args_invalid)).is_err());
        }
        for removed in [
            "--trace",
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
