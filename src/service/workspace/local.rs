//! Local filesystem workspace discovery, trust evaluation, and loading.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    pin::pin,
};

use futures_util::StreamExt;
use tokio::fs::File;
use walkdir::WalkDir;

use super::TrustOutcome;
use crate::{
    errors::Result,
    model::{CATEGORY_WORKSPACE, ImportExportItem, SOURCE_WORKSPACE},
    service::{IntelliShellService, PendingWorkspaceTrust, import::parse_import_items},
    utils::{get_working_dir, home_intellishell_path, is_implicit_global_location, system_intellishell_path},
};

/// A discovered `.intellishell` location (single file or directory treated as a logical unit).
pub(crate) struct WorkspaceLocation {
    pub workspace_path: PathBuf,
    pub files: Vec<(PathBuf, Option<String>)>,
    pub implicit_global: bool,
}

impl IntelliShellService {
    pub(super) async fn load_local_workspace_items(
        &self,
        trusted_paths: &[String],
        interactive: bool,
    ) -> Result<Vec<PendingWorkspaceTrust>> {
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

            let display_label = location.workspace_path.display().to_string();
            let scoped_workspace_path = if location.implicit_global {
                None
            } else {
                Some(location.workspace_path.to_string_lossy().into_owned())
            };

            // Static commands always load
            self.import_workspace_commands_for_location(commands, scoped_workspace_path.clone(), &display_label)
                .await?;

            if completions.is_empty() {
                continue;
            }

            if location.implicit_global {
                self.import_global_workspace_completions(completions, &display_label)
                    .await?;
                continue;
            }

            let resolution = self
                .resolve_workspace_trust(&location.workspace_path, completions, trusted_paths)
                .await?;
            if let TrustOutcome::Pending(pending) = self
                .apply_workspace_trust_resolution(resolution, scoped_workspace_path, &display_label, interactive)
                .await?
            {
                pending_prompts.push(pending);
            }
        }

        Ok(pending_prompts)
    }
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
pub(crate) fn collect_intellishell_files_from_location(
    intellishell_path: &Path,
    seen_files: &mut HashSet<PathBuf>,
    result: &mut Vec<(PathBuf, Option<String>)>,
) {
    if intellishell_path.is_file() {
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
        for entry in WalkDir::new(intellishell_path)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let entry_path = entry.path();
            let file_name = entry.file_name().to_string_lossy();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collect_intellishell_single_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join("my-project");
        std::fs::create_dir(&project_dir).unwrap();
        let intellishell_file = project_dir.join(".intellishell");
        std::fs::write(&intellishell_file, "# command\necho hi\n").unwrap();

        let mut seen = HashSet::new();
        let mut results = Vec::new();
        collect_intellishell_files_from_location(&intellishell_file, &mut seen, &mut results);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, fs::canonicalize(&intellishell_file).unwrap());
        assert_eq!(results[0].1.as_deref(), Some("my-project"));
    }

    #[test]
    fn test_collect_intellishell_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let intellishell_dir = temp_dir.path().join(".intellishell");
        std::fs::create_dir(&intellishell_dir).unwrap();
        let script = intellishell_dir.join("docker.toml");
        std::fs::write(&script, "# docker commands\n").unwrap();
        let hidden = intellishell_dir.join(".hidden");
        std::fs::write(&hidden, "hidden\n").unwrap();

        let mut seen = HashSet::new();
        let mut results = Vec::new();
        collect_intellishell_files_from_location(&intellishell_dir, &mut seen, &mut results);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, script);
        assert_eq!(results[0].1.as_deref(), Some("docker"));
    }
}
