//! Remote execution context and environment metadata.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::super::shell::RemoteShell;
use crate::{
    errors::{AppError, UserFacingError},
    model::{SshDestination, TargetScope},
};

/// Kind of path observed on the remote filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemotePathKind {
    Dir,
    File,
    Missing,
}

/// Captured result of a remote command execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandCapture {
    pub status: i32,
    pub output: String,
}

impl CommandCapture {
    pub const fn new(status: i32, output: String) -> Self {
        Self { status, output }
    }

    pub const fn success(&self) -> bool {
        self.status == 0
    }
}

/// Trait for executing background non-interactive commands in the remote environment.
#[async_trait]
pub trait RemoteExecutor: Send + Sync {
    /// Executes a remote command and returns its standard output text if successful.
    async fn execute(&self, command: &str) -> crate::errors::Result<String> {
        let capture = self.execute_capture(command, CancellationToken::new()).await?;
        if capture.status == 0 {
            Ok(capture.output)
        } else {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                "Remote command failed (exit code {}): {}",
                capture.status, capture.output
            ))))
        }
    }

    /// Executes a remote command and captures both the exit status code and combined output.
    async fn execute_capture(
        &self,
        command: &str,
        cancellation_token: CancellationToken,
    ) -> crate::errors::Result<CommandCapture>;
}

/// A no-op remote executor for tests and offline contexts.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopRemoteExecutor;

#[async_trait]
impl RemoteExecutor for NoopRemoteExecutor {
    async fn execute_capture(
        &self,
        _command: &str,
        _cancellation_token: CancellationToken,
    ) -> crate::errors::Result<CommandCapture> {
        Ok(CommandCapture {
            status: 0,
            output: String::new(),
        })
    }
}

/// Context describing an active remote execution environment
#[derive(Clone)]
pub struct RemoteContext {
    destination: SshDestination,
    prompt_host: Option<String>,
    prompt_user: Option<String>,
    cwd: String,
    home: Option<String>,
    os: Option<String>,
    remote_shell: Option<RemoteShell>,
    executor: Arc<dyn RemoteExecutor>,
}

impl RemoteContext {
    /// Constructs a new `RemoteContext` with a strongly typed destination and executor.
    pub fn new(destination: SshDestination, executor: Arc<dyn RemoteExecutor>) -> Self {
        Self {
            destination,
            prompt_host: None,
            prompt_user: None,
            cwd: String::new(),
            home: None,
            os: None,
            remote_shell: None,
            executor,
        }
    }

