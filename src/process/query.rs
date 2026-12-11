use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{cli::QueryProcess, config::Config, errors::Result, service::IntelliShellService};

impl Process for QueryProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let sql = self.sql.contents(!service.is_remote()).await?;
        service.load_workspace_items(&config.trusted_paths, false).await?;
        let output = service.query(sql).await?;
        Ok(ProcessOutput::success().stdout(output))
    }
}
