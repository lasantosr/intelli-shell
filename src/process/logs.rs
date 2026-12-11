//! Pre-flight execution logic for the `logs` subcommand.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::LogsProcess,
    config::Config,
    errors::Result,
    format_error, logging,
    process::{Process, ProcessOutput},
    service::IntelliShellService,
};

/// Executes the `logs` command as a pre-flight operation without requiring storage or service initialization.
pub async fn execute_logs(
    process: &LogsProcess,
    config: &Config,
    logs_path: Option<&Path>,
) -> color_eyre::Result<ProcessOutput> {
    let (default_logs_path, _) = logging::resolve_path_and_filter(config);
    let resolved_logs_path = logs_path.unwrap_or(&default_logs_path);

    if process.path {
        Ok(ProcessOutput::success().stdout(resolved_logs_path.display().to_string()))
    } else {
        match tokio::fs::read_to_string(resolved_logs_path).await {
            Ok(content) if !content.is_empty() => Ok(ProcessOutput::success().stdout(content)),
            _ => {
                let err_msg = if !config.config_path.as_os_str().is_empty() {
                    format_error!(
                        config.theme,
                        "No logs found on: {}\n\nMake sure logging is enabled in the config file: {}",
                        resolved_logs_path.display(),
                        config.config_path.display()
                    )
                } else {
                    format_error!(
                        config.theme,
                        "No logs found on: {}\n\nMake sure logging is enabled in the config file",
                        resolved_logs_path.display()
                    )
                };
                Ok(ProcessOutput::fail().stderr(err_msg))
            }
        }
    }
}

impl Process for LogsProcess {
    async fn execute(
        self,
        config: Config,
        _service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        execute_logs(&self, &config, None)
            .await
            .map_err(crate::errors::AppError::Unexpected)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[tokio::test]
    async fn test_execute_logs_path_flag() {
        let config = Config::default();
        let proc = LogsProcess { path: true };
        let custom_path = Path::new("/custom/logs.log");

        let out = execute_logs(&proc, &config, Some(custom_path)).await.unwrap();
        match out {
            ProcessOutput::Output(info) => {
                assert!(!info.failed);
                assert_eq!(info.stdout.as_deref(), Some("/custom/logs.log"));
            }
            ProcessOutput::Execute { .. } => panic!("Expected ProcessOutput::Output"),
        }
    }

    #[tokio::test]
    async fn test_execute_logs_missing_file_reports_error() {
        let config = Config {
            config_path: PathBuf::from("/path/config.toml"),
            ..Default::default()
        };
        let proc = LogsProcess { path: false };
        let nonexistent = Path::new("/nonexistent/intelli.log");

        let out = execute_logs(&proc, &config, Some(nonexistent)).await.unwrap();
        match out {
            ProcessOutput::Output(info) => {
                assert!(info.failed);
                assert!(info.stderr.as_deref().is_some_and(
                    |s| s.contains("No logs found on: /nonexistent/intelli.log") && s.contains("/path/config.toml")
                ));
            }
            ProcessOutput::Execute { .. } => panic!("Expected ProcessOutput::Output"),
        }
    }

    #[tokio::test]
    async fn test_execute_logs_existing_file_outputs_content() {
        let config = Config::default();
        let proc = LogsProcess { path: false };

        let temp_dir = tempfile::tempdir().unwrap();
        let log_file = temp_dir.path().join("test.log");
        tokio::fs::write(&log_file, "sample log content\n").await.unwrap();

        let out = execute_logs(&proc, &config, Some(&log_file)).await.unwrap();
        match out {
            ProcessOutput::Output(info) => {
                assert!(!info.failed);
                assert_eq!(info.stdout.as_deref(), Some("sample log content\n"));
            }
            ProcessOutput::Execute { .. } => panic!("Expected ProcessOutput::Output"),
        }
    }
}