    /// Fallible constructor parsing a loose destination into a strongly typed `RemoteContext`.
    pub fn try_new(
        destination: impl TryInto<SshDestination, Error: std::fmt::Display>,
        executor: Arc<dyn RemoteExecutor>,
    ) -> crate::errors::Result<Self> {
        let dest = destination.try_into().map_err(|e| {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                "invalid SSH destination: {e}"
            )))
        })?;
        Ok(Self::new(dest, executor))
    }

    /// Constructs an offline `RemoteContext` with a `NoopRemoteExecutor` (which returns exit status 0 with empty
    /// output).
    pub fn offline(destination: impl Into<SshDestination>) -> Self {
        Self::new(destination.into(), Arc::new(NoopRemoteExecutor))
    }

    /// Constructs a test/mock `RemoteContext` with a `NoopRemoteExecutor`.
    #[cfg(test)]
    #[track_caller]
    pub fn mock(destination: impl TryInto<SshDestination, Error: std::fmt::Display>) -> Self {
        let dest = destination
            .try_into()
            .unwrap_or_else(|e| panic!("invalid SSH destination: {e}"));
        Self::new(dest, Arc::new(NoopRemoteExecutor))
    }

    pub fn with_executor(mut self, executor: Arc<dyn RemoteExecutor>) -> Self {
        self.executor = executor;
        self
    }

    pub fn destination(&self) -> &str {
        self.destination.host()
    }

    pub fn canonical_destination(&self) -> String {
        self.destination.to_string()
    }

    pub fn target_scope(&self) -> TargetScope {
        TargetScope::Ssh(self.destination.clone())
    }

    /// Returns the remote prompt display username if discovered during handshake,
    /// falling back to the configured connection destination user if specified.
    pub fn user(&self) -> Option<&str> {
        self.prompt_user.as_deref().or_else(|| self.destination.user())
    }

    /// Sets the discovered remote prompt display username without mutating the connection destination.
    pub fn set_prompt_user(&mut self, prompt_user: String) {
        self.prompt_user = Some(prompt_user);
    }

    /// Returns the remote prompt display hostname if discovered during handshake,
    /// falling back to the configured connection destination host.
    pub fn host(&self) -> &str {
        self.prompt_host.as_deref().unwrap_or(self.destination.host())
    }

    /// Sets the discovered remote prompt display hostname without mutating the connection destination.
    pub fn set_prompt_host(&mut self, prompt_host: String) {
        self.prompt_host = Some(prompt_host);
    }

    pub fn port(&self) -> Option<u16> {
        self.destination.port()
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn home(&self) -> Option<&str> {
        self.home.as_deref()
    }

    /// Returns the working directory formatted for prompt display, shortening the remote
    /// home directory (`home` when discovered, or `/home/<user>`, `/Users/<user>`, `/root` for `root`,
    /// or Windows `<Drive>:\Users\<user>` as a fallback) to `~`.
    pub fn display_cwd(&self) -> std::borrow::Cow<'_, str> {
        if let Some(home) = self
            .home
            .as_deref()
            .map(|h| h.trim_end_matches(['/', '\\']))
            .filter(|h| !h.is_empty())
        {
            if self.cwd == home {
                return std::borrow::Cow::Borrowed("~");
            }
            if let Some(rest) = self.cwd.strip_prefix(home)
                && (rest.starts_with('/') || rest.starts_with('\\'))
            {
                return std::borrow::Cow::Owned(format!("~{rest}"));
            }
            return std::borrow::Cow::Borrowed(&self.cwd);
        }

        if let Some(user) = self.user()
            && !user.is_empty()
        {
            let check_home = |home: &str| -> Option<std::borrow::Cow<'_, str>> {
                if self.cwd == home {
                    Some(std::borrow::Cow::Borrowed("~"))
                } else if let Some(rest) = self.cwd.strip_prefix(home) {
                    rest.starts_with('/')
                        .then(|| std::borrow::Cow::Owned(format!("~{rest}")))
                } else {
                    None
                }
            };

            if user == "root" {
                if let Some(shortened) = check_home("/root").or_else(|| check_home("/Users/root")) {
                    return shortened;
                }
            } else {
                for prefix in ["/home/", "/Users/"] {
                    if let Some(rest) = self.cwd.strip_prefix(prefix) {
                        if rest == user {
                            return std::borrow::Cow::Borrowed("~");
                        }
                        if let Some(sub) = rest.strip_prefix(user)
                            && sub.starts_with('/')
                        {
                            return std::borrow::Cow::Owned(format!("~{sub}"));
                        }
                    }
                }
            }

            // Windows home directory: `<Drive>:\Users\<user>` (case-insensitive).
            // Strip any `DOMAIN\` or `COMPUTER\` prefix produced by Windows `whoami`.
            let win_user = user.rsplit('\\').next().unwrap_or(user);
            let bytes = self.cwd.as_bytes();
            if !win_user.is_empty()
                && bytes.len() >= 9
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
                && bytes[3..9].eq_ignore_ascii_case(b"Users\\")
            {
                let rest = &self.cwd[9..];
                let (dir_user, sub) = match rest.find('\\') {
                    Some(idx) => (&rest[..idx], &rest[idx..]),
                    None => (rest, ""),
                };
                if dir_user.eq_ignore_ascii_case(win_user) {
                    return if sub.is_empty() {
                        std::borrow::Cow::Borrowed("~")
                    } else {
                        std::borrow::Cow::Owned(format!("~{sub}"))
                    };
                }
            }
        }
        std::borrow::Cow::Borrowed(&self.cwd)
    }

    pub fn set_cwd(&mut self, cwd: String) {
        self.cwd = cwd;
    }

    pub fn set_home(&mut self, home: Option<String>) {
        self.home = home.filter(|h| !h.trim().is_empty());
    }

    pub fn remote_shell(&self) -> Option<&RemoteShell> {
        self.remote_shell.as_ref()
    }

    pub fn set_remote_shell(&mut self, shell: Option<RemoteShell>) {
        self.remote_shell = shell;
    }

    /// Returns the effective remote shell, falling back to a POSIX `sh` shell
    /// if shell detection has not run or could not determine the shell.
    pub fn effective_shell(&self) -> RemoteShell {
        self.remote_shell
            .clone()
            .unwrap_or_else(|| RemoteShell::Unknown("sh".to_string()))
    }

    pub fn os(&self) -> Option<&str> {
        self.os.as_deref()
    }

    pub fn set_os(&mut self, os: Option<String>) {
        self.os = os;
    }

    pub fn executor(&self) -> &Arc<dyn RemoteExecutor> {
        &self.executor
    }

    pub fn os_info(&self) -> String {
        if let Some(ref os) = self.os {
            os.clone()
        } else {
            self.effective_shell().os_family().to_string()
        }
    }

    /// Formats an environment variable name according to the remote shell syntax
    pub fn format_env_var(&self, var: &str) -> String {
        self.effective_shell().format_env_var(var)
    }

    /// Wraps a command for execution in the remote environment, formatting it for
    /// the effective shell and working directory.
    pub fn wrap_command(&self, command: &str) -> String {
        let shell = self.effective_shell();
        let formatted_cmd = shell.format_multiplex_command(&self.cwd, command);
        shell.wrap_for_remote_exec(&formatted_cmd)
    }

    pub async fn execute_command(&self, command: &str) -> crate::errors::Result<String> {
        let wrapped_cmd = self.wrap_command(command);
        self.executor.execute(&wrapped_cmd).await
    }

    pub async fn execute_capture(
        &self,
        command: &str,
        cancellation_token: CancellationToken,
    ) -> crate::errors::Result<CommandCapture> {
        let wrapped_cmd = self.wrap_command(command);
        self.executor.execute_capture(&wrapped_cmd, cancellation_token).await
    }

    /// Discovers `.intellishell` workspace files on the remote host relative to the current working directory.
    pub async fn discover_workspace_files(&self) -> crate::errors::Result<String> {
        let find_cmd = self.effective_shell().find_workspace_files_script();
        self.execute_command(find_cmd).await
    }

    /// Discovers `.intellishell` files inside a specific `dir` on the remote host.
    pub async fn discover_workspace_files_in(&self, dir: &str) -> crate::errors::Result<String> {
        let find_cmd = self.effective_shell().find_dir_intellishell_files_command(dir);
        self.execute_command(&find_cmd).await
    }

    /// Reads the contents of a file on the remote host.
    pub async fn read_file(&self, path: &str) -> crate::errors::Result<String> {
        let read_cmd = self.effective_shell().read_file_command(path);
        self.execute_command(&read_cmd).await
    }

    /// Checks whether `path` on the remote host is a directory, regular file, or missing.
    pub async fn check_path_kind(&self, path: &str) -> crate::errors::Result<RemotePathKind> {
        let cmd = self.effective_shell().check_path_kind_command(path);
        let output = self.execute_command(&cmd).await?;
        match output.trim() {
            "dir" => Ok(RemotePathKind::Dir),
            "file" => Ok(RemotePathKind::File),
            _ => Ok(RemotePathKind::Missing),
        }
    }
}

