use std::{
    fs,
    path::{Path, PathBuf},
};

use directories::BaseDirs;
use globset::GlobBuilder;

use super::get_working_dir;
use crate::{
    config::Config,
    errors::{Result, UserFacingError},
};

/// Returns the implicit global `.intellishell` path in the user's home directory, if available.
pub fn home_intellishell_path() -> Option<PathBuf> {
    BaseDirs::new().map(|b| b.home_dir().join(".intellishell"))
}

/// Returns the implicit global system-wide `.intellishell` path.
pub fn system_intellishell_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let program_data = std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        program_data.join(".intellishell")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/etc/.intellishell")
    }
}

/// Returns `true` if `workspace_path` is one of the implicitly trusted global locations
/// (`~` or `/etc` / `C:\ProgramData`).
pub fn is_implicit_global_location(workspace_path: &Path) -> bool {
    if let Some(home_dir) = home_intellishell_path().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let canon_home = fs::canonicalize(&home_dir).unwrap_or(home_dir);
        if workspace_path == canon_home {
            return true;
        }
    }
    if let Some(sys_dir) = system_intellishell_path().parent() {
        let canon_sys = fs::canonicalize(sys_dir).unwrap_or_else(|_| sys_dir.to_path_buf());
        if workspace_path == canon_sys {
            return true;
        }
    }
    false
}

/// Resolves a user-provided path (or current working directory) into a canonical workspace directory path.
///
/// Accepts either a workspace directory or a `.intellishell` file/directory inside it.
pub async fn resolve_workspace_path(path: Option<PathBuf>) -> Result<PathBuf> {
    let workspace_path_raw = path.unwrap_or_else(|| PathBuf::from(get_working_dir()));
    if !tokio::fs::try_exists(&workspace_path_raw).await.unwrap_or(false) {
        return Err(UserFacingError::TrustPathNotFound(workspace_path_raw.display().to_string()).into());
    }

    if workspace_path_raw.file_name().and_then(|n| n.to_str()) == Some(".intellishell") {
        let parent = match workspace_path_raw.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        return tokio::fs::canonicalize(parent)
            .await
            .map_err(|_| UserFacingError::TrustInvalidPath(workspace_path_raw.display().to_string()).into());
    }

    let resolved = tokio::fs::canonicalize(&workspace_path_raw)
        .await
        .map_err(|_| UserFacingError::TrustPathNotFound(workspace_path_raw.display().to_string()))?;

    if resolved.file_name().and_then(|n| n.to_str()) == Some(".intellishell") {
        resolved
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| UserFacingError::TrustInvalidPath(resolved.display().to_string()).into())
    } else if tokio::fs::metadata(&resolved).await.is_ok_and(|m| m.is_file()) {
        Err(UserFacingError::TrustInvalidPath(resolved.display().to_string()).into())
    } else {
        Ok(resolved)
    }
}

/// Returns a formatted warning if `config` still auto-trusts `workspace_path` via implicit global location or
/// `trusted_paths`.
pub fn config_auto_trust_warning(config: &Config, workspace_path: &Path) -> Option<String> {
    if is_implicit_global_location(workspace_path) {
        return Some(format!(
            "{}Note: {} is an implicitly trusted global location and remains trusted.",
            config.theme.accent.apply("[Warning] "),
            workspace_path.display()
        ));
    }
    if matches_trusted_paths(workspace_path, &config.trusted_paths) {
        return Some(format!(
            "{}A `trusted_paths` rule in config.toml still auto-trusts `{}`. Add `!{}` to config.toml to override it.",
            config.theme.accent.apply("[Warning] "),
            workspace_path.display(),
            workspace_path.display()
        ));
    }
    None
}

/// Normalizes a path into a forward-slash string for glob matching, stripping Windows extended-length
/// `\\?\` and `\\?\UNC\` prefixes if present.
fn normalize_path_for_glob(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else {
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        stripped.replace('\\', "/")
    }
}

/// Expands a leading `~` or `~/` in a rule using the given home directory (or `BaseDirs` if not provided).
fn expand_rule_pattern(rule: &str, home_dir: Option<&Path>) -> Option<String> {
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let expanded = if normalized == "~" {
        normalize_path_for_glob(home_dir?)
    } else if let Some(rest) = normalized.strip_prefix("~/") {
        let home_str = normalize_path_for_glob(home_dir?);
        format!("{}/{}", home_str.trim_end_matches('/'), rest)
    } else {
        normalized
    };

    // Trim trailing slash unless it's the filesystem root
    if expanded.len() > 1 {
        Some(expanded.trim_end_matches('/').to_string())
    } else {
        Some(expanded)
    }
}

/// Evaluates `config.trusted_paths` rules top-to-bottom (last match wins) against a canonicalized workspace
/// directory path.
///
/// Rules starting with `!` negate auto-trust so the path falls back to SQLite / interactive prompting.
pub fn matches_trusted_paths(workspace_path: &Path, rules: &[String]) -> bool {
    let canonical_home = BaseDirs::new().map(|b| {
        let home = b.home_dir();
        fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
    });
    matches_trusted_paths_with_home(workspace_path, rules, canonical_home.as_deref())
}

fn matches_trusted_paths_with_home(workspace_path: &Path, rules: &[String], home_dir: Option<&Path>) -> bool {
    matches_trusted_paths_with_options(workspace_path, rules, home_dir, cfg!(windows))
}

