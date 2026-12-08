use std::time::Duration;

use indicatif::ProgressBar;
use itertools::Itertools;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{InteractiveProcess, Process, ProcessOutput};
use crate::{
    cli::SearchCommandsProcess,
    component::{Component, search::SearchCommandsComponent, trust::TrustPromptComponent},
    config::Config,
    errors::{AppError, UserFacingError},
    format_error,
    service::IntelliShellService,
    widgets::spinner_progress_style,
};

impl Process for SearchCommandsProcess {
    #[instrument(skip_all)]
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        cancellation_token: CancellationToken,
    ) -> color_eyre::Result<ProcessOutput> {
        // Different behaviors based on ai flag
        if self.ai {
            // Validate we've a query
            let prompt = self.query.as_deref().unwrap_or_default();
            if prompt.trim().is_empty() {
                return Ok(ProcessOutput::fail().stderr(format_error!(
                    config.theme,
                    "{}",
                    UserFacingError::AiEmptyCommand
                )));
            }

            // Setup the progress bar
            let pb = ProgressBar::new_spinner();
            pb.set_style(spinner_progress_style()?);
            pb.enable_steady_tick(Duration::from_millis(100));
            pb.set_message("Thinking ...");

            // Suggest commands using AI
            let res = service.suggest_commands(prompt, cancellation_token).await;

            // Clear the spinner
            pb.finish_and_clear();

            // Handle the result
            match res {
                Ok(commands) => Ok(ProcessOutput::success().stdout(commands.into_iter().map(|c| c.cmd).join("\n"))),
                Err(AppError::UserFacing(err)) => {
                    Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))
                }
                Err(AppError::Unexpected(report)) => Err(report),
            }
        } else {
            service
                .load_workspace_items(&config.trusted_paths, false)
                .await
                .map_err(AppError::into_report)?;

            // Merge config with args
            let (config, query) = merge_config(self, config);

            // Search for commands and handle result
            match service
                .search_commands(config.search.mode, config.search.user_only, &query)
                .await
            {
                Ok((commands, _)) => {
                    Ok(ProcessOutput::success().stdout(commands.into_iter().map(|c| c.cmd).join("\n")))
                }
                Err(AppError::UserFacing(err)) => {
                    Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))
                }
                Err(AppError::Unexpected(report)) => Err(report),
            }
        }
    }
}

impl InteractiveProcess for SearchCommandsProcess {
    #[instrument(skip_all)]
    async fn into_component(
        self,
        config: Config,
        service: IntelliShellService,
        inline: bool,
        cancellation_token: CancellationToken,
    ) -> color_eyre::Result<Box<dyn Component>> {
        let pending_trust = service
            .load_workspace_items(&config.trusted_paths, true)
            .await
            .map_err(AppError::into_report)?;
        let theme = config.theme.clone();
        let ai = self.ai;
        let (config, query) = merge_config(self, config);
        let next = Box::new(SearchCommandsComponent::new(
            service.clone(),
            config,
            inline,
            query,
            ai,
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

fn merge_config(p: SearchCommandsProcess, mut config: Config) -> (Config, String) {
    let SearchCommandsProcess {
        query,
        mode,
        user_only,
        ai: _,
    } = p;
    config.search.mode = mode.unwrap_or(config.search.mode);
    config.search.user_only = user_only || config.search.user_only;
    (config, query.unwrap_or_default())
}
