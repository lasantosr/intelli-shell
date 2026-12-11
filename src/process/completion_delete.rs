use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::CompletionDeleteProcess, config::Config, errors::Result, format_error, format_msg,
    service::IntelliShellService,
};

impl Process for CompletionDeleteProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let root_cmd = self.command.as_deref().unwrap_or_default();
        let variable_name = &self.variable;
        match service
            .delete_variable_completion_by_key(root_cmd, variable_name)
            .await?
        {
            None if root_cmd.trim().is_empty() => Ok(ProcessOutput::fail().stderr(format_error!(
                config.theme,
                "Completion for global {} variable not found",
                config.theme.secondary.apply(variable_name),
            ))),
            None => Ok(ProcessOutput::fail().stderr(format_error!(
                config.theme,
                "Completion for {} variable within {} commands not found",
                config.theme.secondary.apply(variable_name),
                config.theme.secondary.apply(&root_cmd),
            ))),
            Some(c) if c.is_global() => Ok(ProcessOutput::success().stderr(format_msg!(
                config.theme,
                "Completion for global {} variable deleted",
                config.theme.secondary.apply(&c.variable),
            ))),
            Some(c) => Ok(ProcessOutput::success().stderr(format_msg!(
                config.theme,
                "Completion for {} variable within {} commands deleted",
                config.theme.secondary.apply(&c.variable),
                config.theme.secondary.apply(&c.root_cmd),
            ))),
        }
    }
}
