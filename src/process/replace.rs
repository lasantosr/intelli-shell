use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{InteractiveProcess, Process, ProcessOutput};
use crate::{
    cli::VariableReplaceProcess,
    component::{Component, trust::TrustPromptComponent, variable::VariableReplacementComponent},
    config::Config,
    errors::Result,
    format_error,
    model::CommandTemplate,
    service::IntelliShellService,
};

impl Process for VariableReplaceProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let command = self.command.resolve(!service.is_remote()).await?;
        match service.replace_command_variables(command, self.values, self.use_env) {
            Ok(command) => Ok(ProcessOutput::success().stdout(&command).fileout(command)),
            Err(missing) => Ok(ProcessOutput::fail().stderr(format_error!(
                config.theme,
                "Missing variable values: {}",
                missing.join(", ")
            ))),
        }
    }
}

impl InteractiveProcess for VariableReplaceProcess {
    #[instrument(skip_all)]
    async fn into_component(
        self,
        config: Config,
        service: IntelliShellService,
        inline: bool,
        cancellation_token: CancellationToken,
    ) -> Result<Box<dyn Component>> {
        let command = self.command.resolve(!service.is_remote()).await?;
        let pending_trust = service.load_workspace_items(&config.trusted_paths, true).await?;
        let theme = config.theme.clone();
        let command = CommandTemplate::parse(command, true);
        let next = Box::new(VariableReplacementComponent::new(
            service.clone(),
            config.theme,
            inline,
            false,
            true,
            command,
            None,
            cancellation_token,
        ));
        Ok(TrustPromptComponent::wrap_if_needed(
            service,
            theme,
            inline,
            pending_trust,
            next,
        ))
    }
}
