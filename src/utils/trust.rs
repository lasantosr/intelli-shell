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
    model::TargetScope,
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

/// Returns `true` if `key` starts with a recognized remote workspace URI scheme (e.g. `ssh://`).
pub fn is_remote_workspace_key(key: &str) -> bool {
    TargetScope::has_remote_scheme(key.trim())
}

/// Normalizes a remote directory path into forward-slash form, trimming surrounding whitespace
/// and trailing slashes (except for `/` or Windows drive roots like `C:/`).
pub fn normalize_remote_dir(remote_dir: &str) -> String {
    let trimmed = remote_dir.trim();
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let is_unc = trimmed.starts_with(r"\\");
    let normalized = trimmed.replace('\\', "/");
    if normalized == "/" {
        return "/".to_string();
    }
    let bytes = normalized.as_bytes();
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return normalized;
    }
    let without_trailing = normalized.trim_end_matches('/');
    if without_trailing.is_empty() && normalized.starts_with('/') {
        "/".to_string()
    } else if without_trailing.len() == 2
        && without_trailing.as_bytes()[0].is_ascii_alphabetic()
        && without_trailing.as_bytes()[1] == b':'
    {
        format!("{without_trailing}/")
    } else if is_unc {
        format!("//{}", without_trailing.trim_start_matches('/'))
    } else {
        without_trailing.to_string()
    }
}

/// Formats a canonical remote workspace storage key from a remote scope key and a remote directory.
pub fn format_remote_workspace_key(scope_key: &str, remote_dir: &str) -> String {
    let norm_dir = normalize_remote_dir(remote_dir);
    let base = scope_key.trim_end_matches('/');
    if norm_dir == "/" {
        format!("{base}/")
    } else if norm_dir.starts_with('/') {
        format!("{base}{norm_dir}")
    } else {
        format!("{base}/{norm_dir}")
    }
}

fn is_unc_prefix(s: &str) -> bool {
    let t = s.trim();
    t.starts_with(r"\\") || (t.starts_with("//") && !t.starts_with("///"))
}

/// Lexically normalizes `.` and `..` segments in a forward-slash remote path, preserving
/// Windows drive prefixes (`C:/`) and UNC prefixes (`//server/share`).
///
/// When `strip_intellishell` is `true`, a trailing `.intellishell` segment is removed.
fn normalize_remote_path_lexically(combined: &str, strip_intellishell: bool, is_unc: bool) -> String {
    let bytes = combined.as_bytes();
    let drive_prefix = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(&combined[..2])
    } else {
        None
    };
    let is_unc = drive_prefix.is_none() && is_unc;
    let is_unix_abs = drive_prefix.is_none() && !is_unc && combined.starts_with('/');
    let min_stack_len = if is_unc { 2 } else { 0 };
    let tail = if let Some(prefix) = drive_prefix {
        combined[prefix.len()..].trim_start_matches('/')
    } else {
        combined
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in tail.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.len() > min_stack_len {
                    stack.pop();
                }
            }
            other => stack.push(other),
        }
    }

    if strip_intellishell && stack.len() > min_stack_len && stack.last().copied() == Some(".intellishell") {
        stack.pop();
    }

    if let Some(prefix) = drive_prefix {
        if stack.is_empty() {
            format!("{prefix}/")
        } else {
            format!("{prefix}/{}", stack.join("/"))
        }
    } else if is_unc {
        format!("//{}", stack.join("/"))
    } else if is_unix_abs {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_string()
    } else {
        stack.join("/")
    }
}

