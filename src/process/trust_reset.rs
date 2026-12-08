use std::path::Path;

use color_eyre::Result;
use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::TrustResetProcess, config::Config, errors::AppError, format_error, format_msg, service::IntelliShellService,
    utils::config_auto_trust_warning,
};

impl Process for TrustResetProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        if self.all {
            match service.trust_reset_all().await {
                Ok(count) => Ok(ProcessOutput::success()
                    .stderr(format_msg!(config.theme, "Reset {count} workspace trust entry(ies)"))),
                Err(AppError::UserFacing(err)) => {
                    Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))
                }
                Err(AppError::Unexpected(report)) => Err(report),
            }
        } else {
            match service.trust_reset_path(self.path).await {
                Ok((path, count)) => {
                    let mut msg = if count == 0 {
                        format_msg!(
                            config.theme,
                            "No stored trust entry found for {}",
                            config.theme.secondary.apply(&path)
                        )
                    } else {
                        format_msg!(
                            config.theme,
                            "Reset trust state for {}",
                            config.theme.secondary.apply(&path)
                        )
                    };
                    if let Some(warn) = config_auto_trust_warning(&config, Path::new(&path)) {
                        msg.push('\n');
                        msg.push_str(&warn);
                    }
                    Ok(ProcessOutput::success().stderr(msg))
                }
                Err(AppError::UserFacing(err)) => {
                    Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))
                }
                Err(AppError::Unexpected(report)) => Err(report),
            }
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
    async fn test_trust_reset_path_and_all() {
        let tmp = TempDirGuard::new("intelli-cli-trust-reset");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let service = test_service().await;
        let config = Config {
            trusted_paths: vec![format!("{}/**", tmp.0.display())],
            ..Default::default()
        };

        // 1. trust reset single path (with warning because config rule still matches)
        service.trust_allow_folder(Some(repo_dir.clone())).await.unwrap();
        let out = extract_output(
            TrustResetProcess {
                path: Some(repo_dir.clone()),
                all: false,
            }
            .execute(config.clone(), service.clone(), CancellationToken::new())
            .await
            .unwrap(),
        );
        assert!(!out.failed);
        assert!(out.stderr.unwrap().contains("config.toml"));
        assert!(service.list_workspace_trust().await.unwrap().is_empty());

        // 2. trust reset --all clears everything
        service.trust_allow_folder(Some(repo_dir)).await.unwrap();
        let out = extract_output(
            TrustResetProcess { path: None, all: true }
                .execute(config, service.clone(), CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!out.failed);
        assert!(service.list_workspace_trust().await.unwrap().is_empty());
    }
}
