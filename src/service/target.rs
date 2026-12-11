//! Target execution environments for IntelliShell commands and variable completions.
//!
//! Encapsulates differences between local machine execution and remote REPL session execution
//! over SSH transports.

use tokio_util::sync::CancellationToken;

use super::workspace::RemoteWorkspaceCache;
use crate::{
    errors::Result,
    model::TargetScope,
    remote::RemoteContext,
    utils::{
        ShellType, decode_output, execute_shell_command_capture, format_env_var, generate_working_dir_tree,
        get_executable_version, get_os_info, get_shell_info, get_working_dir, prepare_command_execution,
    },
};

/// Maximum depth level to include in the local working directory tree for AI context
const WD_MAX_DEPTH: usize = 5;
/// Maximum number of entries displayed in the local working directory tree for AI context
const WD_ENTRY_LIMIT: usize = 30;

/// Captured output and execution status of a command executed locally or remotely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedCommandOutput {
    pub status_code: Option<i32>,
    pub status_str: String,
    pub output: String,
    pub cancelled: bool,
}

impl CapturedCommandOutput {
    /// Creates a new `CapturedCommandOutput` representing a cancelled execution.
    pub fn cancelled() -> Self {
        Self {
            status_code: None,
            status_str: "cancelled".to_string(),
            output: String::new(),
            cancelled: true,
        }
    }

    /// Returns true if the command completed with an exit code of 0 and was not cancelled.
    pub fn is_success(&self) -> bool {
        !self.cancelled && self.status_code == Some(0)
    }
}

/// Remote execution target combining an active [`RemoteContext`] with target-scoped caching.
#[derive(Clone, Debug)]
pub struct RemoteTarget {
    pub context: RemoteContext,
    pub workspace_cache: RemoteWorkspaceCache,
}

impl std::ops::Deref for RemoteTarget {
    type Target = RemoteContext;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

impl std::ops::DerefMut for RemoteTarget {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.context
    }
}

impl RemoteTarget {
    /// Creates a new remote target wrapping the given remote context.
    pub fn new(context: RemoteContext) -> Self {
        Self {
            context,
            workspace_cache: RemoteWorkspaceCache::new(),
        }
    }

    /// Creates a new remote target wrapping the given remote context and shared workspace cache.
    pub fn with_cache(context: RemoteContext, workspace_cache: RemoteWorkspaceCache) -> Self {
        Self {
            context,
            workspace_cache,
        }
    }

    /// Returns `true` if the given cwd's remote workspace load is settled and cached.
    pub async fn is_workspace_cached(&self, current_cwd: &str) -> bool {
        self.workspace_cache.is_cached(current_cwd).await
    }

    /// Marks `cwd` as having a settled remote workspace load in the cache.
    pub async fn mark_workspace_cached(&self, cwd: String) {
        self.workspace_cache.mark_cached(cwd).await;
    }

    /// Clears any cached remote workspace state.
    pub async fn invalidate_workspace_cache(&self) {
        self.workspace_cache.invalidate().await;
    }
}

impl From<RemoteContext> for RemoteTarget {
    fn from(context: RemoteContext) -> Self {
        Self::new(context)
    }
}

/// Execution target environment for commands and completions (local host or remote session).
#[derive(Clone, Debug, Default)]
pub enum ExecutionTarget {
    /// Local machine execution target (default).
    #[default]
    Local,
    /// Remote execution target bound to an active [`RemoteTarget`].
    Remote(Box<RemoteTarget>),
}

impl ExecutionTarget {
    /// Creates a new remote execution target from a [`RemoteTarget`] or [`RemoteContext`].
    pub fn remote(target: impl Into<RemoteTarget>) -> Self {
        Self::Remote(Box::new(target.into()))
    }
}

impl From<Option<RemoteContext>> for ExecutionTarget {
    fn from(opt: Option<RemoteContext>) -> Self {
        match opt {
            Some(ctx) => Self::remote(ctx),
            None => Self::Local,
        }
    }
}

impl From<RemoteContext> for ExecutionTarget {
    fn from(ctx: RemoteContext) -> Self {
        Self::remote(ctx)
    }
}