/// Parses an explicit remote `<scheme>://<authority>/<remote_path>` argument (e.g. `ssh://...`) into
/// `(scope, remote_dir, canonical_key)`.
///
/// Strips a trailing `/.intellishell` segment if present (matching local `resolve_workspace_path`).
pub fn parse_remote_workspace_key(raw: &str) -> Result<(TargetScope, String, String)> {
    let trimmed = raw.trim();
    let Some((scheme_prefix, rest)) = TargetScope::split_remote_scheme(trimmed) else {
        return Err(UserFacingError::TrustInvalidPath(trimmed.to_string()).into());
    };
    let Some((authority, path_part)) = rest.split_once('/') else {
        return Err(UserFacingError::TrustInvalidPath(trimmed.to_string()).into());
    };
    let scope = TargetScope::parse_remote_authority(scheme_prefix, authority)?;
    let scope_key = scope.as_storage_key();

    let path_norm = path_part.replace('\\', "/");
    let raw_dir = {
        let bytes = path_norm.as_bytes();
        if (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            && (bytes.len() == 2 || bytes[2] == b'/')
        {
            path_norm
        } else {
            format!("/{path_norm}")
        }
    };

    let is_unc = path_part.starts_with(r"\\");
    let dir = normalize_remote_dir(&normalize_remote_path_lexically(&raw_dir, true, is_unc));
    let key = format_remote_workspace_key(&scope_key, &dir);
    Ok((scope, dir, key))
}

/// Resolves a user-provided remote path (possibly relative, `~`-prefixed, or pointing to `.intellishell`)
/// against `remote_cwd` and optional `remote_home`.
pub fn resolve_remote_dir_from_input(raw: &str, remote_cwd: &str, remote_home: Option<&str>) -> Result<String> {
    let trimmed = raw.trim();
    let replaced = trimmed.replace('\\', "/");

    let (combined, is_unc) = if replaced == "~" {
        let home = remote_home.ok_or_else(|| UserFacingError::TrustInvalidPath(trimmed.to_string()))?;
        (normalize_remote_dir(home), is_unc_prefix(home))
    } else if let Some(sub) = replaced.strip_prefix("~/") {
        let home = remote_home.ok_or_else(|| UserFacingError::TrustInvalidPath(trimmed.to_string()))?;
        let norm_home = normalize_remote_dir(home);
        (
            format!("{}/{}", norm_home.trim_end_matches('/'), sub),
            is_unc_prefix(home),
        )
    } else {
        let bytes = replaced.as_bytes();
        let is_win_abs =
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes.len() == 2 || bytes[2] == b'/');
        if replaced.starts_with('/') || is_win_abs {
            (replaced, is_unc_prefix(trimmed))
        } else {
            let base = normalize_remote_dir(remote_cwd);
            let combined = if base == "/" {
                format!("/{replaced}")
            } else {
                format!("{}/{replaced}", base.trim_end_matches('/'))
            };
            (combined, is_unc_prefix(remote_cwd))
        }
    };

    Ok(normalize_remote_path_lexically(&combined, true, is_unc))
}

/// Returns `true` if `remote_dir` is an implicitly trusted global location on the remote host
/// (`~` or `/etc` / `C:\ProgramData`).
pub fn is_remote_implicit_global_dir(
    remote_dir: &str,
    remote_home: Option<&str>,
    remote_user: Option<&str>,
) -> bool {
    let dir = normalize_remote_dir(remote_dir);

    if dir == "/etc" || dir.eq_ignore_ascii_case("C:/ProgramData") {
        return true;
    }

    if let Some(home) = remote_home {
        let norm_home = normalize_remote_dir(home);
        if dir == norm_home || (norm_home.contains(':') && dir.eq_ignore_ascii_case(&norm_home)) {
            return true;
        }
    } else if let Some(user) = remote_user
        && !user.is_empty()
    {
        if user == "root" && (dir == "/root" || dir == "/Users/root") {
            return true;
        }
        if dir == format!("/home/{user}") || dir == format!("/Users/{user}") {
            return true;
        }
        let win_user = user.rsplit('\\').next().unwrap_or(user);
        let bytes = dir.as_bytes();
        if !win_user.is_empty()
            && bytes.len() >= 9
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2..9].eq_ignore_ascii_case(b"/Users/")
            && dir[9..].eq_ignore_ascii_case(win_user)
        {
            return true;
        }
    }

    false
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

