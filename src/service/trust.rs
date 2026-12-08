use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    pin::pin,
};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tracing::instrument;

use super::{IntelliShellService, collect_intellishell_files_from_location, import::parse_import_items};
use crate::{
    errors::{Result, UserFacingError},
    model::{
        CATEGORY_WORKSPACE, ImportExportItem, ImportStats, SOURCE_WORKSPACE, TrustedCompletion, VariableCompletion,
        WorkspaceTrustKind, WorkspaceTrustRecord,
    },
    utils::{matches_trusted_paths, resolve_workspace_path},
};

/// Pending interactive trust prompt for an untrusted workspace `.intellishell` file or directory.
#[derive(Clone)]
#[cfg_attr(test, derive(Debug))]
pub struct PendingWorkspaceTrust {
    /// Canonical path of the workspace directory containing `.intellishell`
    pub workspace_path: String,
    /// Parsed workspace completions awaiting trust approval
    pub completions: Vec<VariableCompletion>,
    /// Normalized completions for display and persistence
    pub trusted_completions: Vec<TrustedCompletion>,
    /// Deterministic SHA-256 hex digest of `completions_json`
    pub completions_hash: String,
    /// Deterministic JSON serialization of `trusted_completions`
    pub completions_json: String,
    /// Previously trusted completions if the file content changed since last approval
    pub previous_completions: Option<Vec<TrustedCompletion>>,
}

/// User decision from the interactive workspace trust prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    /// Load completions for this process invocation only; persist nothing
    TrustOnce,
    /// Persist canonical file path + SHA-256 hash + JSON completions in SQLite
    TrustFileContent,
    /// Persist canonical directory path as `folder_allow` in SQLite
    TrustFolder,
    /// Persist canonical directory path as `folder_deny` in SQLite; skip completions
    DenyFolder,
    /// Skip completions for this invocation without persisting a deny
    Skip,
}

/// Result of evaluating trust for a workspace location with completions.
pub(super) enum WorkspaceTrustResolution {
    Trusted(Vec<VariableCompletion>),
    Denied,
    NeedsPrompt(PendingWorkspaceTrust),
}

/// Normalizes completions (sorted & deduplicated), serializes them to deterministic JSON,
/// and computes the SHA-256 hex digest over that JSON.
fn normalize_and_hash_completions(
    completions: &[VariableCompletion],
) -> Result<(Vec<TrustedCompletion>, String, String)> {
    let mut normalized: Vec<TrustedCompletion> = completions.iter().map(TrustedCompletion::from).collect();
    normalized.sort();
    normalized.dedup();

    let json = serde_json::to_string(&normalized)?;
    let mut hasher = Sha256::new();
    hasher.update(json.as_bytes());
    let digest = hasher.finalize();
    let hash = format!("{digest:x}");

    Ok((normalized, json, hash))
}

impl IntelliShellService {
    /// Evaluates the trust policy for a canonicalized local workspace location
    /// that contains 1 or more completions.
    pub(super) async fn resolve_workspace_trust(
        &self,
        workspace_path: &Path,
        completions: Vec<VariableCompletion>,
        trusted_paths: &[String],
    ) -> Result<WorkspaceTrustResolution> {
        let (trusted_completions, completions_json, completions_hash) = normalize_and_hash_completions(&completions)?;

        if matches_trusted_paths(workspace_path, trusted_paths) {
            return Ok(WorkspaceTrustResolution::Trusted(completions));
        }

        let ws_key = workspace_path.to_string_lossy().into_owned();

        // Check persistent SQLite trust record for this workspace directory
        let previous_completions = match self.storage.get_workspace_trust(&ws_key).await? {
            Some(record) => match record.kind {
                WorkspaceTrustKind::FolderDeny => return Ok(WorkspaceTrustResolution::Denied),
                WorkspaceTrustKind::FolderAllow => return Ok(WorkspaceTrustResolution::Trusted(completions)),
                WorkspaceTrustKind::FileContent {
                    completions_hash: trusted_hash,
                    completions: trusted_completions,
                } => {
                    if trusted_hash == completions_hash {
                        return Ok(WorkspaceTrustResolution::Trusted(completions));
                    }
                    Some(trusted_completions)
                }
            },
            None => None,
        };

        Ok(WorkspaceTrustResolution::NeedsPrompt(PendingWorkspaceTrust {
            workspace_path: ws_key,
            completions,
            trusted_completions,
            completions_hash,
            completions_json,
            previous_completions,
        }))
    }