impl PartialEq for RemoteContext {
    fn eq(&self, other: &Self) -> bool {
        self.destination == other.destination
            && self.prompt_host == other.prompt_host
            && self.prompt_user == other.prompt_user
            && self.cwd == other.cwd
            && self.os == other.os
            && self.remote_shell == other.remote_shell
    }
}

impl Eq for RemoteContext {}

impl std::fmt::Debug for RemoteContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteContext")
            .field("destination", &self.destination)
            .field("prompt_host", &self.prompt_host)
            .field("prompt_user", &self.prompt_user)
            .field("cwd", &self.cwd)
            .field("os", &self.os)
            .field("remote_shell", &self.remote_shell)
            .finish()
    }
}

#[cfg(test)]
impl From<SshDestination> for RemoteContext {
    fn from(dest: SshDestination) -> Self {
        Self::offline(dest)
    }
}

#[cfg(test)]
impl TryFrom<&str> for RemoteContext {
    type Error = crate::errors::UserFacingError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        let dest = SshDestination::try_from(s)?;
        Ok(Self::offline(dest))
    }
}

#[cfg(test)]
impl TryFrom<String> for RemoteContext {
    type Error = crate::errors::UserFacingError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let dest = SshDestination::try_from(s)?;
        Ok(Self::offline(dest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_scope_canonicalization() {
        let ctx1 = RemoteContext::mock("ubuntu@my-server:22");
        assert_eq!(ctx1.canonical_destination(), "ubuntu@my-server:22");
        assert_eq!(ctx1.target_scope(), TargetScope::ssh("ubuntu@my-server:22").unwrap());

        let ctx2 = RemoteContext::mock("ubuntu@my-server:2222");
        assert_eq!(ctx2.canonical_destination(), "ubuntu@my-server:2222");
        assert_eq!(ctx2.target_scope(), TargetScope::ssh("ubuntu@my-server:2222").unwrap());
    }

    #[test]
    fn test_remote_context_display_cwd_shortens_non_standard_home() {
        let mut ctx = RemoteContext::mock("alice@host:22");
        ctx.set_home(Some("/srv/users/alice/".to_string()));
        ctx.set_cwd("/srv/users/alice".to_string());
        assert_eq!(ctx.display_cwd(), "~");

        ctx.set_cwd("/srv/users/alice/projects".to_string());
        assert_eq!(ctx.display_cwd(), "~/projects");

        ctx.set_cwd("/srv/users/alice2/projects".to_string());
        assert_eq!(ctx.display_cwd(), "/srv/users/alice2/projects");
    }

    #[test]
    fn test_remote_context_display_cwd_shortens_home() {
        let mut ctx = RemoteContext::mock("alice@host:22");
        ctx.set_cwd("/home/alice".to_string());
        assert_eq!(ctx.display_cwd(), "~");

        ctx.set_cwd("/home/alice/projects/intelli-shell".to_string());
        assert_eq!(ctx.display_cwd(), "~/projects/intelli-shell");

        // Must not shorten a sibling prefix like /home/alice2
        ctx.set_cwd("/home/alice2/projects".to_string());
        assert_eq!(ctx.display_cwd(), "/home/alice2/projects");

        // macOS /Users/<user>
        ctx.set_cwd("/Users/alice/work".to_string());
        assert_eq!(ctx.display_cwd(), "~/work");

        // Root user
        let mut root_ctx = RemoteContext::mock("root@host:22");
        root_ctx.set_cwd("/root/.ssh".to_string());
        assert_eq!(root_ctx.display_cwd(), "~/.ssh");

        // When explicit `home` is known, only that home (not `/home/<user>`) shortens to `~`
        let mut custom_home_ctx = RemoteContext::mock("alice@host:22");
        custom_home_ctx.set_home(Some("/srv/custom-home".to_string()));
        custom_home_ctx.set_cwd("/home/alice".to_string());
        assert_eq!(custom_home_ctx.display_cwd(), "/home/alice");
        custom_home_ctx.set_cwd("/srv/custom-home".to_string());
        assert_eq!(custom_home_ctx.display_cwd(), "~");
        custom_home_ctx.set_cwd("/srv/custom-home/app".to_string());
        assert_eq!(custom_home_ctx.display_cwd(), "~/app");
    }

    #[test]
    fn test_remote_context_display_cwd_shortens_windows_home() {
        let mut ctx = RemoteContext::mock("alice@win-host:22");
        ctx.set_cwd(r"C:\Users\alice".to_string());
        assert_eq!(ctx.display_cwd(), "~");

        ctx.set_cwd(r"C:\Users\alice\repo\api".to_string());
        assert_eq!(ctx.display_cwd(), r"~\repo\api");

        // Case-insensitive drive, Users folder, and username; preserve rest casing
        ctx.set_cwd(r"c:\users\ALICE\MyProject".to_string());
        assert_eq!(ctx.display_cwd(), r"~\MyProject");

        // Non-C drive letter
        ctx.set_cwd(r"D:\Users\alice\work".to_string());
        assert_eq!(ctx.display_cwd(), r"~\work");

        // Must not shorten a sibling prefix like C:\Users\alice2
        ctx.set_cwd(r"C:\Users\alice2\repo".to_string());
        assert_eq!(ctx.display_cwd(), r"C:\Users\alice2\repo");

        // Unrelated Windows path
        ctx.set_cwd(r"C:\Windows\System32".to_string());
        assert_eq!(ctx.display_cwd(), r"C:\Windows\System32");

        // Windows `whoami` DOMAIN\user and COMPUTER\user formats
        ctx.set_prompt_user(r"DESKTOP-123\Alice".to_string());
        ctx.set_cwd(r"C:\Users\alice".to_string());
        assert_eq!(ctx.display_cwd(), "~");

        ctx.set_cwd(r"C:\Users\alice\projects".to_string());
        assert_eq!(ctx.display_cwd(), r"~\projects");

        ctx.set_cwd(r"C:\Users\alice2\projects".to_string());
        assert_eq!(ctx.display_cwd(), r"C:\Users\alice2\projects");

        // Malformed trailing backslash user must not shorten anything
        ctx.set_prompt_user(r"DOMAIN\".to_string());
        ctx.set_cwd(r"C:\Users\alice".to_string());
        assert_eq!(ctx.display_cwd(), r"C:\Users\alice");
    }

    #[tokio::test]
    async fn test_execute_remote_command_with_mock_executor() {
        use crate::remote::testing::RecordingExecutor;

        let executor = Arc::new(RecordingExecutor::new().with_default_output("mocked command output\n"));
        let mut context = RemoteContext::new("user@host:22".parse::<SshDestination>().unwrap(), executor.clone());
        context.set_cwd("/remote/dir".to_string());
        context.set_remote_shell(Some(RemoteShell::Bash));

        let out = context.execute_command("ls -la").await.unwrap();
        assert_eq!(out, "mocked command output\n");
        assert_eq!(
            executor.last_command().await.as_deref(),
            Some("bash -c 'cd -- /remote/dir && {\nls -la\n}'")
        );

        let cap = context
            .execute_capture("ls -la", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(cap.status, 0);
        assert_eq!(cap.output, "mocked command output\n");
        assert!(cap.success());
    }

    #[tokio::test]
    async fn test_execute_remote_command_error_model() {
        use crate::remote::testing::RecordingExecutor;

        let executor = Arc::new(RecordingExecutor::with_failure(|| {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                "custom user facing failure".to_string(),
            ))
        }));

        let context = RemoteContext::new("user@host:22".parse::<SshDestination>().unwrap(), executor);
        let res = context.execute_command("bad_cmd").await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert_eq!(msg, "custom user facing failure");
            }
            other => panic!("Expected UserFacing error, got {other:?}"),
        }
    }