fn matches_trusted_paths_with_options(
    workspace_path: &Path,
    rules: &[String],
    home_dir: Option<&Path>,
    case_insensitive: bool,
) -> bool {
    let ws_norm = normalize_path_for_glob(workspace_path);
    let intellishell_norm = normalize_path_for_glob(&workspace_path.join(".intellishell"));

    let mut matched: Option<bool> = None;

    for raw_rule in rules {
        let trimmed = raw_rule.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (negated, pattern_part) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest)
        } else {
            (false, trimmed)
        };

        let Some(pattern) = expand_rule_pattern(pattern_part, home_dir) else {
            tracing::warn!("Skipping trusted_paths rule with unresolvable home directory: {raw_rule}");
            continue;
        };

        let glob = match GlobBuilder::new(&pattern)
            .literal_separator(true)
            .case_insensitive(case_insensitive)
            .build()
        {
            Ok(g) => g.compile_matcher(),
            Err(err) => {
                tracing::warn!("Invalid glob pattern in trusted_paths '{raw_rule}': {err}");
                continue;
            }
        };

        if glob.is_match(&ws_norm) || glob.is_match(&intellishell_norm) {
            matched = Some(!negated);
        }
    }

    matched.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trusted_paths_positive_negation_and_reallow() {
        let home = Path::new("/home/alice");
        let rules = vec![
            "~/repos/**".to_string(),
            "!~/repos/GitHub/**".to_string(),
            "~/repos/GitHub/my-user/**".to_string(),
        ];

        // Positive match under ~/repos/**
        assert!(matches_trusted_paths_with_home(
            Path::new("/home/alice/repos/internal"),
            &rules,
            Some(home),
        ));

        // Negated under ~/repos/GitHub/**
        assert!(!matches_trusted_paths_with_home(
            Path::new("/home/alice/repos/GitHub/evil"),
            &rules,
            Some(home),
        ));

        // Re-allowed under ~/repos/GitHub/my-user/**
        assert!(matches_trusted_paths_with_home(
            Path::new("/home/alice/repos/GitHub/my-user/proj"),
            &rules,
            Some(home),
        ));

        // Unrelated path
        assert!(!matches_trusted_paths_with_home(
            Path::new("/tmp/untrusted"),
            &rules,
            Some(home),
        ));
    }

    #[test]
    fn test_trusted_paths_exact_folder_is_non_recursive() {
        let rules = vec!["/work/project".to_string()];

        assert!(matches_trusted_paths_with_home(
            Path::new("/work/project"),
            &rules,
            None,
        ));

        // Nested subfolder is NOT matched by exact non-glob folder rule
        assert!(!matches_trusted_paths_with_home(
            Path::new("/work/project/sub"),
            &rules,
            None,
        ));
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(&path).unwrap())
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn test_resolve_workspace_path_handles_directories_files_and_dot() {
        let tmp = TempDirGuard::new("resolve-ws");
        let repo_a = tmp.0.join("repo-a");
        let intellishell_dir = repo_a.join(".intellishell");
        let other_file = repo_a.join("notes.txt");
        fs::create_dir_all(&intellishell_dir).unwrap();
        fs::write(&other_file, "hello").unwrap();

        assert_eq!(resolve_workspace_path(Some(repo_a.clone())).await.unwrap(), repo_a);
        assert_eq!(
            resolve_workspace_path(Some(intellishell_dir.clone())).await.unwrap(),
            repo_a
        );
        assert_eq!(
            resolve_workspace_path(Some(intellishell_dir.join("."))).await.unwrap(),
            repo_a
        );
        assert!(resolve_workspace_path(Some(other_file)).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_resolve_workspace_path_symlinked_intellishell_uses_actual_parent() {
        let tmp = TempDirGuard::new("resolve-ws-symlink");
        let repo_a = tmp.0.join("repo-a");
        let repo_b = tmp.0.join("repo-b");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();

        let target_file = repo_b.join("shared-completions");
        fs::write(&target_file, "").unwrap();
        let symlink_intellishell = repo_a.join(".intellishell");
        std::os::unix::fs::symlink(&target_file, &symlink_intellishell).unwrap();

        assert_eq!(resolve_workspace_path(Some(symlink_intellishell)).await.unwrap(), repo_a);

        // A differently-named symlink pointing to repo-b/.intellishell resolves to repo-b
        let repo_b_intellishell = repo_b.join(".intellishell");
        fs::write(&repo_b_intellishell, "").unwrap();
        let custom_symlink = repo_a.join("custom-link");
        std::os::unix::fs::symlink(&repo_b_intellishell, &custom_symlink).unwrap();

        assert_eq!(resolve_workspace_path(Some(custom_symlink)).await.unwrap(), repo_b);
    }

    #[test]
    fn test_normalize_path_for_glob_strips_windows_prefixes() {
        assert_eq!(
            normalize_path_for_glob(Path::new(r"\\?\C:\Users\Alice\repo")),
            "C:/Users/Alice/repo"
        );
        assert_eq!(
            normalize_path_for_glob(Path::new(r"\\?\UNC\server\share\repo")),
            "//server/share/repo"
        );
    }

    #[test]
    fn test_trusted_paths_case_insensitive_matching() {
        let rules = vec!["C:/Users/Alice/Repos/**".to_string()];
        assert!(matches_trusted_paths_with_options(
            Path::new("c:/users/alice/repos/my-project"),
            &rules,
            None,
            true,
        ));
    }
}
