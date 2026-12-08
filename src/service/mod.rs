use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    pin::pin,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use futures_util::StreamExt;
use semver::Version;
use tokio::fs::File;
use tracing::instrument;
use walkdir::WalkDir;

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
    model::{CATEGORY_WORKSPACE, ImportExportItem, SOURCE_WORKSPACE},
    service::{import::parse_import_items, trust::WorkspaceTrustResolution},
    storage::SqliteStorage,
    utils::{get_working_dir, home_intellishell_path, is_implicit_global_location, system_intellishell_path},
};

mod ai;
mod command;
mod completion;
mod export;
mod import;
mod release;
mod trust;
mod variable;
mod version;

#[cfg(feature = "tldr")]
mod tldr;

pub use ai::AiFixProgress;
pub use completion::{FORBIDDEN_COMPLETION_ROOT_CMD_CHARS, FORBIDDEN_COMPLETION_VARIABLE_CHARS};
#[cfg(feature = "tldr")]
pub use tldr::{RepoStatus, TldrFetchProgress};
pub use trust::{PendingWorkspaceTrust, TrustDecision};

/// Service for managing user commands in IntelliShell
#[derive(Clone)]
pub struct IntelliShellService {
    check_updates: bool,
    storage: SqliteStorage,
    tuning: SearchTuning,
    ai: AiConfig,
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
            #[cfg(feature = "tldr")]
            tldr_repo_path: data_dir.as_ref().join("tldr"),
            version_check_state: Arc::new(Mutex::new(version::VersionCheckState::NotStarted)),
        }
    }

    #[cfg(debug_assertions)]
    pub async fn query(&self, sql: String) -> crate::errors::Result<String> {
        self.storage.query(sql).await
    }

    /// Loads workspace commands and completions from `.intellishell` files using a built-in search hierarchy.
    ///
    /// Search order:
    /// 1. Local workspace: searches upward from current directory until `.git` or filesystem root
    /// 2. Home directory: `~/.intellishell` (file or directory, implicitly trusted and global scope)
    /// 3. System-wide: `/etc/.intellishell` (Unix) or `C:\ProgramData\.intellishell` (Windows, implicitly trusted and
    ///    global scope)
    ///
    /// Static commands from all discovered workspace files are always loaded. Completions from local workspace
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

        let working_dir = PathBuf::from(get_working_dir());
        let workspace_locations =
            tokio::task::spawn_blocking(move || find_workspace_locations(&working_dir, true)).await?;
        self.load_workspace_locations(workspace_locations, trusted_paths, interactive)
            .await
    }

    pub(crate) async fn load_workspace_locations(
        &self,
        workspace_locations: Vec<WorkspaceLocation>,
        trusted_paths: &[String],
        interactive: bool,
    ) -> Result<Vec<PendingWorkspaceTrust>> {
        if workspace_locations.is_empty() {
            tracing::debug!("No workspace files were found");
            return Ok(Vec::new());
        }

        // Set up the temporary tables in the database
        self.storage.setup_workspace_storage().await?;

        let mut pending_prompts = Vec::new();

        for location in workspace_locations {
            let mut commands = Vec::new();
            let mut completions = Vec::new();

            for (workspace_file, tag_name) in &location.files {
                let file = File::open(workspace_file).await?;
                let tag = format!("#{}", tag_name.as_deref().unwrap_or("workspace"));
                let mut items_stream = pin!(parse_import_items(
                    file,
                    vec![tag],
                    CATEGORY_WORKSPACE,
                    SOURCE_WORKSPACE
                ));
                while let Some(item_res) = items_stream.next().await {
                    match item_res? {
                        ImportExportItem::Command(cmd) => commands.push(cmd),
                        ImportExportItem::Completion(cmp) => completions.push(cmp),
                    }
                }
            }

            let scoped_workspace_path = if location.implicit_global {
                None
            } else {
                Some(location.workspace_path.to_string_lossy().into_owned())
            };

            // Static commands always load
            match self
                .storage
                .import_workspace_commands(commands, scoped_workspace_path.clone())
                .await
            {
                Ok(stats) => {
                    tracing::info!(
                        "Loaded {} commands from workspace {}",
                        stats.commands_imported,
                        location.workspace_path.display()
                    );
                }
                Err(err) => {
                    tracing::error!(
                        "Failed to load workspace commands from {}",
                        location.workspace_path.display()
                    );
                    return Err(err);
                }
            }

            if completions.is_empty() {
                continue;
            }

            if location.implicit_global {
                let stats = self.storage.import_workspace_completions(completions, None).await?;
                tracing::info!(
                    "Loaded {} global completions from {}",
                    stats.completions_imported,
                    location.workspace_path.display()
                );
                continue;
            }

            match self
                .resolve_workspace_trust(&location.workspace_path, completions, trusted_paths)
                .await?
            {
                WorkspaceTrustResolution::Trusted(trusted_completions) => {
                    let stats = self
                        .storage
                        .import_workspace_completions(trusted_completions, scoped_workspace_path)
                        .await?;
                    tracing::info!(
                        "Loaded {} completions from trusted workspace {}",
                        stats.completions_imported,
                        location.workspace_path.display()
                    );
                }
                WorkspaceTrustResolution::Denied => {
                    tracing::debug!(
                        "Silently skipping completions from denied workspace {}",
                        location.workspace_path.display()
                    );
                }
                WorkspaceTrustResolution::NeedsPrompt(pending) => {
                    if interactive {
                        pending_prompts.push(pending);
                    } else {
                        tracing::warn!(
                            "Skipping untrusted workspace completions in {} (run `intelli-shell trust allow` to trust)",
                            pending.workspace_path
                        );
                    }
                }
            }
        }

        Ok(pending_prompts)
    }
}