impl From<RemoteTarget> for ExecutionTarget {
    fn from(target: RemoteTarget) -> Self {
        Self::Remote(Box::new(target))
    }
}

impl ExecutionTarget {
    /// Returns the active execution target scope.
    pub fn scope(&self) -> TargetScope {
        match self {
            Self::Local => TargetScope::Local,
            Self::Remote(target) => target.target_scope(),
        }
    }

    /// Returns the active working directory (`cwd` if in a remote session, otherwise local `get_working_dir()`).
    pub fn cwd(&self) -> &str {
        match self {
            Self::Local => get_working_dir(),
            Self::Remote(target) => target.cwd(),
        }
    }

    /// Formats an environment variable name according to the target shell syntax (remote or local).
    pub fn format_env_var(&self, var: &str) -> String {
        match self {
            Self::Local => format_env_var(var),
            Self::Remote(target) => target.format_env_var(var),
        }
    }

    /// Returns `true` if this execution target reads variables from the local environment.
    pub fn reads_local_env(&self) -> bool {
        match self {
            Self::Local => true,
            Self::Remote(_) => false,
        }
    }

    /// Returns a reference to the active [`RemoteContext`], if target is remote.
    pub fn remote_context(&self) -> Option<&RemoteContext> {
        match self {
            Self::Local => None,
            Self::Remote(target) => Some(&target.context),
        }
    }

    /// Returns a mutable reference to the active [`RemoteContext`], if target is remote.
    pub fn remote_context_mut(&mut self) -> Option<&mut RemoteContext> {
        match self {
            Self::Local => None,
            Self::Remote(target) => Some(&mut target.context),
        }
    }

    /// Returns a reference to the active [`RemoteTarget`], if target is remote.
    pub fn remote_target(&self) -> Option<&RemoteTarget> {
        match self {
            Self::Local => None,
            Self::Remote(target) => Some(target),
        }
    }

    /// Returns a mutable reference to the active [`RemoteTarget`], if target is remote.
    pub fn remote_target_mut(&mut self) -> Option<&mut RemoteTarget> {
        match self {
            Self::Local => None,
            Self::Remote(target) => Some(target),
        }
    }

    /// Returns `true` if this target represents a remote session.
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    /// Returns `true` if this target represents the local environment.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Executes a command in the target environment (local or remote), capturing its combined output and exit status.
    pub async fn capture(&self, command: &str, cancellation_token: CancellationToken) -> Result<CapturedCommandOutput> {
        match self {
            Self::Remote(target) => {
                if cancellation_token.is_cancelled() {
                    return Ok(CapturedCommandOutput::cancelled());
                }
                match target.execute_capture(command, cancellation_token.clone()).await {
                    Ok(capture) => {
                        let cancelled = cancellation_token.is_cancelled();
                        let status_str = format!("exit code: {}", capture.status);
                        Ok(CapturedCommandOutput {
                            status_code: Some(capture.status),
                            status_str,
                            output: capture.output,
                            cancelled,
                        })
                    }
                    Err(err) => {
                        if cancellation_token.is_cancelled() {
                            Ok(CapturedCommandOutput::cancelled())
                        } else {
                            Err(err)
                        }
                    }
                }
            }
            Self::Local => {
                let (status, output, terminated_by_ctrl_c) =
                    execute_shell_command_capture(command, true, cancellation_token).await?;
                let status_code = if status.success() { Some(0) } else { status.code() };
                let status_str = status.to_string();
                Ok(CapturedCommandOutput {
                    status_code,
                    status_str,
                    output,
                    cancelled: terminated_by_ctrl_c,
                })
            }
        }
    }

