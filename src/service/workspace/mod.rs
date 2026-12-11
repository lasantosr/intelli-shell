//! Workspace file discovery and management for local and remote environments.

mod local;
mod remote;

use std::{env, sync::Arc};

pub(crate) use local::collect_intellishell_files_from_location;
#[cfg(test)]
pub(crate) use local::{WorkspaceLocation, find_workspace_locations};
pub(crate) use remote::{collect_remote_workspace_files, parse_remote_workspace_dir};
use tracing::instrument;

use crate::{
    errors::Result,
    model::{Command, VariableCompletion},
    service::{ExecutionTarget, IntelliShellService, PendingWorkspaceTrust, trust::WorkspaceTrustResolution},
};

/// Thread-safe cache of the remote workspace current working directory whose trust/load state is settled.
#[derive(Clone, Default, Debug)]
pub struct RemoteWorkspaceCache {
    loaded_cwd: Arc<tokio::sync::Mutex<Option<String>>>,
}

impl RemoteWorkspaceCache {
    /// Constructs a new empty remote workspace cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `current_cwd` already has a settled remote workspace load cached.
    pub async fn is_cached(&self, current_cwd: &str) -> bool {
        let lock = self.loaded_cwd.lock().await;
        lock.as_deref() == Some(current_cwd)
    }

    /// Marks `cwd` as having a settled remote workspace load.
    pub async fn mark_cached(&self, cwd: String) {
        let mut lock = self.loaded_cwd.lock().await;
        *lock = Some(cwd);
    }

    /// Clears any cached remote workspace state.
    pub async fn invalidate(&self) {
        let mut lock = self.loaded_cwd.lock().await;
        *lock = None;
    }
}

pub(super) enum TrustOutcome {
    Settled,
    Pending(PendingWorkspaceTrust),
    SkippedUntrusted,
}

impl IntelliShellService {
    /// Loads workspace commands and completions from `.intellishell` files using a built-in search hierarchy.
    ///
    /// Search order:
    /// 1. Workspace hierarchy: searches upward from current working directory until `.git` or filesystem root
    /// 2. Home directory: `~/.intellishell` (file or directory, implicitly trusted and global scope)
    /// 3. System-wide: `/etc/.intellishell` (Unix) or `C:\ProgramData\.intellishell` (Windows, implicitly trusted and
    ///    global scope)
    ///
    /// Static commands from all discovered workspace files are always loaded. Completions from non-global workspace
    /// files are gated by trust policy (`trusted_paths`, SQLite `workspace_trust`, or interactive prompt) and scoped
    /// to commands originating from that exact `.intellishell` file or directory.
    ///
    /// When `interactive` is `false`, untrusted completions are skipped and logged as a warning (fail-closed).
    /// When `interactive` is `true`, returns any `PendingWorkspaceTrust` prompts requiring user confirmation.
    #[instrument(skip_all)]
    pub async fn load_workspace_items(
        &self,
        trusted_paths: &[String],
        interactive: bool,
    ) -> Result<Vec<PendingWorkspaceTrust>> {
        if !env::var("INTELLI_SKIP_WORKSPACE")
            .map(|v| v != "1" && v.to_lowercase() != "true")
            .unwrap_or(true)
        {
            tracing::info!("Skipping workspace load due to INTELLI_SKIP_WORKSPACE");
            return Ok(Vec::new());
        }

        match &self.target {
            ExecutionTarget::Remote(remote_target) => {
                if remote_target.is_workspace_cached(remote_target.cwd()).await {
                    return Ok(Vec::new());
                }
                remote_target.invalidate_workspace_cache().await;
                self.storage.clear_workspace_storage().await?;
                match self
                    .load_remote_workspace_items(&remote_target.context, trusted_paths, interactive)
                    .await?
                {
                    Some(outcome) => {
                        if outcome.pending.is_empty() && !outcome.has_untrusted_skipped {
                            remote_target
                                .mark_workspace_cached(remote_target.cwd().to_string())
                                .await;
                        }
                        Ok(outcome.pending)
                    }
                    None => Ok(Vec::new()),
                }
            }
            ExecutionTarget::Local => self.load_local_workspace_items(trusted_paths, interactive).await,
        }
    }

    pub(super) async fn import_workspace_commands_for_location(
        &self,
        commands: Vec<Command>,
        scoped_workspace_path: Option<String>,
        display_label: &str,
    ) -> Result<()> {
        match self
            .storage
            .import_workspace_commands(commands, scoped_workspace_path)
            .await
        {
            Ok(stats) => {
                tracing::info!(
                    "Loaded {} commands from workspace {display_label}",
                    stats.commands_imported,
                );
                Ok(())
            }
            Err(err) => {
                tracing::error!("Failed to load workspace commands from {display_label}");
                Err(err)
            }
        }
    }

    pub(super) async fn import_global_workspace_completions(
        &self,
        completions: Vec<VariableCompletion>,
        display_label: &str,
    ) -> Result<()> {
        let stats = self.storage.import_workspace_completions(completions, None).await?;
        tracing::info!(
            "Loaded {} global completions from {display_label}",
            stats.completions_imported,
        );
        Ok(())
    }

    pub(super) async fn apply_workspace_trust_resolution(
        &self,
        resolution: WorkspaceTrustResolution,
        scoped_workspace_path: Option<String>,
        display_label: &str,
        interactive: bool,
    ) -> Result<TrustOutcome> {
        match resolution {
            WorkspaceTrustResolution::Trusted(trusted_completions) => {
                let stats = self
                    .storage
                    .import_workspace_completions(trusted_completions, scoped_workspace_path)
                    .await?;
                tracing::info!(
                    "Loaded {} completions from trusted workspace {display_label}",
                    stats.completions_imported,
                );
                Ok(TrustOutcome::Settled)
            }
            WorkspaceTrustResolution::Denied => {
                tracing::debug!("Silently skipping completions from denied workspace {display_label}");
                Ok(TrustOutcome::Settled)
            }
            WorkspaceTrustResolution::NeedsPrompt(pending) => {
                if interactive {
                    Ok(TrustOutcome::Pending(pending))
                } else {
                    tracing::warn!(
                        "Skipping untrusted workspace completions in {} (run `intelli-shell trust allow` to trust)",
                        pending.workspace_path
                    );
                    Ok(TrustOutcome::SkippedUntrusted)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_remote_workspace_cache_lifecycle() {
        let cache = RemoteWorkspaceCache::new();
        assert!(!cache.is_cached("/home/user").await);
        cache.mark_cached("/home/user".to_string()).await;
        assert!(cache.is_cached("/home/user").await);
        assert!(!cache.is_cached("/var/www").await);
        cache.mark_cached("/var/www".to_string()).await;
        assert!(cache.is_cached("/var/www").await);
        assert!(!cache.is_cached("/home/user").await);
        cache.invalidate().await;
        assert!(!cache.is_cached("/var/www").await);
    }
}
