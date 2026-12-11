//! Remote session workspace discovery, trust evaluation, and loading.

use std::{
    collections::{HashMap, HashSet},
    pin::pin,
};

use futures_util::StreamExt;

use super::TrustOutcome;
use crate::{
    errors::Result,
    model::{CATEGORY_WORKSPACE, Command, ImportExportItem, SOURCE_WORKSPACE, VariableCompletion},
    remote::RemoteContext,
    service::{IntelliShellService, PendingWorkspaceTrust, import::parse_import_items},
    utils::{format_remote_workspace_key, is_remote_implicit_global_dir, normalize_remote_dir},
};

/// A logical remote `.intellishell` workspace unit (single file or directory) grouped by parent workspace dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteWorkspaceLocation {
    /// Canonical storage key `ssh://[user@]host[:port]/<remote_dir>`
    pub workspace_key: String,
    /// Normalized remote directory path containing `.intellishell`
    pub remote_dir: String,
    /// `(raw_remote_file_path, tag_name)` entries discovered under this workspace's `.intellishell`
    pub files: Vec<(String, Option<String>)>,
    /// Whether this location is an implicitly trusted remote global location (`~`, `/etc`, `C:\ProgramData`)
    pub implicit_global: bool,
}

/// Outcome of loading remote workspace items for the current remote working directory.
#[derive(Default)]
pub(super) struct RemoteWorkspaceLoadResult {
    /// Interactive trust prompts required before loading untrusted remote completions
    pub pending: Vec<PendingWorkspaceTrust>,
    /// True if any untrusted remote workspace completions were skipped in non-interactive mode
    pub has_untrusted_skipped: bool,
}

impl IntelliShellService {
    pub(super) async fn load_remote_workspace_items(
        &self,
        remote_ctx: &RemoteContext,
        trusted_paths: &[String],
        interactive: bool,
    ) -> Result<Option<RemoteWorkspaceLoadResult>> {
        self.storage.clear_workspace_storage().await?;

        let output = match remote_ctx.discover_workspace_files().await {
            Ok(out) => out,
            Err(err) => {
                tracing::warn!("Failed to query remote workspace files: {err:?}");
                return Ok(None);
            }
        };

        let locations = collect_remote_workspace_locations(&output, remote_ctx);
        if locations.is_empty() {
            return Ok(Some(RemoteWorkspaceLoadResult::default()));
        }

        self.storage.setup_workspace_storage().await?;

        let remote_home = remote_ctx.home();
        let remote_is_windows = remote_ctx.os_info() == "Windows";
        let mut result = RemoteWorkspaceLoadResult::default();

        for loc in locations {
            let mut commands: Vec<Command> = Vec::new();
            let mut completions: Vec<VariableCompletion> = Vec::new();

            for (remote_path, tag_name) in &loc.files {
                let content = remote_ctx.read_file(remote_path).await?;

                let tag = format!("#{}", tag_name.as_deref().unwrap_or("workspace"));
                let mut items_stream = pin!(parse_import_items(
                    std::io::Cursor::new(content.into_bytes()),
                    vec![tag],
                    CATEGORY_WORKSPACE,
                    SOURCE_WORKSPACE,
                ));
                while let Some(item_res) = items_stream.next().await {
                    match item_res? {
                        ImportExportItem::Command(cmd) => commands.push(cmd),
                        ImportExportItem::Completion(cmp) => completions.push(cmp),
                    }
                }
            }

            let scoped_workspace_path = if loc.implicit_global {
                None
            } else {
                Some(loc.workspace_key.clone())
            };

            // Static commands always load
            self.import_workspace_commands_for_location(commands, scoped_workspace_path.clone(), &loc.workspace_key)
                .await?;

            if completions.is_empty() {
                continue;
            }

            if loc.implicit_global {
                self.import_global_workspace_completions(completions, &loc.workspace_key)
                    .await?;
                continue;
            }

            let resolution = self
                .resolve_remote_workspace_trust(
                    &loc.workspace_key,
                    remote_home,
                    remote_is_windows,
                    completions,
                    trusted_paths,
                )
                .await?;

            match self
                .apply_workspace_trust_resolution(resolution, scoped_workspace_path, &loc.workspace_key, interactive)
                .await?
            {
                TrustOutcome::Settled => {}
                TrustOutcome::Pending(pending) => result.pending.push(pending),
                TrustOutcome::SkippedUntrusted => result.has_untrusted_skipped = true,
            }
        }

        Ok(Some(result))
    }
}