    /// Executes a command in the target environment (local or remote) and returns its stdout.
    ///
    /// # Errors
    /// Non-zero exit code:
    /// - For `Local`, returns `AppError::Unexpected` with the command's stderr, as local process failures represent
    ///   system command execution errors without an assigned user-facing code.
    /// - For `Remote`, returns `AppError::UserFacing(UserFacingError::RemoteSessionFailed)` via the underlying
    ///   `RemoteExecutor`, reflecting the remote REPL transport error category.
    pub async fn stdout(&self, command: &str) -> Result<String> {
        match self {
            Self::Remote(target) => target.execute_command(command).await,
            Self::Local => {
                let mut cmd = prepare_command_execution(command, false, false)?;
                let output = cmd.output().await?;
                if output.status.success() {
                    Ok(decode_output(&output.stdout).into_owned())
                } else {
                    let stderr = decode_output(&output.stderr);
                    Err(crate::errors::AppError::Unexpected(color_eyre::eyre::eyre!("{stderr}")))
                }
            }
        }
    }

    /// Returns the OS and shell context summary formatted for AI prompts.
    pub fn shell_environment_summary(&self, root_cmd: Option<&str>) -> String {
        match self {
            Self::Remote(target) => {
                let os_info = target.os_info();
                let effective_shell = target.effective_shell();
                let shell_name = effective_shell.name();
                format!("### Context:\n- OS: {os_info}\n- Shell: {shell_name}\n")
            }
            Self::Local => {
                let shell_info = get_shell_info();
                let os_info = get_os_info();
                let shell_name = match &shell_info.kind {
                    ShellType::Cmd => "CMD",
                    ShellType::WindowsPowerShell => "PowerShell",
                    ShellType::PowerShellCore => "PowerShell",
                    ShellType::Bash => "bash",
                    ShellType::Sh => "sh",
                    ShellType::Fish => "fish",
                    ShellType::Zsh => "zsh",
                    ShellType::Nushell => "NuShell",
                    ShellType::Other(name) => name,
                };
                format!(
                    "### Context:\n- OS: {os_info}\n- Shell: {}{}\n",
                    shell_info
                        .version
                        .as_ref()
                        .map(|version| {
                            if version.to_lowercase().contains(&shell_name.to_lowercase()) {
                                version.clone()
                            } else {
                                format!("{}, {}", shell_name, version)
                            }
                        })
                        .unwrap_or_else(|| shell_name.to_string()),
                    root_cmd
                        .and_then(get_executable_version)
                        .map(|v| format!("\n- {v}"))
                        .unwrap_or_default(),
                )
            }
        }
    }

    /// Returns the working directory context (directory tree locally, cwd info remotely) for AI prompts.
    pub async fn working_dir_summary(&self) -> String {
        match self {
            Self::Remote(target) => format!("Current working directory: {}\n", target.cwd()),
            Self::Local => tokio::task::spawn_blocking(|| {
                generate_working_dir_tree(WD_MAX_DEPTH, WD_ENTRY_LIMIT).unwrap_or_default()
            })
            .await
            .unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{CommandCapture, RemoteShell, testing::RecordingExecutor};

    #[test]
    fn test_execution_target_local_properties() {
        let target = ExecutionTarget::Local;
        assert_eq!(target.scope(), TargetScope::Local);
        assert_eq!(target.cwd(), get_working_dir());
        assert!(target.reads_local_env());
        assert!(target.is_local());
        assert!(!target.is_remote());
        assert!(target.remote_context().is_none());
        assert_eq!(target.format_env_var("TEST_VAR"), format_env_var("TEST_VAR"));

        let os_summary = target.shell_environment_summary(None);
        assert!(os_summary.contains("### Context:\n- OS:"));
        assert!(os_summary.contains("- Shell:"));
    }

    #[tokio::test]
    async fn test_execution_target_remote_properties() {
        let mut ctx = RemoteContext::mock("testuser@remote-box:2222");
        ctx.set_cwd("/custom/remote/path".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Fish));
        ctx.set_os(Some("Alpine Linux 3.18".to_string()));

        let target = ExecutionTarget::remote(ctx);
        assert_eq!(
            target.scope(),
            TargetScope::Ssh("testuser@remote-box:2222".try_into().unwrap())
        );
        assert_eq!(target.cwd(), "/custom/remote/path");
        assert!(!target.reads_local_env());
        assert!(!target.is_local());
        assert!(target.is_remote());
        assert!(target.remote_context().is_some());
        assert_eq!(target.format_env_var("MY_VAR"), "$MY_VAR");

        let os_summary = target.shell_environment_summary(None);
        assert!(os_summary.contains("Alpine Linux 3.18"));
        assert!(os_summary.contains("Shell: fish"));

        let wd_summary = target.working_dir_summary().await;
        assert_eq!(wd_summary, "Current working directory: /custom/remote/path\n");
    }

    #[tokio::test]
    async fn test_captured_command_output_is_success() {
        let success = CapturedCommandOutput {
            status_code: Some(0),
            status_str: "exit code: 0".to_string(),
            output: "ok".to_string(),
            cancelled: false,
        };
        assert!(success.is_success());

        let failure = CapturedCommandOutput {
            status_code: Some(1),
            status_str: "exit code: 1".to_string(),
            output: "error".to_string(),
            cancelled: false,
        };
        assert!(!failure.is_success());

        let cancelled = CapturedCommandOutput::cancelled();
        assert!(!cancelled.is_success());
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.status_str, "cancelled");
    }

