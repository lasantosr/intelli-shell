use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{cli::QueryProcess, config::Config, errors::AppError, format_error, service::IntelliShellService};

impl Process for QueryProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> color_eyre::Result<ProcessOutput> {
        service
            .load_workspace_items(&config.trusted_paths, false)
            .await
            .map_err(AppError::into_report)?;
        let sql = self.sql.contents()?;
        match service.query(sql).await {
            Ok(output) => Ok(ProcessOutput::success().stdout(output)),
            Err(AppError::UserFacing(err)) => Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}"))),
            Err(AppError::Unexpected(report)) => Err(report),
        }
    }
}