fn is_absolute_remote_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with(r"\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'))
}

/// Char-boundary-safe ASCII case-insensitive `starts_with` (byte slicing could panic on non-ASCII paths).
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn is_ancestor_or_same_remote_dir(candidate: &str, cwd: &str, case_insensitive: bool) -> bool {
    let norm_cand = normalize_remote_dir(candidate);
    let norm_cwd = normalize_remote_dir(cwd);
    let eq = |a: &str, b: &str| {
        if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    if eq(&norm_cand, &norm_cwd) {
        return true;
    }
    if norm_cand == "/" && norm_cwd.starts_with('/') {
        return true;
    }
    if norm_cand.ends_with('/') {
        // Drive root like `C:/`
        if case_insensitive {
            return starts_with_ignore_ascii_case(&norm_cwd, &norm_cand);
        }
        return norm_cwd.starts_with(&norm_cand);
    }
    let prefix = format!("{norm_cand}/");
    if case_insensitive {
        starts_with_ignore_ascii_case(&norm_cwd, &prefix)
    } else {
        norm_cwd.starts_with(&prefix)
    }
}

/// Parses and filters raw file paths returned by remote workspace discovery.
///
/// Supports NUL-delimited output (preferred, from `-print0` / `[char]0`) as well as newline-delimited
/// output (for legacy mocks). Rejects entries containing control characters, relative paths, or `.`/`..`
/// path segments, ignores hidden files inside `.intellishell` directories (while keeping `.intellishell`
/// files themselves), deduplicates entries, and extracts workspace tags.
pub(crate) fn collect_remote_workspace_files(output: &str) -> Vec<(String, Option<String>)> {
    let mut remote_files = Vec::new();
    let mut seen = HashSet::new();
    let entries: Vec<&str> = if output.contains('\0') {
        output.split('\0').collect()
    } else {
        output.lines().map(str::trim).collect()
    };
    for path_str in entries {
        if path_str.is_empty() {
            continue;
        }
        if path_str.chars().any(char::is_control) {
            tracing::warn!("Skipping remote workspace path containing control characters: {path_str:?}");
            continue;
        }
        if !is_absolute_remote_path(path_str) {
            tracing::warn!("Skipping non-absolute remote workspace path: {path_str}");
            continue;
        }
        if path_str.split(['/', '\\']).any(|seg| seg == "." || seg == "..") {
            tracing::warn!("Skipping remote workspace path containing dot segments: {path_str}");
            continue;
        }
        // Filter hidden files inside .intellishell/ (starts with '.', but not a single .intellishell file)
        let filename = path_str.rsplit(['/', '\\']).next().unwrap_or(path_str);
        if filename.starts_with('.') && filename != ".intellishell" {
            tracing::trace!("Skipping hidden remote workspace file: {path_str}");
            continue;
        }
        if seen.insert(path_str.to_string()) {
            let tag_name = parse_remote_workspace_tag(path_str);
            remote_files.push((path_str.to_string(), tag_name));
        }
    }
    remote_files
}

/// Groups discovered remote workspace files by their logical workspace directory, preserving discovery order
/// across workspace locations and sorting files deterministically within each location.
pub(crate) fn collect_remote_workspace_locations(
    output: &str,
    remote_ctx: &RemoteContext,
) -> Vec<RemoteWorkspaceLocation> {
    let files = collect_remote_workspace_files(output);
    let scope_key = remote_ctx.target_scope().as_storage_key();
    let remote_home = remote_ctx.home();
    let remote_user = remote_ctx.user();
    let remote_cwd = remote_ctx.cwd();
    let remote_is_windows = remote_ctx.os_info() == "Windows";

    let mut locations: Vec<RemoteWorkspaceLocation> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for (file_path, tag) in files {
        let Some(remote_dir) = parse_remote_workspace_dir(&file_path) else {
            tracing::trace!("Skipping remote file outside .intellishell location: {file_path}");
            continue;
        };
        let implicit_global = is_remote_implicit_global_dir(&remote_dir, remote_home, remote_user);
        if !implicit_global
            && !remote_cwd.is_empty()
            && !is_ancestor_or_same_remote_dir(&remote_dir, remote_cwd, remote_is_windows)
        {
            tracing::warn!(
                "Skipping remote workspace path outside current directory ancestry and global locations: {file_path}"
            );
            continue;
        }
        let workspace_key = format_remote_workspace_key(&scope_key, &remote_dir);

        if let Some(&idx) = index_by_key.get(&workspace_key) {
            locations[idx].files.push((file_path, tag));
        } else {
            let idx = locations.len();
            index_by_key.insert(workspace_key.clone(), idx);
            locations.push(RemoteWorkspaceLocation {
                workspace_key,
                remote_dir,
                files: vec![(file_path, tag)],
                implicit_global,
            });
        }
    }

    for loc in &mut locations {
        loc.files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    locations
}

/// Extracts the normalized parent workspace directory for a remote `.intellishell` file or directory entry.
///
/// Examples:
/// - `/app/my-repo/.intellishell` -> `Some("/app/my-repo")`
/// - `/app/my-repo/.intellishell/nested/k8s.sh` -> `Some("/app/my-repo")`
/// - `/.intellishell` or `//.intellishell` -> `Some("/")`
/// - `C:\work\backend\.intellishell` -> `Some("C:/work/backend")`
/// - `C:\.intellishell` -> `Some("C:/")`
pub(crate) fn parse_remote_workspace_dir(path_str: &str) -> Option<String> {
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_unc = trimmed.starts_with(r"\\");
    let normalized = trimmed.replace('\\', "/");
    let is_unix_abs = !is_unc && normalized.starts_with('/');

    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let idx = segments.iter().rposition(|&s| s == ".intellishell")?;
    let parent_segments = &segments[..idx];

    let dir = if parent_segments.is_empty() {
        if is_unix_abs { "/".to_string() } else { ".".to_string() }
    } else if is_unc {
        format!("//{}", parent_segments.join("/"))
    } else if is_unix_abs {
        format!("/{}", parent_segments.join("/"))
    } else if parent_segments.len() == 1
        && parent_segments[0].len() == 2
        && parent_segments[0].as_bytes()[0].is_ascii_alphabetic()
        && parent_segments[0].as_bytes()[1] == b':'
    {
        format!("{}/", parent_segments[0])
    } else {
        parent_segments.join("/")
    };

    Some(dir)
}

/// Separator-agnostic parser extracting the workspace tag from a remote path.
///
/// If the path points to a single `.intellishell` file (e.g. `/app/my-repo/.intellishell` or
/// `C:\my-repo\.intellishell`), the tag is the parent directory name (e.g. `Some("my-repo")`).
/// If the path points to a file within a `.intellishell` directory (e.g. `/app/.intellishell/k8s.sh`),
/// the tag is the file stem (e.g. `Some("k8s")`).
pub(crate) fn parse_remote_workspace_tag(path_str: &str) -> Option<String> {
    let normalized = path_str.trim().trim_end_matches(['/', '\\']);
    let segments: Vec<&str> = normalized.split(['/', '\\']).filter(|s| !s.is_empty()).collect();

    let last = segments.last()?;
    if *last == ".intellishell" {
        if segments.len() >= 2 {
            let parent = segments[segments.len() - 2];
            let clean_parent = parent.trim_end_matches(':');
            if !clean_parent.is_empty() {
                return Some(clean_parent.to_string());
            }
        }
        None
    } else {
        let stem = match last.rsplit_once('.') {
            Some((s, _ext)) if !s.is_empty() => s,
            _ => *last,
        };
        Some(stem.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        model::SearchMode,
        remote::{CommandCapture, RemoteShell, testing::RecordingExecutor},
        service::{RemoteTarget, RemoteWorkspaceCache, TrustDecision},
        storage::SqliteStorage,
    };

    async fn setup_test_service() -> IntelliShellService {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        IntelliShellService::new(
            storage,
            SearchTuning::default(),
            AiConfig::default(),
            PathBuf::from("/tmp"),
            false,
        )
    }

    #[test]
    fn test_parse_remote_workspace_tag() {
        assert_eq!(
            parse_remote_workspace_tag("/app/my-repo/.intellishell"),
            Some("my-repo".to_string())
        );
        assert_eq!(
            parse_remote_workspace_tag(r"C:\projects\backend\.intellishell"),
            Some("backend".to_string())
        );
        assert_eq!(parse_remote_workspace_tag("/.intellishell"), None);
        assert_eq!(parse_remote_workspace_tag(".intellishell"), None);
        assert_eq!(
            parse_remote_workspace_tag("/app/.intellishell/k8s.sh"),
            Some("k8s".to_string())
        );
        assert_eq!(
            parse_remote_workspace_tag(r"C:\app\.intellishell\nested\deploy.yaml"),
            Some("deploy".to_string())
        );
        assert_eq!(
            parse_remote_workspace_tag("/app/.intellishell/script"),
            Some("script".to_string())
        );
        assert_eq!(
            parse_remote_workspace_tag("/etc/.intellishell"),
            Some("etc".to_string())
        );
    }

    #[test]
    fn test_ancestor_check_non_ascii_windows_cwd_does_not_panic() {
        assert!(!is_ancestor_or_same_remote_dir("C:/a", "C:/日本", true));
        assert!(!is_ancestor_or_same_remote_dir("C:/日本", "C:/a", true));
        assert!(is_ancestor_or_same_remote_dir("C:/A", "c:/a/日本", true));
        assert!(is_ancestor_or_same_remote_dir("C:/", "c:/日本", true));
    }

    #[test]
    fn test_parse_remote_workspace_dir() {
        assert_eq!(
            parse_remote_workspace_dir("/app/my-repo/.intellishell"),
            Some("/app/my-repo".to_string())
        );
        assert_eq!(
            parse_remote_workspace_dir("/app/my-repo/.intellishell/nested/k8s.sh"),
            Some("/app/my-repo".to_string())
        );
        assert_eq!(parse_remote_workspace_dir("/.intellishell"), Some("/".to_string()));
        assert_eq!(parse_remote_workspace_dir("//.intellishell"), Some("/".to_string()));
        assert_eq!(
            parse_remote_workspace_dir(r"C:\work\backend\.intellishell"),
            Some("C:/work/backend".to_string())
        );
        assert_eq!(
            parse_remote_workspace_dir(r"C:\work\.intellishell\k8s.json"),
            Some("C:/work".to_string())
        );
        assert_eq!(parse_remote_workspace_dir(r"C:\.intellishell"), Some("C:/".to_string()));
        assert_eq!(parse_remote_workspace_dir("/app/other/file.txt"), None);
    }

    #[tokio::test]
    async fn test_load_remote_workspace_items_with_mock_executor() {
        let service = setup_test_service().await;

        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            if command.contains("cat ") {
                Ok(CommandCapture::new(
                    0,
                    "# Deploy service\nkubectl rollout restart deploy/{{service}}\n".to_string(),
                ))
            } else {
                Ok(CommandCapture::new(
                    0,
                    "/app/my-service/.intellishell\n/app/my-service/.intellishell/.hidden\n".to_string(),
                ))
            }
        }));

        let mut ctx = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx.set_cwd("/app/my-service".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = service.with_remote_context(Some(ctx));

        // First call: executes discovery and reading (no completions, so settled & cached)
        let pending = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending.is_empty());
        // Discovery command + 1 file read = 2 calls (hidden file was skipped!)
        assert_eq!(executor.call_count(), 2);

        // Query search_commands and verify imported command is found, tagged with #my-service, and workspace_path set
        let (commands, _) = service
            .search_commands(SearchMode::Fuzzy, false, "kubectl")
            .await
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].cmd, "kubectl rollout restart deploy/{{service}}");
        assert_eq!(
            commands[0].workspace_path.as_deref(),
            Some("ssh://testuser@remote-box:22/app/my-service")
        );
        assert!(
            commands[0]
                .tags
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|t| t == "#my-service" || t == "my-service"),
            "Expected #my-service tag, found {:?}",
            commands[0].tags
        );

        // Second call with same cwd hits the cache without re-executing
        let pending_second = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending_second.is_empty());
        assert_eq!(
            executor.call_count(),
            2,
            "RemoteExecutor should not be called again when cached"
        );
    }

    #[tokio::test]
    async fn test_remote_workspace_empty_directory_cached() {
        let service = setup_test_service().await;
        let executor = Arc::new(RecordingExecutor::with_handler(|_cmd| {
            Ok(CommandCapture::new(0, String::new()))
        }));

        let mut ctx = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx.set_cwd("/app/empty-dir".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = service.with_remote_context(Some(ctx));

        let pending = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(executor.call_count(), 1);

        let pending_second = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending_second.is_empty());
        assert_eq!(
            executor.call_count(),
            1,
            "Executor should not be called again when empty cwd is cached"
        );
    }

    #[tokio::test]
    async fn test_remote_workspace_discovery_error_not_cached() {
        let service = setup_test_service().await;
        let executor = Arc::new(RecordingExecutor::with_handler(|_cmd| {
            Err(crate::errors::AppError::UserFacing(
                crate::errors::UserFacingError::RemoteSessionFailed("transient timeout".to_string()),
            ))
        }));

        let mut ctx = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx.set_cwd("/app/error-dir".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = service.with_remote_context(Some(ctx));

        let pending = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(executor.call_count(), 1);

        let pending_second = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending_second.is_empty());
        assert_eq!(
            executor.call_count(),
            2,
            "Executor should be called again on retry when discovery failed"
        );
    }

    #[tokio::test]
    async fn test_remote_workspace_cache_invalidated_on_cwd_change_discovery_failure() {
        let base_service = setup_test_service().await;
        let cache = RemoteWorkspaceCache::new();
        let fail_discovery = Arc::new(AtomicBool::new(false));
        let fail_discovery_flag = Arc::clone(&fail_discovery);

        let executor = Arc::new(RecordingExecutor::with_handler(move |command| {
            if command.contains("cat ") {
                Ok(CommandCapture::new(
                    0,
                    "# Deploy service A\necho deploy-a\n".to_string(),
                ))
            } else if fail_discovery_flag.load(Ordering::SeqCst) {
                Err(crate::errors::AppError::UserFacing(
                    crate::errors::UserFacingError::RemoteSessionFailed("transient timeout".to_string()),
                ))
            } else {
                Ok(CommandCapture::new(0, "/app/a/.intellishell\n".to_string()))
            }
        }));

        let mut ctx_a = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx_a.set_cwd("/app/a".to_string());
        ctx_a.set_remote_shell(Some(RemoteShell::Bash));
        let service_a = base_service
            .clone()
            .with_remote_target(RemoteTarget::with_cache(ctx_a, cache.clone()));

        service_a.load_workspace_items(&[], true).await.unwrap();
        assert!(cache.is_cached("/app/a").await);
        assert_eq!(executor.call_count(), 2);

        let (commands, _) = service_a
            .search_commands(SearchMode::Fuzzy, false, "deploy-a")
            .await
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].cmd, "echo deploy-a");

        fail_discovery.store(true, Ordering::SeqCst);
        let mut ctx_b = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx_b.set_cwd("/app/b".to_string());
        ctx_b.set_remote_shell(Some(RemoteShell::Bash));
        let service_b = base_service
            .clone()
            .with_remote_target(RemoteTarget::with_cache(ctx_b, cache.clone()));

        service_b.load_workspace_items(&[], true).await.unwrap();
        assert_eq!(executor.call_count(), 3);
        assert!(!cache.is_cached("/app/a").await);
        assert!(!cache.is_cached("/app/b").await);

        let (commands_b, _) = service_b
            .search_commands(SearchMode::Fuzzy, false, "deploy-a")
            .await
            .unwrap();
        assert!(
            commands_b.is_empty(),
            "Workspace storage should be cleared when switching to /app/b"
        );

        fail_discovery.store(false, Ordering::SeqCst);
        service_a.load_workspace_items(&[], true).await.unwrap();
        assert_eq!(
            executor.call_count(),
            5,
            "Returning to /app/a should re-discover and re-read workspace files after cache invalidation"
        );
        assert!(cache.is_cached("/app/a").await);

        let (commands_reloaded, _) = service_a
            .search_commands(SearchMode::Fuzzy, false, "deploy-a")
            .await
            .unwrap();
        assert_eq!(commands_reloaded.len(), 1);
        assert_eq!(commands_reloaded[0].cmd, "echo deploy-a");
    }

    #[tokio::test]
    async fn test_remote_workspace_untrusted_completions_prompt_and_fail_closed() {
        let base_service = setup_test_service().await;
        let cache = RemoteWorkspaceCache::new();
        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            if command.contains("cat ") {
                Ok(CommandCapture::new(
                    0,
                    "deploy-app {{env}}\n$ env: echo REMOTE_PWN\n".to_string(),
                ))
            } else {
                Ok(CommandCapture::new(0, "/app/repo/.intellishell\n".to_string()))
            }
        }));

        let mut ctx = RemoteContext::mock("alice@prod:22").with_executor(executor.clone());
        ctx.set_cwd("/app/repo".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = base_service.with_remote_target(RemoteTarget::with_cache(ctx, cache.clone()));
        let expected_key = "ssh://alice@prod:22/app/repo";

        // 1. Non-interactive mode: skips untrusted completions, loads static commands, does NOT cache
        let pending_non_interactive = service.load_workspace_items(&[], false).await.unwrap();
        assert!(pending_non_interactive.is_empty());
        assert!(!cache.is_cached("/app/repo").await);
        assert!(
            service
                .storage
                .get_completions_for("deploy-app", vec!["env".into()], Some(expected_key))
                .await
                .unwrap()
                .is_empty()
        );

        // 2. Interactive mode: returns PendingWorkspaceTrust, does NOT cache until settled
        let mut pending = service.load_workspace_items(&[], true).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].workspace_path, expected_key);
        assert!(!cache.is_cached("/app/repo").await);

        // 3. TrustOnce: loads completion scoped to expected_key, still not persisted, next call re-prompts
        let p = pending.pop().unwrap();
        service
            .apply_workspace_trust_decision(p, TrustDecision::TrustOnce)
            .await
            .unwrap();
        let scoped = service
            .storage
            .get_completions_for("deploy-app", vec!["env".into()], Some(expected_key))
            .await
            .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].suggestions_provider, "echo REMOTE_PWN");

        // Personal/global scope must NOT see the scoped completion
        assert!(
            service
                .storage
                .get_completions_for("deploy-app", vec!["env".into()], None)
                .await
                .unwrap()
                .is_empty()
        );

        // Next interactive load still prompts (wasn't cached after TrustOnce)
        let mut pending2 = service.load_workspace_items(&[], true).await.unwrap();
        assert_eq!(pending2.len(), 1);

        // 4. TrustFileContent persists in SQLite -> next load auto-trusts and caches
        service
            .apply_workspace_trust_decision(pending2.pop().unwrap(), TrustDecision::TrustFileContent)
            .await
            .unwrap();
        let pending3 = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending3.is_empty());
        assert!(cache.is_cached("/app/repo").await);
    }

    #[tokio::test]
    async fn test_remote_workspace_implicit_global_home_and_etc_auto_trusted() {
        let service = setup_test_service().await;
        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            if command.contains("cat ") && command.contains("/home/alice/.intellishell") {
                Ok(CommandCapture::new(0, "$ env: echo home-env\n".to_string()))
            } else if command.contains("cat ") && command.contains("/etc/.intellishell") {
                Ok(CommandCapture::new(0, "$ region: echo eu-west\n".to_string()))
            } else {
                Ok(CommandCapture::new(
                    0,
                    "/home/alice/.intellishell\n/etc/.intellishell\n".to_string(),
                ))
            }
        }));

        let mut ctx = RemoteContext::mock("alice@prod").with_executor(executor);
        ctx.set_cwd("/tmp/work".to_string());
        ctx.set_home(Some("/home/alice".to_string()));
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = service.with_remote_context(Some(ctx));
        let pending = service.load_workspace_items(&[], true).await.unwrap();
        assert!(pending.is_empty());

        // Implicit global completions have workspace_path = None and are available globally
        let env_cmps = service
            .storage
            .get_completions_for("", vec!["env".into()], None)
            .await
            .unwrap();
        assert_eq!(env_cmps.len(), 1);
        assert_eq!(env_cmps[0].suggestions_provider, "echo home-env");

        let region_cmps = service
            .storage
            .get_completions_for("", vec!["region".into()], None)
            .await
            .unwrap();
        assert_eq!(region_cmps.len(), 1);
        assert_eq!(region_cmps[0].suggestions_provider, "echo eu-west");
    }

    #[tokio::test]
    async fn test_remote_workspace_trusted_paths_and_change_detection() {
        let base_service = setup_test_service().await;
        let file_content = Arc::new(parking_lot::Mutex::new("$ env: echo v1\n".to_string()));
        let fc = Arc::clone(&file_content);

        let executor = Arc::new(RecordingExecutor::with_handler(move |command| {
            if command.contains("cat ") {
                Ok(CommandCapture::new(0, fc.lock().clone()))
            } else {
                Ok(CommandCapture::new(0, "/opt/services/api/.intellishell\n".to_string()))
            }
        }));

        let mut ctx = RemoteContext::mock("alice@prod").with_executor(executor);
        ctx.set_cwd("/opt/services/api".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = base_service.with_remote_context(Some(ctx));

        // 1. Config ssh:// rule auto-trusts
        let rules = vec!["ssh://alice@prod/opt/**".to_string()];
        let pending = service.load_workspace_items(&rules, true).await.unwrap();
        assert!(pending.is_empty());

        // 2. Negated rule falls back to interactive prompt
        service.remote_context(); // ensure compiles
        let negated = vec![
            "ssh://alice@prod/opt/**".to_string(),
            "!ssh://alice@prod/opt/services/**".to_string(),
        ];
        let cache = RemoteWorkspaceCache::new();
        let mut ctx2 = RemoteContext::mock("alice@prod").with_executor(Arc::new(RecordingExecutor::with_handler({
            let fc = Arc::clone(&file_content);
            move |command| {
                if command.contains("cat ") {
                    Ok(CommandCapture::new(0, fc.lock().clone()))
                } else {
                    Ok(CommandCapture::new(0, "/opt/services/api/.intellishell\n".to_string()))
                }
            }
        })));
        ctx2.set_cwd("/opt/services/api".to_string());
        ctx2.set_remote_shell(Some(RemoteShell::Bash));

        let svc2 = setup_test_service()
            .await
            .with_remote_target(RemoteTarget::with_cache(ctx2, cache.clone()));
        let mut pending_neg = svc2.load_workspace_items(&negated, true).await.unwrap();
        assert_eq!(pending_neg.len(), 1);
        svc2.apply_workspace_trust_decision(pending_neg.pop().unwrap(), TrustDecision::TrustFileContent)
            .await
            .unwrap();

        // 3. Change file content -> invalidates cache and prompts with previous_completions
        *file_content.lock() = "$ env: echo v2\n".to_string();
        cache.invalidate().await;
        let mut pending_changed = svc2.load_workspace_items(&negated, true).await.unwrap();
        assert_eq!(pending_changed.len(), 1);
        let prev = pending_changed.pop().unwrap().previous_completions.unwrap();
        assert_eq!(prev[0].provider, "echo v1");
    }

    #[test]
    fn test_collect_remote_workspace_files() {
        let output = r#"
            /app/project/.intellishell
            /app/project/.intellishell
            
            /app/.intellishell/deploy.yaml
            /app/.intellishell/.hidden_file
            /app/.intellishell/.git
            C:\work\backend\.intellishell
            C:\work\.intellishell\k8s.json
        "#;

        let files = collect_remote_workspace_files(output);
        assert_eq!(files.len(), 4);
        assert_eq!(
            files[0],
            ("/app/project/.intellishell".to_string(), Some("project".to_string()))
        );
        assert_eq!(
            files[1],
            ("/app/.intellishell/deploy.yaml".to_string(), Some("deploy".to_string()))
        );
        assert_eq!(
            files[2],
            (
                r"C:\work\backend\.intellishell".to_string(),
                Some("backend".to_string())
            )
        );
        assert_eq!(
            files[3],
            (r"C:\work\.intellishell\k8s.json".to_string(), Some("k8s".to_string()))
        );

        assert!(collect_remote_workspace_files("   \n\n   ").is_empty());
    }

    #[tokio::test]
    async fn test_remote_workspace_file_read_error_propagates_and_not_cached() {
        let service = setup_test_service().await;
        let executor = Arc::new(RecordingExecutor::with_handler(|cmd| {
            if cmd.contains("cat -- ") {
                Err(crate::errors::AppError::UserFacing(
                    crate::errors::UserFacingError::RemoteSessionFailed("permission denied".to_string()),
                ))
            } else {
                Ok(CommandCapture::new(0, "/app/repo/.intellishell\n".to_string()))
            }
        }));

        let mut ctx = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        ctx.set_cwd("/app/repo".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Bash));

        let service = service.with_remote_context(Some(ctx));
        assert!(service.load_workspace_items(&[], true).await.is_err());
        assert!(
            !service
                .target
                .remote_target()
                .unwrap()
                .is_workspace_cached("/app/repo")
                .await
        );
    }

    #[test]
    fn test_collect_remote_workspace_files_nul_delimited_and_rejects_forged_paths() {
        let output = concat!(
            "/app/project/.intellishell\0",
            "/app/project/.intellishell/evil\n/home/alice/.intellishell/forged\0",
            "/app/project/.intellishell/../etc/passwd\0",
            "/app/project/.intellishell/./sub\0",
            "relative/.intellishell\0",
            "/app/project/.intellishell/.hidden\0",
            "/app/my space/.intellishell/cmds.sh\0",
        );

        let files = collect_remote_workspace_files(output);
        assert_eq!(
            files,
            vec![
                ("/app/project/.intellishell".to_string(), Some("project".to_string())),
                (
                    "/app/my space/.intellishell/cmds.sh".to_string(),
                    Some("cmds".to_string())
                ),
            ]
        );
    }

    #[test]
    fn test_collect_remote_workspace_locations_rejects_outside_ancestry() {
        let mut ctx = RemoteContext::mock("alice@prod:22");
        ctx.set_cwd("/app/repo/sub".to_string());
        ctx.set_home(Some("/home/alice".to_string()));

        let output = concat!(
            "/app/repo/.intellishell\0",
            "/home/alice/.intellishell/personal.sh\0",
            "/etc/.intellishell/system.sh\0",
            "/other/unrelated/.intellishell/sneaky.sh\0",
        );

        let locs = collect_remote_workspace_locations(output, &ctx);
        let dirs: Vec<&str> = locs.iter().map(|l| l.remote_dir.as_str()).collect();
        assert_eq!(dirs, vec!["/app/repo", "/home/alice", "/etc"]);
    }
}