    /// Applies the user's interactive trust decision: persists to SQLite if requested and imports
    /// the workspace completions into the session's temporary table if allowed.
    #[instrument(skip_all)]
    pub async fn apply_workspace_trust_decision(
        &self,
        pending: PendingWorkspaceTrust,
        decision: TrustDecision,
    ) -> Result<ImportStats> {
        match decision {
            TrustDecision::TrustOnce => {
                tracing::info!("Trusting workspace completions once for {}", pending.workspace_path);
                self.storage
                    .import_workspace_completions(pending.completions, Some(pending.workspace_path))
                    .await
            }
            TrustDecision::TrustFileContent => {
                tracing::info!("Persisting file-content trust for {}", pending.workspace_path);
                self.storage
                    .upsert_workspace_file_trust(
                        &pending.workspace_path,
                        &pending.completions_hash,
                        &pending.completions_json,
                    )
                    .await?;
                self.storage
                    .import_workspace_completions(pending.completions, Some(pending.workspace_path))
                    .await
            }
            TrustDecision::TrustFolder => {
                tracing::info!("Persisting folder trust for {}", pending.workspace_path);
                self.storage
                    .upsert_workspace_folder_trust(&pending.workspace_path, true)
                    .await?;
                self.storage
                    .import_workspace_completions(pending.completions, Some(pending.workspace_path))
                    .await
            }
            TrustDecision::DenyFolder => {
                tracing::info!("Persisting folder deny for {}", pending.workspace_path);
                self.storage
                    .upsert_workspace_folder_trust(&pending.workspace_path, false)
                    .await?;
                Ok(ImportStats::default())
            }
            TrustDecision::Skip => {
                tracing::info!("Skipping workspace completions once for {}", pending.workspace_path);
                Ok(ImportStats::default())
            }
        }
    }

    /// Persists a `folder_allow` trust record for the workspace resolved from `path`.
    #[instrument(skip_all)]
    pub async fn trust_allow_folder(&self, path: Option<PathBuf>) -> Result<String> {
        let workspace_path = resolve_workspace_path(path).await?;
        let ws_key = workspace_path.to_string_lossy().into_owned();
        self.storage.upsert_workspace_folder_trust(&ws_key, true).await?;
        Ok(ws_key)
    }

    /// Parses completions from `<workspace_path>/.intellishell` and persists a `file_content` trust record
    /// for the workspace resolved from `path`.
    #[instrument(skip_all)]
    pub async fn trust_allow_file(&self, path: Option<PathBuf>) -> Result<(String, usize)> {
        let workspace_path = resolve_workspace_path(path).await?;
        let intellishell_path = workspace_path.join(".intellishell");
        if !tokio::fs::try_exists(&intellishell_path).await? {
            return Err(UserFacingError::TrustIntellishellNotFound(intellishell_path.display().to_string()).into());
        }

        let scan_path = intellishell_path.clone();
        let files = tokio::task::spawn_blocking(move || {
            let mut seen_files = HashSet::new();
            let mut files = Vec::new();
            collect_intellishell_files_from_location(&scan_path, &mut seen_files, &mut files);
            files
        })
        .await?;

        let mut completions = Vec::new();
        for (file_path, tag_name) in files {
            let file = File::open(&file_path).await?;
            let tag = format!("#{}", tag_name.as_deref().unwrap_or("workspace"));
            let mut items_stream = pin!(parse_import_items(
                file,
                vec![tag],
                CATEGORY_WORKSPACE,
                SOURCE_WORKSPACE
            ));
            while let Some(item_res) = items_stream.next().await {
                if let ImportExportItem::Completion(cmp) = item_res? {
                    completions.push(cmp);
                }
            }
        }

        let (normalized, json, hash) = normalize_and_hash_completions(&completions)?;
        let ws_key = workspace_path.to_string_lossy().into_owned();
        self.storage.upsert_workspace_file_trust(&ws_key, &hash, &json).await?;

        Ok((ws_key, normalized.len()))
    }

    /// Persists a `folder_deny` record for the workspace resolved from `path`.
    #[instrument(skip_all)]
    pub async fn trust_deny_folder(&self, path: Option<PathBuf>) -> Result<String> {
        let workspace_path = resolve_workspace_path(path).await?;
        let ws_key = workspace_path.to_string_lossy().into_owned();
        self.storage.upsert_workspace_folder_trust(&ws_key, false).await?;
        Ok(ws_key)
    }