    #[tokio::test]
    async fn test_execution_target_remote_capture_and_stdout() {
        use std::sync::Arc;

        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            Ok(CommandCapture::new(0, format!("captured: {command}\n")))
        }));

        let mut ctx = RemoteContext::mock("user@host:22").with_executor(executor.clone());
        ctx.set_cwd("/var/app".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let target = ExecutionTarget::remote(ctx);

        // Test capture success
        let token = CancellationToken::new();
        let capture = target.capture("uptime", token).await.unwrap();
        assert!(capture.is_success());
        assert!(!capture.cancelled);
        assert_eq!(capture.status_code, Some(0));
        assert!(capture.output.contains("uptime"));

        // Test stdout success
        let out = target.stdout("whoami").await.unwrap();
        assert!(out.contains("whoami"));

        // Verify commands were wrapped and recorded
        let recorded = executor.recorded_commands().await;
        assert_eq!(recorded.len(), 2);
        assert!(recorded[0].contains("uptime"));
        assert!(recorded[1].contains("whoami"));

        // Test cancelled capture before execution
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let cancelled_capture = target.capture("echo skipped", cancelled_token).await.unwrap();
        assert!(cancelled_capture.cancelled);
        assert!(!cancelled_capture.is_success());
        assert_eq!(cancelled_capture.status_str, "cancelled");

        // Test stdout failure on remote non-zero exit
        executor.fail_next();
        let err = target.stdout("failing_cmd").await.unwrap_err();
        match err {
            crate::errors::AppError::UserFacing(crate::errors::UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains("exit code 1"));
            }
            other => panic!("Expected RemoteSessionFailed user facing error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_execution_target_local_capture_and_stdout() {
        let target = ExecutionTarget::Local;

        // Local capture success
        let token = CancellationToken::new();
        let capture = target.capture("echo local_target_test", token).await.unwrap();
        assert!(capture.is_success());
        assert!(!capture.cancelled);
        assert!(capture.output.contains("local_target_test"));

        // Local capture cancelled
        let cancelled_token = CancellationToken::new();
        cancelled_token.cancel();
        let cancelled_capture = target
            .capture("echo should_be_cancelled", cancelled_token)
            .await
            .unwrap();
        assert!(cancelled_capture.cancelled);
        assert!(!cancelled_capture.is_success());

        // Local stdout success
        let out = target.stdout("echo local_stdout_test").await.unwrap();
        assert!(out.contains("local_stdout_test"));
    }

    #[tokio::test]
    async fn test_remote_target_workspace_cache() {
        let ctx = RemoteContext::mock("test@host");
        let target = RemoteTarget::new(ctx);

        assert!(!target.is_workspace_cached("/srv/app").await);
        target.mark_workspace_cached("/srv/app".to_string()).await;
        assert!(target.is_workspace_cached("/srv/app").await);
        assert!(!target.is_workspace_cached("/srv/other").await);

        target.mark_workspace_cached("/srv/other".to_string()).await;
        assert!(target.is_workspace_cached("/srv/other").await);
        assert!(!target.is_workspace_cached("/srv/app").await);

        target.invalidate_workspace_cache().await;
        assert!(!target.is_workspace_cached("/srv/other").await);
    }
}