/// A discovered `.intellishell` location (single file or directory treated as a logical unit).
pub(crate) struct WorkspaceLocation {
    pub workspace_path: PathBuf,
    pub files: Vec<(PathBuf, Option<String>)>,
    pub implicit_global: bool,
}

/// Searches for `.intellishell` locations using the built-in hierarchy.
pub(crate) fn find_workspace_locations(working_dir: &Path, include_globals: bool) -> Vec<WorkspaceLocation> {
    let mut result = Vec::new();
    let mut seen_workspaces = HashSet::new();
    let mut seen_files = HashSet::new();

    // 1. Search upwards from working directory until `.git` or filesystem root
    let mut current = Some(working_dir);
    tracing::debug!(
        "Searching for workspace .intellishell file or folder from working dir: {}",
        working_dir.display()
    );
    while let Some(workspace_path_raw) = current {
        if workspace_path_raw.join(".intellishell").exists() {
            if let Some(loc) =
                build_workspace_location(workspace_path_raw, false, &mut seen_workspaces, &mut seen_files)
            {
                result.push(loc);
            }
            break;
        }

        if workspace_path_raw.join(".git").is_dir() {
            // Workspace boundary found
            break;
        }

        current = workspace_path_raw.parent();
    }

    if include_globals {
        // 2. Search in home directory
        if let Some(home_candidate) = home_intellishell_path() {
            tracing::debug!(
                "Searching for .intellishell file or folder in home dir: {}",
                home_candidate.display()
            );
            if home_candidate.exists()
                && let Some(workspace_path_raw) = home_candidate.parent()
                && let Some(loc) =
                    build_workspace_location(workspace_path_raw, true, &mut seen_workspaces, &mut seen_files)
            {
                result.push(loc);
            }
        }

        // 3. Search in system-wide location
        let system_candidate = system_intellishell_path();
        tracing::debug!(
            "Searching for .intellishell file or folder system-wide: {}",
            system_candidate.display()
        );
        if system_candidate.exists()
            && let Some(workspace_path_raw) = system_candidate.parent()
            && let Some(loc) = build_workspace_location(workspace_path_raw, true, &mut seen_workspaces, &mut seen_files)
        {
            result.push(loc);
        }
    }

    result
}

fn build_workspace_location(
    workspace_path_raw: &Path,
    implicit_global: bool,
    seen_workspaces: &mut HashSet<PathBuf>,
    seen_files: &mut HashSet<PathBuf>,
) -> Option<WorkspaceLocation> {
    let Ok(workspace_path) = fs::canonicalize(workspace_path_raw) else {
        tracing::warn!(
            "Failed to canonicalize workspace path: {}",
            workspace_path_raw.display()
        );
        return None;
    };
    let intellishell_path = workspace_path.join(".intellishell");
    let implicit_global = implicit_global || is_implicit_global_location(&workspace_path);
    if !seen_workspaces.insert(workspace_path.clone()) {
        tracing::trace!("Skipping duplicate workspace: {}", workspace_path.display());
        return None;
    }

    let mut files = Vec::new();
    collect_intellishell_files_from_location(&intellishell_path, seen_files, &mut files);
    if files.is_empty() {
        return None;
    }

    Some(WorkspaceLocation {
        workspace_path,
        files,
        implicit_global,
    })
}

/// Collects `.intellishell` files from a given path, handling both single files and directories.
///
/// - If the path is a file, it's added directly. The tag is the parent folder's name.
/// - If the path is a directory, this function recursively finds all non-hidden files within it. The tag for each file
///   is its own filename stem.
///
/// Duplicates are skipped based on canonical file paths in `seen_files`.
pub(super) fn collect_intellishell_files_from_location(
    intellishell_path: &Path,
    seen_files: &mut HashSet<PathBuf>,
    result: &mut Vec<(PathBuf, Option<String>)>,
) {
    if intellishell_path.is_file() {
        // Handle the case where `.intellishell` is a single file.
        let canon = fs::canonicalize(intellishell_path).unwrap_or_else(|_| intellishell_path.to_path_buf());
        if seen_files.insert(canon.clone()) {
            let folder_name = intellishell_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(String::from);
            result.push((canon, folder_name));
        } else {
            tracing::trace!("Skipping duplicate workspace file: {}", intellishell_path.display());
        }
    } else if intellishell_path.is_dir() {
        // Use `walkdir` to recursively iterate through the directory.
        // `min_depth(1)` skips the root directory itself.
        for entry in WalkDir::new(intellishell_path)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let entry_path = entry.path();
            let file_name = entry.file_name().to_string_lossy();
            // Process the entry if it's a file and not a hidden file
            if entry_path.is_file() && !file_name.starts_with('.') {
                let canon_entry = fs::canonicalize(entry_path).unwrap_or_else(|_| entry_path.to_path_buf());
                if seen_files.insert(canon_entry) {
                    let tag = entry_path.file_stem().and_then(|n| n.to_str()).map(String::from);
                    result.push((entry_path.to_path_buf(), tag));
                } else {
                    tracing::trace!("Skipping duplicate workspace file: {}", entry_path.display());
                }
            }
        }
    }
}
