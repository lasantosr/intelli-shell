use chrono::Local;
use color_eyre::Result;
use crossterm::style::{Attribute, Color, ContentStyle};
use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::TrustListProcess,
    config::{Config, Theme},
    errors::AppError,
    format_error,
    model::{WorkspaceTrustKind, WorkspaceTrustRecord},
    service::IntelliShellService,
};

impl Process for TrustListProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let mut records = match service.list_workspace_trust().await {
            Ok(records) => records,
            Err(AppError::UserFacing(err)) => {
                return Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")));
            }
            Err(AppError::Unexpected(report)) => return Err(report),
        };
        sort_trust_records(&mut records);

        let styles = TrustListStyles::new(&config.theme);
        let mut out = String::new();

        // Config rules section
        out.push_str(&format!(
            "{} {}\n",
            styles.header.apply("Trusted paths"),
            styles.secondary.apply("(from config)")
        ));
        if config.trusted_paths.is_empty() {
            out.push_str(&format!("  {}\n", styles.secondary.apply("(none)")));
        } else {
            for rule in &config.trusted_paths {
                if let Some(pattern) = rule.strip_prefix('!') {
                    out.push_str(&format!(
                        "  {} {}{}\n",
                        styles.deny.apply("•"),
                        styles.deny.apply("!"),
                        styles.primary.apply(escape_control_chars(pattern))
                    ));
                } else {
                    out.push_str(&format!(
                        "  {} {}\n",
                        styles.allow.apply("•"),
                        styles.primary.apply(escape_control_chars(rule))
                    ));
                }
            }
        }

        // Stored decisions section
        out.push_str(&format!(
            "\n{} {}\n",
            styles.header.apply("Stored decisions"),
            styles.secondary.apply("(from internal state)")
        ));
        if records.is_empty() {
            out.push_str(&format!("  {}\n", styles.secondary.apply("(none)")));
        } else {
            for rec in records {
                let updated = rec.updated_at.with_timezone(&Local).format("%Y-%m-%d %H:%M");
                let updated_str = styles.secondary.apply(format!("(updated {updated})"));
                let path = styles.primary.apply(escape_control_chars(&rec.path));

                match rec.kind {
                    WorkspaceTrustKind::FolderAllow => {
                        out.push_str(&format!(
                            "  {} {}  {path}  {updated_str}\n",
                            styles.allow.apply("[ALLOW]"),
                            styles.accent.apply("folder"),
                        ));
                    }
                    WorkspaceTrustKind::FolderDeny => {
                        out.push_str(&format!(
                            "  {}  {}  {path}  {updated_str}\n",
                            styles.deny.apply("[DENY]"),
                            styles.accent.apply("folder"),
                        ));
                    }
                    WorkspaceTrustKind::FileContent { completions, .. } => {
                        out.push_str(&format!(
                            "  {} {}    {path}  {updated_str}\n",
                            styles.allow.apply("[ALLOW]"),
                            styles.accent.apply("file"),
                        ));
                        if completions.is_empty() {
                            out.push_str(&format!("    {}\n", styles.secondary.apply("(0 completions)")));
                        } else {
                            for c in completions {
                                let variable = escape_control_chars(&c.variable);
                                let provider = escape_control_chars(&c.provider);
                                let line = match c.root_cmd {
                                    Some(root) => {
                                        format!("$ ({}) {variable}: {provider}", escape_control_chars(&root))
                                    }
                                    None => format!("$ {variable}: {provider}"),
                                };
                                out.push_str(&format!("    {}\n", styles.secondary.apply(line)));
                            }
                        }
                    }
                }
            }
        }

        Ok(ProcessOutput::success().stdout(out.trim_end().to_string()))
    }
}

/// Escapes ASCII/Unicode control characters (including ESC, newlines, carriage returns) so
/// untrusted workspace strings cannot inject terminal control sequences.
fn escape_control_chars(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// Orders records as: denied folders, allowed folders, allowed files; newest first within each group.
fn sort_trust_records(records: &mut [WorkspaceTrustRecord]) {
    fn kind_rank(kind: &WorkspaceTrustKind) -> u8 {
        match kind {
            WorkspaceTrustKind::FolderDeny => 0,
            WorkspaceTrustKind::FolderAllow => 1,
            WorkspaceTrustKind::FileContent { .. } => 2,
        }
    }

    records.sort_by(|a, b| {
        kind_rank(&a.kind)
            .cmp(&kind_rank(&b.kind))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.path.cmp(&b.path))
    });
}

struct TrustListStyles {
    header: ContentStyle,
    primary: ContentStyle,
    secondary: ContentStyle,
    accent: ContentStyle,
    allow: ContentStyle,
    deny: ContentStyle,
}