/// Returns a formatted warning if `config` still auto-trusts `workspace_key` (local path or remote workspace key)
/// via implicit global location or `trusted_paths`.
pub fn config_auto_trust_warning_for_target(
    config: &Config,
    workspace_key: &str,
    remote_home: Option<&str>,
    remote_user: Option<&str>,
    remote_is_windows: bool,
) -> Option<String> {
    if is_remote_workspace_key(workspace_key) {
        if let Ok((scope, remote_dir, canon_key)) = parse_remote_workspace_key(workspace_key) {
            let effective_user = remote_user.or_else(|| scope.user());
            if is_remote_implicit_global_dir(&remote_dir, remote_home, effective_user) {
                return Some(format!(
                    "{}Note: {} is an implicitly trusted global location and remains trusted.",
                    config.theme.accent.apply("[Warning] "),
                    canon_key
                ));
            }
            let bytes = remote_dir.as_bytes();
            let looks_like_windows = remote_dir.starts_with("//")
                || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
            if matches_remote_trusted_paths(
                &canon_key,
                remote_home,
                &config.trusted_paths,
                remote_is_windows || looks_like_windows,
            ) {
                return Some(format!(
                    "{}A `trusted_paths` rule in config.toml still auto-trusts `{}`. Add `!{}` to config.toml to \
                     override it.",
                    config.theme.accent.apply("[Warning] "),
                    canon_key,
                    canon_key
                ));
            }
        }
        None
    } else {
        config_auto_trust_warning(config, Path::new(workspace_key))
    }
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

        if is_remote_workspace_key(pattern_part) {
            continue;
        }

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

/// Expands a remote `trusted_paths` rule pattern (e.g. `ssh://...`), supporting optional `/~` or `/~/...`
/// expansion right after the authority when `remote_home` is available.
fn expand_remote_rule_pattern(rule: &str, remote_home: Option<&str>) -> Option<String> {
    let normalized = rule.trim().replace('\\', "/");
    let (scheme_prefix, rest) = TargetScope::split_remote_scheme(&normalized)?;
    let (authority, path_part) = rest.split_once('/')?;
    if authority.is_empty() {
        return None;
    }
    let scope_prefix = format!("{scheme_prefix}{authority}");

    let expanded = if path_part == "~" {
        let home = remote_home?;
        format_remote_workspace_key(&scope_prefix, home)
    } else if let Some(sub) = path_part.strip_prefix("~/") {
        let home = remote_home?;
        let norm_home = normalize_remote_dir(home);
        let joined = format!("{}/{}", norm_home.trim_end_matches('/'), sub);
        format_remote_workspace_key(&scope_prefix, &joined)
    } else if path_part.is_empty() {
        format!("{scope_prefix}/")
    } else {
        let trimmed_path = path_part.trim_end_matches('/');
        if trimmed_path.is_empty() {
            format!("{scope_prefix}/")
        } else {
            format!("{scope_prefix}/{trimmed_path}")
        }
    };

    Some(expanded)
}

/// Evaluates remote rules in `config.trusted_paths` top-to-bottom (last match wins) against a canonical
/// remote workspace key (e.g. `ssh://alice@prod:22/opt/app`).
///
/// Local rules are ignored. Rules starting with `!` before a remote URI negate auto-trust.
pub fn matches_remote_trusted_paths(
    remote_workspace_key: &str,
    remote_home: Option<&str>,
    rules: &[String],
    case_insensitive: bool,
) -> bool {
    let intellishell_key = if remote_workspace_key.ends_with('/') {
        format!("{remote_workspace_key}.intellishell")
    } else {
        format!("{remote_workspace_key}/.intellishell")
    };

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

        if !is_remote_workspace_key(pattern_part) {
            continue;
        }

        let Some(pattern) = expand_remote_rule_pattern(pattern_part, remote_home) else {
            tracing::warn!("Skipping remote trusted_paths rule with invalid syntax or unresolvable home: {raw_rule}");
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

        if glob.is_match(remote_workspace_key) || glob.is_match(&intellishell_key) {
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

    #[test]
    fn test_remote_workspace_key_formatting_and_parsing() {
        assert_eq!(
            format_remote_workspace_key("ssh://alice@prod:22", "/app/my-repo/"),
            "ssh://alice@prod:22/app/my-repo"
        );
        assert_eq!(
            format_remote_workspace_key("ssh://alice@prod", "/"),
            "ssh://alice@prod/"
        );
        assert_eq!(
            format_remote_workspace_key("ssh://alice@win", r"C:\projects\backend\"),
            "ssh://alice@win/C:/projects/backend"
        );

        let (scope, dir, key) = parse_remote_workspace_key("ssh://alice@prod:22/app/my-repo/.intellishell").unwrap();
        assert_eq!(scope.to_string(), "ssh://alice@prod:22");
        assert_eq!(scope.user(), Some("alice"));
        assert_eq!(dir, "/app/my-repo");
        assert_eq!(key, "ssh://alice@prod:22/app/my-repo");

        let (_scope, root_dir, root_key) = parse_remote_workspace_key("SSH://alice@prod/.intellishell").unwrap();
        assert_eq!(root_dir, "/");
        assert_eq!(root_key, "ssh://alice@prod/");

        let (_scope, win_dir, win_key) = parse_remote_workspace_key(r"ssh://alice@win/C:\work\.intellishell").unwrap();
        assert_eq!(win_dir, "C:/work");
        assert_eq!(win_key, "ssh://alice@win/C:/work");

        assert!(parse_remote_workspace_key("ssh://alice@prod").is_err());
        assert!(parse_remote_workspace_key("/local/path").is_err());
    }

    #[test]
    fn test_is_remote_implicit_global_dir() {
        assert!(is_remote_implicit_global_dir("/etc", None, None));
        assert!(is_remote_implicit_global_dir(r"C:\ProgramData", None, None));
        assert!(is_remote_implicit_global_dir(
            "/srv/users/alice/",
            Some("/srv/users/alice"),
            Some("alice")
        ));
        assert!(!is_remote_implicit_global_dir(
            "/srv/users/alice/repos",
            Some("/srv/users/alice"),
            Some("alice")
        ));
        // Fallback when remote_home is unknown
        assert!(is_remote_implicit_global_dir("/home/alice", None, Some("alice")));
        assert!(is_remote_implicit_global_dir("/root", None, Some("root")));
        assert!(is_remote_implicit_global_dir(
            r"C:\Users\alice",
            None,
            Some(r"DESKTOP\Alice")
        ));
        assert!(!is_remote_implicit_global_dir("/app/repo", None, Some("alice")));
    }

    #[test]
    fn test_remote_and_local_trusted_paths_strict_isolation() {
        let rules = vec![
            "/**".to_string(),
            "ssh://alice@prod/opt/**".to_string(),
            "!ssh://alice@prod/opt/untrusted/**".to_string(),
            "ssh://alice@prod/~/repos/**".to_string(),
        ];

        // Remote matcher ignores `/**` and applies `ssh://` rules + remote `~` expansion + `!` negation
        assert!(!matches_remote_trusted_paths(
            "ssh://alice@prod/var/www",
            Some("/home/alice"),
            &rules,
            false,
        ));
        assert!(matches_remote_trusted_paths(
            "ssh://alice@prod/opt/app",
            Some("/home/alice"),
            &rules,
            false,
        ));
        assert!(!matches_remote_trusted_paths(
            "ssh://alice@prod/opt/untrusted/repo",
            Some("/home/alice"),
            &rules,
            false,
        ));
        assert!(matches_remote_trusted_paths(
            "ssh://alice@prod/home/alice/repos/service",
            Some("/home/alice"),
            &rules,
            false,
        ));

        // Local matcher ignores `ssh://` rules
        let ssh_only_rules = vec!["ssh://alice@prod/opt/**".to_string()];
        assert!(!matches_trusted_paths_with_options(
            Path::new("/opt/app"),
            &ssh_only_rules,
            None,
            false,
        ));

        // Windows remote case-insensitivity
        let win_rules = vec!["ssh://alice@win/C:/Repos/**".to_string()];
        assert!(matches_remote_trusted_paths(
            "ssh://alice@win/c:/repos/my-app",
            None,
            &win_rules,
            true,
        ));

        // Offline warning infers Windows case-insensitivity from drive-letter remote path
        let config = Config {
            trusted_paths: win_rules,
            ..Default::default()
        };
        assert!(
            config_auto_trust_warning_for_target(&config, "ssh://alice@win/c:/repos/my-app", None, None, false)
                .is_some()
        );
    }

    #[test]
    fn test_resolve_remote_dir_from_input() {
        assert_eq!(
            resolve_remote_dir_from_input(".", "/app/sub", Some("/home/alice")).unwrap(),
            "/app/sub"
        );
        assert_eq!(
            resolve_remote_dir_from_input("../repo/.intellishell", "/app/sub", Some("/home/alice")).unwrap(),
            "/app/repo"
        );
        assert_eq!(
            resolve_remote_dir_from_input("~/repos/app", "/app/sub", Some("/home/alice")).unwrap(),
            "/home/alice/repos/app"
        );
        assert_eq!(
            resolve_remote_dir_from_input(r"C:\work\api\.intellishell", r"C:\other", None).unwrap(),
            "C:/work/api"
        );
        assert_eq!(
            resolve_remote_dir_from_input(r"\\server\share\repo", "/app", None).unwrap(),
            "//server/share/repo"
        );
        assert_eq!(
            resolve_remote_dir_from_input(r"\\server\share\..\repo", "/app", None).unwrap(),
            "//server/share/repo"
        );
        assert_eq!(
            resolve_remote_dir_from_input("repo", "//server/share/sub", None).unwrap(),
            "//server/share/sub/repo"
        );
        assert_eq!(
            resolve_remote_dir_from_input("///etc/passwd", "/app", None).unwrap(),
            "/etc/passwd"
        );
        assert!(resolve_remote_dir_from_input("~", "/app", None).is_err());
        assert!(resolve_remote_dir_from_input("~/repos", "/app", None).is_err());
    }

    #[test]
    fn test_parse_remote_workspace_key_normalizes_dot_segments() {
        let (_, dir, key) = parse_remote_workspace_key("ssh://user@host/opt/app/../untrusted/x").unwrap();
        assert_eq!(dir, "/opt/untrusted/x");
        assert_eq!(key, "ssh://user@host/opt/untrusted/x");

        let (_, dir2, key2) = parse_remote_workspace_key("ssh://user@host//etc/passwd").unwrap();
        assert_eq!(dir2, "/etc/passwd");
        assert_eq!(key2, "ssh://user@host/etc/passwd");
    }
}
