use tokio_util::sync::CancellationToken;

use super::{Process, ProcessOutput};
use crate::{
    cli::ExportItemsProcess,
    component::{
        Component,
        pick::{ImportExportPickerComponent, ImportExportPickerComponentMode},
    },
    config::Config,
    errors::Result,
    process::InteractiveProcess,
    service::IntelliShellService,
};

impl Process for ExportItemsProcess {
    async fn execute(
        self,
        config: Config,
        service: IntelliShellService,
        _cancellation_token: CancellationToken,
    ) -> Result<ProcessOutput> {
        let items = service.prepare_items_export(self.filter.clone()).await?;
        let stats = service.export_items(items, self, config.gist).await?;
        Ok(stats.into_output(&config.theme))
    }
}
impl InteractiveProcess for ExportItemsProcess {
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
            ImportExportPickerComponentMode::Export { input: self },
            cancellation_token,
        )))
    }
}
