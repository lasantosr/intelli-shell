use std::time::Duration;

use futures_util::StreamExt;
use indicatif::ProgressBar;
use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::ImportItemsProcess,
    component::{
        Component,
        pick::{ImportExportPickerComponent, ImportExportPickerComponentMode},
    },
    config::Config,
    errors::Result,
    format_error,
    process::InteractiveProcess,
    service::IntelliShellService,
    widgets::spinner_progress_style,
};

impl Process for ImportItemsProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let dry_run = self.dry_run;

        // If AI is enabled
        let res = if self.ai {
            // Setup the progress bar
            let pb = ProgressBar::new_spinner();
            pb.set_style(spinner_progress_style()?);
            pb.enable_steady_tick(Duration::from_millis(100));
            pb.set_message("Thinking ...");

            // Retrieve items using AI
            let res = service
                .get_items_from_location(self, config.gist, cancellation_token)
                .await;

            // Clear the spinner
            pb.finish_and_clear();

            res
        } else {
            // If no AI, it's fast enough to not require a spinner
            service
                .get_items_from_location(self, config.gist, cancellation_token)
                .await
        };

        // Check retrieval result
        let mut items = res?;

        // Print them out when in dry-run
        if dry_run {
            let mut stdout = String::new();
            while let Some(item) = items.next().await {
                stdout += &item?.to_string();
                stdout += "\n";
            }
            if stdout.is_empty() {
                Ok(ProcessOutput::fail().stderr(format_error!(&config.theme, "No commands or completions were found")))
            } else {
                Ok(ProcessOutput::success().stdout(stdout))
            }
        } else {
            // Or import them when not dry-run
            let stats = service.import_items(items, false).await?;
            Ok(stats.into_output(&config.theme))
        }
    }
}

impl InteractiveProcess for ImportItemsProcess {
    async fn into_component(
        self,
        config: Config,
        service: IntelliShellService,
        inline: bool,
        cancellation_token: CancellationToken,
    ) -> Result<Box<dyn Component>> {
        Ok(Box::new(ImportExportPickerComponent::new(
            service,
            config.theme,
            config.destructive,
            config.gist,
            inline,
            ImportExportPickerComponentMode::Import { input: self },
            cancellation_token,
        )))
    }
}
