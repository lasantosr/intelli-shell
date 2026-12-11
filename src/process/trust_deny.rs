use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::TrustDenyProcess, config::Config, errors::Result, format_msg, service::IntelliShellService,
    utils::config_auto_trust_warning_for_target,
};

impl Process for TrustDenyProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let path = service.trust_deny_folder(self.path).await?;
        let mut msg = format_msg!(
            config.theme,
            "Denied workspace folder {}",
            config.theme.secondary.apply(&path)
        );
        let remote_ctx = service.remote_context();
        if let Some(warn) = config_auto_trust_warning_for_target(
            &config,
            &path,
            remote_ctx.and_then(|c| c.home()),
            remote_ctx.and_then(|c| c.user()),
            remote_ctx.is_some_and(|c| c.os_info() == "Windows"),
        ) {
            msg.push('\n');
            msg.push_str(&warn);
        }
        Ok(ProcessOutput::success().stderr(msg))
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
    async fn test_trust_deny_warns_on_config_auto_trust() {
        let tmp = TempDirGuard::new("intelli-cli-trust-deny");
        let repo_dir = tmp.0.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let service = test_service().await;
        let config = Config {
            trusted_paths: vec![format!("{}/**", tmp.0.display())],
            ..Default::default()
        };

        let out = extract_output(
            TrustDenyProcess { path: Some(repo_dir) }
                .execute(config, service.clone(), CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!out.failed);
        assert!(out.stderr.unwrap().contains("config.toml"));
        let list = service.list_workspace_trust().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, WorkspaceTrustKind::FolderDeny);
    }
}
