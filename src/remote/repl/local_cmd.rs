//! Port for dispatching intercepted local `intelli-shell` subcommands and hotkey TUIs.

use async_trait::async_trait;
use color_eyre::Result;
use tokio_util::sync::CancellationToken;

use crate::remote::RemoteContext;

/// Actions triggered by hotkeys in the remote REPL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    /// Open interactive search screen
    Search,
    /// Open new bookmark creation screen
    New,
    /// Open variable replacement screen
    Replace,
    /// Open command fix screen
    Fix,
}

impl HotkeyAction {
    /// Returns `true` if this hotkey opens an interactive TUI component.
    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Search | Self::New | Self::Replace)
    }
}

impl std::str::FromStr for HotkeyAction {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "search" => Ok(Self::Search),
            "new" => Ok(Self::New),
            "replace" => Ok(Self::Replace),
            "fix" => Ok(Self::Fix),
            other => Err(format!("Unknown hotkey action: {other}")),
        }
    }
}

/// Result of executing a local `intelli-shell` subcommand or hotkey TUI from the remote REPL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCommandOutcome {
    /// Execute the returned command immediately on the remote session.
    Execute { cmd: String },
    /// Standard output / buffer replacement produced by the local command or TUI.
    Output {
        failed: bool,
        stdout: Option<String>,
        stderr: Option<String>,
        fileout: Option<String>,
    },
    /// Pre-formatted CLI parser output (such as `--help` or syntax errors).
    Printed { failed: bool, text: String },
}

/// Port decoupling [`crate::remote::RemoteRepl`] from CLI parsing and `App` subcommand orchestration.
#[async_trait]
pub trait LocalCommandDispatcher: Send + Sync {
    /// Returns `true` if the given local subcommand will open an interactive TUI.
    fn is_interactive_subcommand(&self, _trimmed_cmd: &str) -> bool {
        false
    }

    /// Executes a local `intelli-shell ...` subcommand.
    async fn dispatch_subcommand(
        &self,
        trimmed_cmd: &str,
        remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome>;

    /// Executes a hotkey-triggered interactive TUI workflow.
    async fn dispatch_hotkey(
        &self,
        action: HotkeyAction,
        user_buf: &str,
        history: &[String],
        remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome>;

    /// Notifies the dispatcher that a remote command finished executing so cached workspace state can be invalidated.
    async fn on_remote_command_executed(&self) {}
}

/// Default no-op dispatcher used when [`crate::remote::RemoteRepl`] runs without a CLI/TUI host (e.g. unit tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopLocalCommandDispatcher;

#[async_trait]
impl LocalCommandDispatcher for NoopLocalCommandDispatcher {
    async fn dispatch_subcommand(
        &self,
        _trimmed_cmd: &str,
        _remote_ctx: Option<&RemoteContext>,
        _cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome> {
        Ok(LocalCommandOutcome::Output {
            failed: false,
            stdout: None,
            stderr: None,
            fileout: None,
        })
    }

    async fn dispatch_hotkey(
        &self,
        _action: HotkeyAction,
        _user_buf: &str,
        _history: &[String],
        _remote_ctx: Option<&RemoteContext>,
        _cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome> {
        Ok(LocalCommandOutcome::Output {
            failed: false,
            stdout: None,
            stderr: None,
            fileout: None,
        })
    }
}

/// Resolves the command buffer replacement and optional stderr message from command output fields.
pub(super) fn resolve_buffer_replacement(
    stdout: Option<String>,
    stderr: Option<String>,
    fileout: Option<String>,
    fallback_buf: String,
) -> (Option<String>, String) {
    let stderr = stderr.filter(|s| !s.is_empty());
    let target = fileout.or(stdout).unwrap_or(fallback_buf);
    (stderr, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hotkey_action_from_str() {
        assert_eq!("search".parse::<HotkeyAction>(), Ok(HotkeyAction::Search));
        assert_eq!("new".parse::<HotkeyAction>(), Ok(HotkeyAction::New));
        assert_eq!("replace".parse::<HotkeyAction>(), Ok(HotkeyAction::Replace));
        assert_eq!("fix".parse::<HotkeyAction>(), Ok(HotkeyAction::Fix));
        assert!("invalid".parse::<HotkeyAction>().is_err());
    }

    #[test]
    fn test_hotkey_action_is_interactive() {
        assert!(HotkeyAction::Search.is_interactive());
        assert!(HotkeyAction::New.is_interactive());
        assert!(HotkeyAction::Replace.is_interactive());
        assert!(!HotkeyAction::Fix.is_interactive());
    }

    #[test]
    fn test_resolve_buffer_replacement() {
        let (err, target) = resolve_buffer_replacement(
            Some("stdout cmd".to_string()),
            None,
            Some("fileout cmd".to_string()),
            "fallback".to_string(),
        );
        assert_eq!(err, None);
        assert_eq!(target, "fileout cmd");

        let (err, target) = resolve_buffer_replacement(None, Some("warn".to_string()), None, "fallback".to_string());
        assert_eq!(err.as_deref(), Some("warn"));
        assert_eq!(target, "fallback");
    }
}
