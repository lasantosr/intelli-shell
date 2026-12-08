use color_eyre::Result;
use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::TrustAllowProcess, config::Config, errors::AppError, format_error, format_msg, service::IntelliShellService,
};

impl Process for TrustAllowProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        if self.file {
            match service.trust_allow_file(self.path).await {
                Ok((path, count)) => Ok(ProcessOutput::success().stderr(format_msg!(
                    config.theme,
                    "Trusted {} completion(s) for content of {}",
                    count,
                    config.theme.secondary.apply(&path)
                ))),
                Err(AppError::UserFacing(err)) => {
                    Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))
                }
                Err(AppError::Unexpected(report)) => Err(report),
            }
        } else {
            match service.trust_allow_folder(self.path).await {
                Ok(path) => Ok(ProcessOutput::success().stderr(format_msg!(
                    config.theme,
                    "Trusted workspace folder {}",
                    config.theme.secondary.apply(&path)
                ))),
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

    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        model::WorkspaceTrustKind,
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
    async fn test_trust_allow_file_and_folder() {
        let tmp = TempDirGuard::new("intelli-cli-trust-allow");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let ws_file = repo_dir.join(".intellishell");
        fs::write(&ws_file, "$ (git) branch: git branch\n").unwrap();

        let service = test_service().await;
        let config = Config::default();

        // 1. trust allow --file
        let out = extract_output(
            TrustAllowProcess {
                path: Some(repo_dir.clone()),
                file: true,
            }
            .execute(config.clone(), service.clone(), CancellationToken::new())
            .await
            .unwrap(),
        );
        assert!(!out.failed);
        let list = service.list_workspace_trust().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(matches!(list[0].kind, WorkspaceTrustKind::FileContent { .. }));

        // 2. trust allow (folder) replaces file_content with folder_allow
        let out = extract_output(
            TrustAllowProcess {
                path: Some(repo_dir),
                file: false,
            }
            .execute(config, service.clone(), CancellationToken::new())
            .await
            .unwrap(),
        );
        assert!(!out.failed);
        let list = service.list_workspace_trust().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, WorkspaceTrustKind::FolderAllow);
    }
}
