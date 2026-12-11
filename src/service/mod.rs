#[cfg(feature = "tldr")]
use std::path::PathBuf;
use std::{
    env,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use semver::Version;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

/// The timeout for GitHub related requests
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The interval for fetching new versions and releases
pub(super) const FETCH_INTERVAL: chrono::Duration = chrono::Duration::hours(16);

/// The current version of the application
#[expect(
    clippy::expect_used,
    reason = "CARGO_PKG_VERSION is guaranteed to be valid SemVer by cargo"
)]
pub(crate) static CURRENT_VERSION: LazyLock<Version> =
    LazyLock::new(|| Version::parse(env!("CARGO_PKG_VERSION")).expect("valid version"));

use crate::{
    config::{AiConfig, SearchTuning},
    errors::Result,
    model::TargetScope,
    remote::RemoteContext,
    storage::SqliteStorage,
};

mod ai;
mod command;
mod completion;
mod export;
mod import;
mod release;
mod target;
mod trust;
mod variable;
mod version;
mod workspace;

#[cfg(feature = "tldr")]
mod tldr;

pub use ai::AiFixProgress;
pub use completion::{FORBIDDEN_COMPLETION_ROOT_CMD_CHARS, FORBIDDEN_COMPLETION_VARIABLE_CHARS};
pub use target::{CapturedCommandOutput, ExecutionTarget, RemoteTarget};
#[cfg(feature = "tldr")]
pub use tldr::{RepoStatus, TldrFetchProgress};
pub use trust::{PendingWorkspaceTrust, TrustDecision};
pub use workspace::RemoteWorkspaceCache;
#[cfg(test)]
pub(crate) use workspace::{WorkspaceLocation, find_workspace_locations};
pub(crate) use workspace::{
    collect_intellishell_files_from_location, collect_remote_workspace_files, parse_remote_workspace_dir,
};

/// Service for managing user commands in IntelliShell
#[derive(Clone)]
pub struct IntelliShellService {
    check_updates: bool,
    storage: SqliteStorage,
    tuning: SearchTuning,
    ai: AiConfig,
    target: ExecutionTarget,
    #[cfg(feature = "tldr")]
    tldr_repo_path: PathBuf,
    version_check_state: Arc<Mutex<version::VersionCheckState>>,
}

impl IntelliShellService {
    /// Creates a new instance of `IntelliShellService`
    pub fn new(
        storage: SqliteStorage,
        tuning: SearchTuning,
        ai: AiConfig,
        data_dir: impl AsRef<Path>,
        check_updates: bool,
    ) -> Self {
        Self {
            check_updates,
            storage,
            tuning,
            ai,
            target: ExecutionTarget::Local,
            #[cfg(feature = "tldr")]
            tldr_repo_path: data_dir.as_ref().join("tldr"),
            version_check_state: Arc::new(Mutex::new(version::VersionCheckState::NotStarted)),
        }
    }

    /// Returns the active execution target
    pub fn target(&self) -> &ExecutionTarget {
        &self.target
    }

    /// Sets the execution target
    pub fn with_target(mut self, target: ExecutionTarget) -> Self {
        self.target = target;
        self
    }

    /// Returns a copy of `IntelliShellService` configured with an optional remote context
    pub fn with_remote_context(self, remote_context: Option<RemoteContext>) -> Self {
        self.with_target(remote_context.into())
    }

    /// Returns a copy of `IntelliShellService` configured with an explicit [`RemoteTarget`].
    pub fn with_remote_target(self, target: RemoteTarget) -> Self {
        self.with_target(ExecutionTarget::Remote(Box::new(target)))
    }

    /// Returns `true` if this service is executing against an active remote session.
    pub fn is_remote(&self) -> bool {
        self.target.remote_context().is_some()
    }

    /// Returns a reference to the active remote context, if present
    pub fn remote_context(&self) -> Option<&RemoteContext> {
        self.target.remote_context()
    }

    /// Returns the active remote destination string, if running inside a remote REPL session
    pub fn remote_destination(&self) -> Option<&str> {
        self.target.remote_context().map(|c| c.destination())
    }

    /// Returns the active execution target scope
    pub fn target_scope(&self) -> TargetScope {
        self.target.scope()
    }

    /// Returns the active working directory (target `cwd` if in a remote session, otherwise host `get_working_dir()`)
    pub fn current_working_dir(&self) -> &str {
        self.target.cwd()
    }

    /// Executes a command in the target environment (local or remote), capturing its combined output and exit status.
    #[instrument(skip(self, cancellation_token))]
    pub async fn execute_command_capture(
        &self,
        command: &str,
        cancellation_token: CancellationToken,
    ) -> Result<CapturedCommandOutput> {
        self.target.capture(command, cancellation_token).await
    }

    /// Executes a command in the target environment (local or remote) and returns its stdout.
    ///
    /// # Errors
    /// Non-zero exit code:
    /// - For `Local`, returns `AppError::Unexpected` with the command's stderr, as local process failures represent
    ///   system command execution errors without an assigned user-facing code.
    /// - For `Remote`, returns `AppError::UserFacing(UserFacingError::RemoteSessionFailed)` via the underlying
    ///   `RemoteExecutor`, reflecting the remote REPL transport error category.
    #[instrument(skip(self))]
    pub async fn execute_command_stdout(&self, command: &str) -> Result<String> {
        self.target.stdout(command).await
    }

    #[cfg(debug_assertions)]
    pub async fn query(&self, sql: String) -> crate::errors::Result<String> {
        self.storage.query(sql).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::remote::RemoteContext;

    async fn create_test_service() -> IntelliShellService {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        IntelliShellService::new(
            storage,
            SearchTuning::default(),
            AiConfig {
                enabled: false,
                models: Default::default(),
                catalog: Default::default(),
                prompts: Default::default(),
            },
            PathBuf::from("/tmp"),
            false,
        )
    }

    #[tokio::test]
    async fn test_execute_command_capture_local_success_and_failure() {
        let service = create_test_service().await;
        let token = CancellationToken::new();

        let res = service
            .execute_command_capture("echo test_capture", token.clone())
            .await
            .unwrap();
        assert!(res.is_success());
        assert!(!res.cancelled);
        assert!(res.output.contains("test_capture"));

        let fail_res = service.execute_command_capture("exit 42", token.clone()).await.unwrap();
        assert!(!fail_res.is_success());
        assert!(!fail_res.cancelled);
        assert_eq!(fail_res.status_code, Some(42));
    }

    #[tokio::test]
    async fn test_execute_command_capture_cancellation() {
        let service = create_test_service().await;
        let token = CancellationToken::new();
        token.cancel();

        let res = service.execute_command_capture("echo cancelled", token).await.unwrap();
        assert!(res.cancelled);
        assert!(!res.is_success());
    }

    #[tokio::test]
    async fn test_execute_command_stdout_local_and_remote() {
        use crate::remote::testing::RecordingExecutor;

        let service = create_test_service().await;
        let local_out = service.execute_command_stdout("echo hello_local").await.unwrap();
        assert!(local_out.contains("hello_local"));

        let executor = Arc::new(RecordingExecutor::new().with_default_output("hello_remote\n"));
        let ctx = RemoteContext::try_new("user@box:22", executor).unwrap();

        let remote_service = service.with_remote_context(Some(ctx));
        let remote_out = remote_service.execute_command_stdout("echo remote").await.unwrap();
        assert_eq!(remote_out, "hello_remote\n");
    }
}
