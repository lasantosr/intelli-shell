use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{cli::TldrClearProcess, config::Config, errors::Result, format_msg, service::IntelliShellService};

impl Process for TldrClearProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        match service.clear_tldr_commands(self.category).await? {
            0 => Ok(ProcessOutput::success().stderr(format_msg!(config.theme, "No commands were found"))),
            deleted => {
                Ok(ProcessOutput::success().stderr(format_msg!(config.theme, "Removed {deleted} tldr commands")))
            }
        }
    }
}