impl TrustListStyles {
    fn new(theme: &Theme) -> Self {
        let mut header = theme.primary;
        header.attributes.set(Attribute::Bold);

        let mut allow = ContentStyle::new();
        allow.foreground_color = Some(Color::Green);
        allow.attributes.set(Attribute::Bold);

        let mut deny = theme.destructive;
        deny.attributes.set(Attribute::Bold);

        Self {
            header,
            primary: theme.primary,
            secondary: theme.secondary,
            accent: theme.accent,
            allow,
            deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use uuid::Uuid;

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        process::OutputInfo,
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

    fn extract_output(out: ProcessOutput) -> OutputInfo {
        match out {
            ProcessOutput::Output(info) => info,
            ProcessOutput::Execute { .. } => panic!("Expected Output"),
        }
    }

    #[tokio::test]
    async fn test_trust_list_outputs_rules_and_records() {
        let tmp = TempDirGuard::new("intelli-cli-trust-list");
        let repo_file = tmp.0.join("repo-file");
        let repo_allow = tmp.0.join("repo-allow");
        let repo_deny = tmp.0.join("repo-deny");
        fs::create_dir_all(&repo_file).unwrap();
        fs::create_dir_all(&repo_allow).unwrap();
        fs::create_dir_all(&repo_deny).unwrap();
        let ws_file = repo_file.join(".intellishell");
        fs::write(&ws_file, "$ (git) branch: git branch\n$ env: cat .env\n").unwrap();

        let service = test_service().await;
        service.trust_allow_file(Some(repo_file.clone())).await.unwrap();
        service.trust_allow_folder(Some(repo_allow.clone())).await.unwrap();
        service.trust_deny_folder(Some(repo_deny.clone())).await.unwrap();

        let mut config = Config::default();
        let allow_rule = format!("{}/**", tmp.0.display());
        let deny_rule = format!("!{}/repo-deny", tmp.0.display());
        config.trusted_paths = vec![allow_rule.clone(), deny_rule.clone()];

        let out = extract_output(
            TrustListProcess
                .execute(config, service, CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!out.failed);
        let raw_stdout = out.stdout.unwrap();
        let plain = strip_ansi_escapes::strip_str(&raw_stdout);

        assert!(plain.contains("Trusted paths (from config)"));
        assert!(plain.contains("Stored decisions (from internal state)"));
        assert!(plain.contains(&format!("• {allow_rule}")));
        assert!(plain.contains(&format!("• {deny_rule}")));
        let deny_pos = plain.find(&format!("[DENY]  folder  {}", repo_deny.display())).unwrap();
        let allow_folder_pos = plain
            .find(&format!("[ALLOW] folder  {}", repo_allow.display()))
            .unwrap();
        let allow_file_pos = plain.find(&format!("[ALLOW] file    {}", repo_file.display())).unwrap();
        assert!(deny_pos < allow_folder_pos);
        assert!(allow_folder_pos < allow_file_pos);
        assert!(plain.contains("    $ (git) branch: git branch"));
        assert!(plain.contains("    $ env: cat .env"));
    }

    #[test]
    fn test_sort_trust_records_orders_by_kind_then_newest_date() {
        use chrono::{TimeZone, Utc};

        let t1 = Utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 1, 2, 10, 0, 0).unwrap();

        let mut records = vec![
            WorkspaceTrustRecord {
                path: "/file-old".to_string(),
                kind: WorkspaceTrustKind::FileContent {
                    completions_hash: "h1".to_string(),
                    completions: Vec::new(),
                },
                updated_at: t1,
            },
            WorkspaceTrustRecord {
                path: "/allow-old".to_string(),
                kind: WorkspaceTrustKind::FolderAllow,
                updated_at: t1,
            },
            WorkspaceTrustRecord {
                path: "/deny-old".to_string(),
                kind: WorkspaceTrustKind::FolderDeny,
                updated_at: t1,
            },
            WorkspaceTrustRecord {
                path: "/allow-new".to_string(),
                kind: WorkspaceTrustKind::FolderAllow,
                updated_at: t2,
            },
            WorkspaceTrustRecord {
                path: "/deny-new".to_string(),
                kind: WorkspaceTrustKind::FolderDeny,
                updated_at: t2,
            },
            WorkspaceTrustRecord {
                path: "/file-new".to_string(),
                kind: WorkspaceTrustKind::FileContent {
                    completions_hash: "h2".to_string(),
                    completions: Vec::new(),
                },
                updated_at: t2,
            },
        ];

        sort_trust_records(&mut records);

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/deny-new",
                "/deny-old",
                "/allow-new",
                "/allow-old",
                "/file-new",
                "/file-old",
            ]
        );
    }

    #[tokio::test]
    async fn test_trust_list_empty_sections() {
        let service = test_service().await;
        let config = Config {
            trusted_paths: Vec::new(),
            ..Default::default()
        };

        let out = extract_output(
            TrustListProcess
                .execute(config, service, CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!out.failed);
        let plain = strip_ansi_escapes::strip_str(out.stdout.unwrap());
        assert_eq!(
            plain,
            "Trusted paths (from config)\n  (none)\n\nStored decisions (from internal state)\n  (none)"
        );
    }

    #[tokio::test]
    async fn test_trust_list_escapes_control_sequences_in_provider() {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        let service = IntelliShellService::new(
            storage.clone(),
            SearchTuning::default(),
            AiConfig::default(),
            std::env::temp_dir(),
            false,
        );
        let json = serde_json::to_string(&vec![crate::model::TrustedCompletion {
            root_cmd: Some("git".to_string()),
            variable: "branch".to_string(),
            provider: "echo ok\x1b[31mFAKE\n[ALLOW]".to_string(),
        }])
        .unwrap();
        storage
            .upsert_workspace_file_trust("/tmp/repo", "hash", &json)
            .await
            .unwrap();

        let config = Config {
            trusted_paths: vec![
                "/tmp/allow\x1b[31mFAKE\n[DENY]".to_string(),
                "!/tmp/deny\x1b[32mFAKE\r\n[ALLOW]".to_string(),
            ],
            ..Default::default()
        };

        let out = extract_output(
            TrustListProcess
                .execute(config, service, CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!out.failed);
        let stdout = out.stdout.unwrap();
        assert!(!stdout.contains("\x1b[31mFAKE"));
        assert!(!stdout.contains("\x1b[32mFAKE"));
        assert!(stdout.contains(r"\u{1b}[31mFAKE\n[DENY]"));
        assert!(stdout.contains(r"\u{1b}[32mFAKE\r\n[ALLOW]"));
        assert!(stdout.contains(r"\u{1b}[31mFAKE\n[ALLOW]"));
    }
}