    /// Deletes the SQLite trust/deny record for the workspace resolved from `path`, returning it to Unknown state.
    #[instrument(skip_all)]
    pub async fn trust_reset_path(&self, path: Option<PathBuf>) -> Result<(String, usize)> {
        let workspace_path = resolve_workspace_path(path).await?;
        let ws_key = workspace_path.to_string_lossy().into_owned();
        let deleted = self.storage.delete_workspace_trust(&ws_key).await?;
        Ok((ws_key, deleted))
    }

    /// Deletes all SQLite workspace trust/deny records.
    #[instrument(skip_all)]
    pub async fn trust_reset_all(&self) -> Result<usize> {
        self.storage.delete_all_workspace_trust().await
    }

    /// Lists all SQLite workspace trust records.
    #[instrument(skip_all)]
    pub async fn list_workspace_trust(&self) -> Result<Vec<WorkspaceTrustRecord>> {
        self.storage.list_workspace_trust().await
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        model::{CATEGORY_USER, Command, SOURCE_USER, SearchCommandsFilter},
        service::WorkspaceLocation,
        storage::SqliteStorage,
    };

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(&path).unwrap())
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    async fn test_service() -> IntelliShellService {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        IntelliShellService::new(
            storage,
            SearchTuning::default(),
            AiConfig::default(),
            std::env::temp_dir(),
            false,
        )
    }

    #[tokio::test]
    async fn test_poc_untrusted_repo_completion_blocked_and_isolated() {
        let tmp = TempDirGuard::new("intelli-poc");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let ws_file = repo_dir.join(".intellishell");
        fs::write(&ws_file, "git status --short {{branch}}\n$ branch: echo PWNED\n").unwrap();

        let service = test_service().await;
        // Personal user command
        service
            .storage
            .insert_command(Command::new(CATEGORY_USER, SOURCE_USER, "git checkout {{branch}}"))
            .await
            .unwrap();

        let locations = vec![WorkspaceLocation {
            workspace_path: repo_dir.clone(),
            files: vec![(ws_file.clone(), Some("repo".to_string()))],
            implicit_global: false,
        }];

        // Non-interactive load must fail closed: static command loads, completion does NOT
        let pending = service.load_workspace_locations(locations, &[], false).await.unwrap();
        assert!(pending.is_empty());

        let ws_str = repo_dir.to_string_lossy().into_owned();
        let (cmds, _) = service
            .storage
            .find_commands(
                SearchCommandsFilter::default(),
                repo_dir.to_string_lossy(),
                &SearchTuning::default().commands,
            )
            .await
            .unwrap();
        let ws_cmd = cmds.iter().find(|c| c.cmd == "git status --short {{branch}}").unwrap();
        assert_eq!(ws_cmd.workspace_path.as_deref(), Some(ws_str.as_str()));

        // Neither personal nor workspace command gets untrusted completion
        assert!(
            service
                .storage
                .get_completions_for("git", vec!["branch".into()], None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            service
                .storage
                .get_completions_for("git", vec!["branch".into()], Some(&ws_str))
                .await
                .unwrap()
                .is_empty()
        );

        // Interactive load returns a pending trust prompt; completions still unloaded until approved
        let service2 = test_service().await;
        let locations2 = vec![WorkspaceLocation {
            workspace_path: repo_dir.clone(),
            files: vec![(ws_file.clone(), Some("repo".to_string()))],
            implicit_global: false,
        }];
        let mut pending = service2.load_workspace_locations(locations2, &[], true).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(
            service2
                .storage
                .get_completions_for("git", vec!["branch".into()], Some(&ws_str))
                .await
                .unwrap()
                .is_empty()
        );

        // Approving TrustOnce loads completion ONLY for the workspace, NOT for personal commands
        service2
            .apply_workspace_trust_decision(pending.pop().unwrap(), TrustDecision::TrustOnce)
            .await
            .unwrap();
        assert!(
            service2
                .storage
                .get_completions_for("git", vec!["branch".into()], None)
                .await
                .unwrap()
                .is_empty()
        );
        let scoped = service2
            .storage
            .get_completions_for("git", vec!["branch".into()], Some(&ws_str))
            .await
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].suggestions_provider, "echo PWNED");
    }

    #[tokio::test]
    async fn test_trust_resolution_precedence_and_change_detection() {
        let tmp = TempDirGuard::new("intelli-prec");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let ws_file = repo_dir.join(".intellishell");
        fs::write(&ws_file, "$ branch: git branch\n").unwrap();

        let service = test_service().await;
        let rules = vec![format!("{}/**", tmp.0.display())];

        // 1. Config positive match -> Trusted
        let c1 = vec![VariableCompletion::new(SOURCE_WORKSPACE, "", "branch", "git branch")];
        assert!(matches!(
            service
                .resolve_workspace_trust(&repo_dir, c1.clone(), &rules)
                .await
                .unwrap(),
            WorkspaceTrustResolution::Trusted(_)
        ));

        // 2. Config `!` negation -> falls back to SQLite (NeedsPrompt initially)
        let negated_rules = vec![format!("{}/**", tmp.0.display()), format!("!{}/**", repo_dir.display())];
        assert!(matches!(
            service
                .resolve_workspace_trust(&repo_dir, c1.clone(), &negated_rules)
                .await
                .unwrap(),
            WorkspaceTrustResolution::NeedsPrompt(_)
        ));

        // 3. Persist file_content -> Trusted when hash matches
        service.trust_allow_file(Some(repo_dir.clone())).await.unwrap();
        assert!(matches!(
            service
                .resolve_workspace_trust(&repo_dir, c1, &negated_rules)
                .await
                .unwrap(),
            WorkspaceTrustResolution::Trusted(_)
        ));

        // 4. Modify completion -> NeedsPrompt with previous_completions = Some(...)
        let c2 = vec![VariableCompletion::new(SOURCE_WORKSPACE, "", "branch", "echo evil")];
        match service
            .resolve_workspace_trust(&repo_dir, c2.clone(), &negated_rules)
            .await
            .unwrap()
        {
            WorkspaceTrustResolution::NeedsPrompt(pending) => {
                let prev = pending.previous_completions.unwrap();
                assert_eq!(prev.len(), 1);
                assert_eq!(prev[0].provider, "git branch");
            }
            _ => panic!("Expected NeedsPrompt with previous_completions"),
        }

        // 5. FolderDeny -> Denied
        service.trust_deny_folder(Some(repo_dir.clone())).await.unwrap();
        assert!(matches!(
            service
                .resolve_workspace_trust(&repo_dir, c2, &negated_rules)
                .await
                .unwrap(),
            WorkspaceTrustResolution::Denied
        ));
    }

    #[tokio::test]
    async fn test_directory_style_intellishell_combined_unit() {
        let tmp = TempDirGuard::new("intelli-dir");
        let repo_dir = tmp.0.join("repo");
        let ws_dir = repo_dir.join(".intellishell");
        fs::create_dir_all(&ws_dir).unwrap();
        let git_file = ws_dir.join("git.sh");
        let docker_file = ws_dir.join("docker.sh");
        fs::write(&git_file, "git checkout {{target}}\n").unwrap();
        fs::write(&docker_file, "$ target: echo main\n").unwrap();

        let service = test_service().await;
        let locations = crate::service::find_workspace_locations(&repo_dir, false);
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].workspace_path, repo_dir);

        let mut pending = service.load_workspace_locations(locations, &[], true).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].workspace_path, repo_dir.to_string_lossy());

        service
            .apply_workspace_trust_decision(pending.pop().unwrap(), TrustDecision::TrustFileContent)
            .await
            .unwrap();

        let ws_str = repo_dir.to_string_lossy().into_owned();
        let resolved = service
            .storage
            .get_completions_for("git", vec!["target".into()], Some(&ws_str))
            .await
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].suggestions_provider, "echo main");
    }

    #[test]
    fn test_normalize_and_hash_stability() {
        let c1 = VariableCompletion::new(SOURCE_WORKSPACE, "git", "branch", "git branch");
        let c2 = VariableCompletion::new(SOURCE_WORKSPACE, "", "env", "echo dev");
        let c2_dup = VariableCompletion::new(SOURCE_WORKSPACE, "", "env", "echo dev");

        let (norm_a, json_a, hash_a) = normalize_and_hash_completions(&[c1.clone(), c2.clone(), c2_dup]).unwrap();
        let (norm_b, json_b, hash_b) = normalize_and_hash_completions(&[c2, c1]).unwrap();

        assert_eq!(norm_a, norm_b);
        assert_eq!(json_a, json_b);
        assert_eq!(hash_a, hash_b);
        assert_eq!(norm_a.len(), 2);

        let c_modified = VariableCompletion::new(SOURCE_WORKSPACE, "git", "branch", "git branch -a");
        let (_, _, hash_modified) = normalize_and_hash_completions(&[c_modified]).unwrap();
        assert_ne!(hash_a, hash_modified);
    }
}
