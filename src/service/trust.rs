use std::{
    collections::HashSet,
    fmt::Write,
    path::{Path, PathBuf},
    pin::pin,
};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tracing::instrument;

use super::{
    ExecutionTarget, IntelliShellService, collect_intellishell_files_from_location, collect_remote_workspace_files,
    import::parse_import_items, parse_remote_workspace_dir,
};
use crate::{
    errors::{Result, UserFacingError},
    model::{
        CATEGORY_WORKSPACE, ImportExportItem, ImportStats, SOURCE_WORKSPACE, TargetScope, TrustedCompletion,
        VariableCompletion, WorkspaceTrustKind, WorkspaceTrustRecord,
    },
    remote::RemotePathKind,
    utils::{
        format_remote_workspace_key, is_remote_workspace_key, matches_remote_trusted_paths, matches_trusted_paths,
        normalize_remote_dir, parse_remote_workspace_key, resolve_remote_dir_from_input, resolve_workspace_path,
    },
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
    let mut hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hash, "{byte:02x}");
    }

    Ok((normalized, json, hash))
}

enum TrustTarget {
    Local(PathBuf),
    Remote {
        scope: TargetScope,
        remote_dir: String,
        key: String,
    },
}

impl TrustTarget {
    fn into_key(self) -> String {
        match self {
            Self::Local(p) => p.to_string_lossy().into_owned(),
            Self::Remote { key, .. } => key,
        }
    }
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
        let auto_trusted = matches_trusted_paths(workspace_path, trusted_paths);
        let ws_key = workspace_path.to_string_lossy().into_owned();
        self.resolve_workspace_trust_inner(ws_key, completions, auto_trusted)
            .await
    }

    /// Evaluates the trust policy for a canonical remote workspace location
    /// that contains 1 or more completions.
    pub(super) async fn resolve_remote_workspace_trust(
        &self,
        workspace_key: &str,
        remote_home: Option<&str>,
        remote_is_windows: bool,
        completions: Vec<VariableCompletion>,
        trusted_paths: &[String],
    ) -> Result<WorkspaceTrustResolution> {
        let auto_trusted = matches_remote_trusted_paths(workspace_key, remote_home, trusted_paths, remote_is_windows);
        self.resolve_workspace_trust_inner(workspace_key.to_string(), completions, auto_trusted)
            .await
    }

    async fn resolve_workspace_trust_inner(
        &self,
        ws_key: String,
        completions: Vec<VariableCompletion>,
        auto_trusted: bool,
    ) -> Result<WorkspaceTrustResolution> {
        let (trusted_completions, completions_json, completions_hash) = normalize_and_hash_completions(&completions)?;

        if auto_trusted {
            return Ok(WorkspaceTrustResolution::Trusted(completions));
        }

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

    async fn resolve_trust_target(&self, path: Option<PathBuf>) -> Result<TrustTarget> {
        if let ExecutionTarget::Remote(rt) = &self.target {
            let active_scope = rt.target_scope();
            let (scope, remote_dir, key) = if let Some(ref p) = path
                && is_remote_workspace_key(&p.to_string_lossy())
            {
                let (scope, remote_dir, key) = parse_remote_workspace_key(&p.to_string_lossy())?;
                if scope != active_scope {
                    return Err(UserFacingError::TrustInvalidPath(format!(
                        "{key} (target '{scope}' does not match active remote session '{active_scope}'; run locally \
                         or in a session for '{scope}')"
                    ))
                    .into());
                }
                (scope, remote_dir, key)
            } else {
                let scope_key = active_scope.as_storage_key();
                let remote_dir = match path {
                    Some(p) => resolve_remote_dir_from_input(&p.to_string_lossy(), rt.cwd(), rt.home())?,
                    None => normalize_remote_dir(rt.cwd()),
                };
                let key = format_remote_workspace_key(&scope_key, &remote_dir);
                (active_scope, remote_dir, key)
            };

            match rt.check_path_kind(&remote_dir).await? {
                RemotePathKind::Dir => return Ok(TrustTarget::Remote { scope, remote_dir, key }),
                RemotePathKind::File => return Err(UserFacingError::TrustInvalidPath(key).into()),
                RemotePathKind::Missing => return Err(UserFacingError::TrustPathNotFound(key).into()),
            }
        }

        if let Some(ref p) = path {
            let raw = p.to_string_lossy();
            if is_remote_workspace_key(&raw) {
                let (scope, remote_dir, key) = parse_remote_workspace_key(&raw)?;
                return Ok(TrustTarget::Remote { scope, remote_dir, key });
            }
        }

        let workspace_path = resolve_workspace_path(path).await?;
        Ok(TrustTarget::Local(workspace_path))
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
        let ws_key = self.resolve_trust_target(path).await?.into_key();
        self.storage.upsert_workspace_folder_trust(&ws_key, true).await?;
        Ok(ws_key)
    }

    /// Parses completions from `<workspace_path>/.intellishell` and persists a `file_content` trust record
    /// for the workspace resolved from `path`.
    #[instrument(skip_all)]
    pub async fn trust_allow_file(&self, path: Option<PathBuf>) -> Result<(String, usize)> {
        match self.resolve_trust_target(path).await? {
            TrustTarget::Local(workspace_path) => {
                let intellishell_path = workspace_path.join(".intellishell");
                if !tokio::fs::try_exists(&intellishell_path).await? {
                    return Err(
                        UserFacingError::TrustIntellishellNotFound(intellishell_path.display().to_string()).into(),
                    );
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
            TrustTarget::Remote { scope, remote_dir, key } => {
                let Some(remote_ctx) = self.remote_context() else {
                    return Err(UserFacingError::TrustInvalidPath(format!(
                        "{key} (`--file` for a remote workspace must be run inside an active remote session for \
                         {scope})"
                    ))
                    .into());
                };
                if remote_ctx.target_scope() != scope {
                    return Err(UserFacingError::TrustInvalidPath(format!(
                        "{key} (`--file` target '{scope}' does not match active remote session '{}')",
                        remote_ctx.target_scope()
                    ))
                    .into());
                }

                let output = remote_ctx.discover_workspace_files_in(&remote_dir).await?;
                let remote_is_windows = remote_ctx.os_info() == "Windows";
                let mut files: Vec<_> = collect_remote_workspace_files(&output)
                    .into_iter()
                    .filter(|(path, _)| {
                        parse_remote_workspace_dir(path).is_some_and(|dir| {
                            if remote_is_windows {
                                dir.eq_ignore_ascii_case(&remote_dir)
                            } else {
                                dir == remote_dir
                            }
                        })
                    })
                    .collect();
                files.sort_by(|a, b| a.0.cmp(&b.0));
                if files.is_empty() {
                    let missing = if key.ends_with('/') {
                        format!("{key}.intellishell")
                    } else {
                        format!("{key}/.intellishell")
                    };
                    return Err(UserFacingError::TrustIntellishellNotFound(missing).into());
                }

                let mut completions = Vec::new();
                for (remote_path, tag_name) in files {
                    let content = remote_ctx.read_file(&remote_path).await?;
                    let tag = format!("#{}", tag_name.as_deref().unwrap_or("workspace"));
                    let mut items_stream = pin!(parse_import_items(
                        std::io::Cursor::new(content.into_bytes()),
                        vec![tag],
                        CATEGORY_WORKSPACE,
                        SOURCE_WORKSPACE,
                    ));
                    while let Some(item_res) = items_stream.next().await {
                        if let ImportExportItem::Completion(cmp) = item_res? {
                            completions.push(cmp);
                        }
                    }
                }

                let (normalized, json, hash) = normalize_and_hash_completions(&completions)?;
                self.storage.upsert_workspace_file_trust(&key, &hash, &json).await?;

                Ok((key, normalized.len()))
            }
        }
    }

    /// Persists a `folder_deny` record for the workspace resolved from `path`.
    #[instrument(skip_all)]
    pub async fn trust_deny_folder(&self, path: Option<PathBuf>) -> Result<String> {
        let ws_key = self.resolve_trust_target(path).await?.into_key();
        self.storage.upsert_workspace_folder_trust(&ws_key, false).await?;
        Ok(ws_key)
    }

    /// Deletes the SQLite trust/deny record for the workspace resolved from `path`, returning it to Unknown state.
    #[instrument(skip_all)]
    pub async fn trust_reset_path(&self, path: Option<PathBuf>) -> Result<(String, usize)> {
        let ws_key = self.resolve_trust_target(path).await?.into_key();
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
                &TargetScope::Local,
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

    #[tokio::test]
    async fn test_remote_trust_cli_operations_ssh_uri_and_active_session() {
        use std::sync::Arc;

        use crate::remote::{CommandCapture, RemoteContext, RemoteShell, testing::RecordingExecutor};

        let local_service = test_service().await;

        // 1. Explicit ssh:// URI works from local CLI for folder allow, deny, reset
        let allowed = local_service
            .trust_allow_folder(Some(PathBuf::from("ssh://alice@prod/opt/app/.intellishell")))
            .await
            .unwrap();
        assert_eq!(allowed, "ssh://alice@prod/opt/app");
        let rec = local_service
            .storage
            .get_workspace_trust("ssh://alice@prod/opt/app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.kind, WorkspaceTrustKind::FolderAllow);

        // --file with ssh:// from local CLI without an active matching session errors cleanly
        assert!(
            local_service
                .trust_allow_file(Some(PathBuf::from("ssh://alice@prod/opt/app")))
                .await
                .is_err()
        );

        let denied = local_service
            .trust_deny_folder(Some(PathBuf::from("ssh://alice@prod/opt/app")))
            .await
            .unwrap();
        assert_eq!(denied, "ssh://alice@prod/opt/app");
        let rec = local_service
            .storage
            .get_workspace_trust("ssh://alice@prod/opt/app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.kind, WorkspaceTrustKind::FolderDeny);

        let (_, deleted) = local_service
            .trust_reset_path(Some(PathBuf::from("ssh://alice@prod/opt/app")))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // 2. Active remote session resolves default path & relative path, validates existence/scope, and supports
        //    --file
        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            if command.contains("cat -- ") {
                Ok(CommandCapture::new(0, "$ branch: git branch\n".to_string()))
            } else if command.contains("elif [ -e ") {
                if command.contains("/missing") {
                    Ok(CommandCapture::new(0, "missing\n".to_string()))
                } else if command.contains("/some-file") {
                    Ok(CommandCapture::new(0, "file\n".to_string()))
                } else {
                    Ok(CommandCapture::new(0, "dir\n".to_string()))
                }
            } else {
                Ok(CommandCapture::new(0, "/srv/api/.intellishell\n".to_string()))
            }
        }));
        let mut ctx = RemoteContext::mock("alice@prod").with_executor(executor);
        ctx.set_cwd("/srv/api".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let remote_service = local_service.with_remote_context(Some(ctx));
        // Mismatched remote URI fails for all trust commands inside active session
        assert!(
            remote_service
                .trust_allow_folder(Some(PathBuf::from("ssh://other@host/srv/api")))
                .await
                .is_err()
        );
        assert!(
            remote_service
                .trust_deny_folder(Some(PathBuf::from("ssh://other@host/srv/api")))
                .await
                .is_err()
        );
        assert!(
            remote_service
                .trust_reset_path(Some(PathBuf::from("ssh://other@host/srv/api")))
                .await
                .is_err()
        );
        assert!(
            remote_service
                .trust_allow_file(Some(PathBuf::from("ssh://other@host/srv/api")))
                .await
                .is_err()
        );
        // Nonexistent or non-directory remote path fails inside active session
        assert!(
            remote_service
                .trust_allow_folder(Some(PathBuf::from("./missing")))
                .await
                .is_err()
        );
        assert!(
            remote_service
                .trust_allow_folder(Some(PathBuf::from("/some-file")))
                .await
                .is_err()
        );
        // Same-remote ssh:// URI succeeds when directory exists
        let same_remote = remote_service
            .trust_allow_folder(Some(PathBuf::from("ssh://alice@prod/srv/api")))
            .await
            .unwrap();
        assert_eq!(same_remote, "ssh://alice@prod/srv/api");

        let (key, count) = remote_service.trust_allow_file(None).await.unwrap();
        assert_eq!(key, "ssh://alice@prod/srv/api");
        assert_eq!(count, 1);

        let rec = remote_service
            .storage
            .get_workspace_trust("ssh://alice@prod/srv/api")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(rec.kind, WorkspaceTrustKind::FileContent { .. }));
    }
}
