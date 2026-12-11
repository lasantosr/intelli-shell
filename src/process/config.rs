//! Pre-flight execution logic for the `config` subcommand.

use tokio_util::sync::CancellationToken;

use crate::{
    cli::ConfigProcess,
    config::Config,
    errors::{AppError, Result},
    format_error,
    process::{Process, ProcessOutput},
    service::IntelliShellService,
};

/// Executes the `config` command as a pre-flight operation without requiring storage or service initialization.
pub async fn execute_config(process: &ConfigProcess, config: &Config) -> color_eyre::Result<ProcessOutput> {
    let resolved_path = &config.config_path;

    if process.path {
        Ok(ProcessOutput::success().stdout(resolved_path.display().to_string()))
    } else {
        if resolved_path.as_os_str().is_empty() {
            return Ok(ProcessOutput::fail().stderr(format_error!(
                config.theme,
                "Could not determine configuration directory."
            )));
        }
        let path_clone = resolved_path.clone();
        let edit_res = tokio::task::spawn_blocking(move || crate::utils::open_config_in_editor(&path_clone))
            .await
            .map_err(|join_err| color_eyre::Report::new(join_err).wrap_err("Editor task failed"))?;
        match edit_res {
            Ok(()) => Ok(ProcessOutput::success()),
            Err(AppError::UserFacing(err)) => Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}"))),
            Err(AppError::Unexpected(report)) => Err(report),
        }
    }
}

impl Process for ConfigProcess {
    async fn execute(
        self,
        config: Config,
        _service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        execute_config(&self, &config).await.map_err(AppError::Unexpected)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[tokio::test]
    async fn test_execute_config_path_flag() {
        let config = Config {
            config_path: PathBuf::from("/custom/path/config.toml"),
            ..Default::default()
        };
        let proc = ConfigProcess { path: true };

        let out = execute_config(&proc, &config).await.unwrap();
        match out {
            ProcessOutput::Output(info) => {
                assert!(!info.failed);
                assert_eq!(info.stdout.as_deref(), Some("/custom/path/config.toml"));
            }
            ProcessOutput::Execute { .. } => panic!("Expected ProcessOutput::Output"),
        }
    }

    #[tokio::test]
    async fn test_execute_config_empty_path_fails() {
        let config = Config::default();
        let proc = ConfigProcess { path: false };

        let out = execute_config(&proc, &config).await.unwrap();
        match out {
            ProcessOutput::Output(info) => {
                assert!(info.failed);
                assert!(
                    info.stderr
                        .is_some_and(|s| s.contains("Could not determine configuration directory"))
                );
            }
            ProcessOutput::Execute { .. } => panic!("Expected ProcessOutput::Output"),
        }
    }
}