    #[test]
    fn test_effective_shell_fallback() {
        let mut ctx = RemoteContext::offline("user@host:22".parse::<SshDestination>().unwrap());
        assert_eq!(ctx.remote_shell(), None);
        assert_eq!(ctx.effective_shell(), RemoteShell::Unknown("sh".to_string()));
        assert_eq!(ctx.os_info(), "Linux/Unix");

        ctx.set_remote_shell(Some(RemoteShell::WindowsPowerShell));
        assert_eq!(ctx.effective_shell(), RemoteShell::WindowsPowerShell);
        assert_eq!(ctx.os_info(), "Windows");

        ctx.set_remote_shell(Some(RemoteShell::Fish));
        assert_eq!(ctx.effective_shell(), RemoteShell::Fish);
        assert_eq!(ctx.os_info(), "Linux/Unix");

        // Custom OS override takes precedence over shell default
        ctx.set_os(Some("Darwin".to_string()));
        assert_eq!(ctx.os_info(), "Darwin");
    }

    #[test]
    fn test_wrap_command_uses_effective_shell() {
        let mut ctx = RemoteContext::offline("user@host:22".parse::<SshDestination>().unwrap());
        ctx.set_cwd("/var/log".to_string());
        // Default fallback to "sh"
        let wrapped = ctx.wrap_command("cat syslog");
        assert_eq!(wrapped, "sh -c 'cd -- /var/log && {\ncat syslog\n}'");

        ctx.set_remote_shell(Some(RemoteShell::Bash));
        let wrapped_bash = ctx.wrap_command("cat syslog");
        assert_eq!(wrapped_bash, "bash -c 'cd -- /var/log && {\ncat syslog\n}'");
    }

    #[test]
    fn test_non_panicking_constructors() {
        let invalid_dest = "not-a-valid-ssh-uri:0";
        let res = RemoteContext::try_new(invalid_dest, Arc::new(NoopRemoteExecutor));
        assert!(res.is_err(), "Invalid destination should fail cleanly");
    }
}
