use std::{collections::BTreeMap, sync::Arc};

use lazy_regex::{Lazy, Regex, lazy_regex};
use tracing::instrument;
use uuid::Uuid;

use super::IntelliShellService;
use crate::{
    errors::{AppError, Result, UserFacingError},
    model::VariableCompletion,
    utils::{COMMAND_TIMEOUT, CommandExecutor, flatten_str, flatten_variable_name, resolve_completion_with_executor},
};

pub static FORBIDDEN_COMPLETION_ROOT_CMD_CHARS: Lazy<Regex> = lazy_regex!(r"[^\w-]");
pub static FORBIDDEN_COMPLETION_VARIABLE_CHARS: Lazy<Regex> = lazy_regex!(r"[:|{}]");

impl IntelliShellService {
    /// Lists all unique root commands for variable completions
    #[instrument(skip_all)]
    pub async fn list_variable_completion_root_cmds(&self) -> Result<Vec<String>> {
        tracing::debug!("Listing variable completion root commands");
        self.storage.list_variable_completion_root_cmds().await
    }

    /// Lists variable completions, optionally filtering by root command and variable name
    #[instrument(skip_all)]
    pub async fn list_variable_completions(&self, root_cmd: Option<&str>) -> Result<Vec<VariableCompletion>> {
        tracing::debug!("Listing variable completions for '{:?}'", root_cmd);

        let flat_root_cmd = root_cmd.map(flatten_str);

        self.storage.list_variable_completions(flat_root_cmd, None, false).await
    }

    /// Creates a new variable completion
    #[instrument(skip_all)]
    pub async fn create_variable_completion(&self, var: VariableCompletion) -> Result<VariableCompletion> {
        if var.flat_variable.is_empty() {
            return Err(UserFacingError::CompletionEmptyVariable.into());
        }
        if var.suggestions_provider.is_empty() {
            return Err(UserFacingError::CompletionEmptySuggestionsProvider.into());
        }
        if FORBIDDEN_COMPLETION_ROOT_CMD_CHARS.is_match(&var.root_cmd) {
            return Err(UserFacingError::CompletionInvalidCommand.into());
        }
        if FORBIDDEN_COMPLETION_VARIABLE_CHARS.is_match(&var.variable) {
            return Err(UserFacingError::CompletionInvalidVariable.into());
        }

        if var.is_global() {
            tracing::info!(
                "Creating a global variable completion for '{}': {}",
                var.flat_variable,
                var.suggestions_provider
            );
        } else {
            tracing::info!(
                "Creating a variable completion for '{}' '{}': {}",
                var.flat_root_cmd,
                var.flat_variable,
                var.suggestions_provider
            );
        }

        self.storage.insert_variable_completion(var).await
    }

    /// Updates a variable completion
    #[instrument(skip_all)]
    pub async fn update_variable_completion(&self, var: VariableCompletion) -> Result<VariableCompletion> {
        if var.flat_variable.is_empty() {
            return Err(UserFacingError::CompletionEmptyVariable.into());
        }
        if var.suggestions_provider.is_empty() {
            return Err(UserFacingError::CompletionEmptySuggestionsProvider.into());
        }
        if FORBIDDEN_COMPLETION_ROOT_CMD_CHARS.is_match(&var.root_cmd) {
            return Err(UserFacingError::CompletionInvalidCommand.into());
        }
        if FORBIDDEN_COMPLETION_VARIABLE_CHARS.is_match(&var.variable) {
            return Err(UserFacingError::CompletionInvalidVariable.into());
        }

        tracing::info!(
            "Updating variable completion '{}': {}",
            var.id,
            var.suggestions_provider
        );

        self.storage.update_variable_completion(var).await
    }

    /// Deletes a variable completion
    #[instrument(skip_all)]
    pub async fn delete_variable_completion(&self, id: Uuid) -> Result<()> {
        tracing::info!("Deleting variable completion: {id}");
        self.storage.delete_variable_completion(id).await
    }

    /// Deletes a variable completion by its unique key, returning it
    #[instrument(skip_all)]
    pub async fn delete_variable_completion_by_key(
        &self,
        root_cmd: impl AsRef<str>,
        variable_name: impl AsRef<str>,
    ) -> Result<Option<VariableCompletion>> {
        let flat_root_cmd = flatten_str(root_cmd);
        let flat_variable_name = flatten_variable_name(variable_name);

        if flat_root_cmd.is_empty() {
            tracing::info!("Deleting global variable completion for '{flat_variable_name}'");
        } else {
            tracing::info!("Deleting variable completion for '{flat_root_cmd}' '{flat_variable_name}'");
        }

        self.storage
            .delete_variable_completion_by_key(flat_root_cmd, flat_variable_name)
            .await
    }

    /// Resolves a variable completion's provider command against the active execution target.
    #[instrument(skip_all)]
    pub async fn resolve_completion(
        &self,
        completion: &VariableCompletion,
        context: Option<Arc<BTreeMap<String, String>>>,
    ) -> std::result::Result<Vec<String>, String> {
        let executor = self.command_executor();
        resolve_completion_with_executor(completion, context, Some(&executor)).await
    }

    /// Builds a target-aware [`CommandExecutor`] backed by [`Self::execute_command_stdout`].
    pub(crate) fn command_executor(&self) -> CommandExecutor {
        let service = self.clone();
        Arc::new(move |cmd: String| {
            let service = service.clone();
            Box::pin(async move {
                #[cfg(feature = "remote")]
                let timeout = if service.is_remote() {
                    crate::remote::transport::REMOTE_COMMAND_TIMEOUT
                } else {
                    COMMAND_TIMEOUT
                };
                #[cfg(not(feature = "remote"))]
                let timeout = COMMAND_TIMEOUT;

                match tokio::time::timeout(timeout, service.execute_command_stdout(&cmd)).await {
                    Err(_) => Err(String::from("Timeout executing command provider")),
                    Ok(Ok(stdout)) => Ok(stdout),
                    Ok(Err(err)) => Err(match err {
                        AppError::UserFacing(u) => u.to_string(),
                        AppError::Unexpected(r) => format!("{r}"),
                    }),
                }
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        remote::{RemoteContext, testing::RecordingExecutor},
        storage::SqliteStorage,
    };

    #[tokio::test]
    async fn test_resolve_completion_routes_through_remote_target() {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        let service = IntelliShellService::new(
            storage,
            SearchTuning::default(),
            AiConfig {
                enabled: false,
                models: Default::default(),
                catalog: Default::default(),
                prompts: Default::default(),
            },
            PathBuf::from("/tmp"),
            false,
        );
        let executor = Arc::new(RecordingExecutor::new().with_default_output("alpha\nbeta\n"));
        let ctx = RemoteContext::try_new("user@box:22", executor.clone()).unwrap();
        let remote_service = service.with_remote_context(Some(ctx));

        let completion = VariableCompletion::new("local", "", "env", "remote-only-cmd --list");
        let suggestions = remote_service.resolve_completion(&completion, None).await.unwrap();

        assert_eq!(suggestions, vec!["alpha", "beta"]);
        assert_eq!(
            executor.recorded_commands().await,
            vec!["sh -c 'remote-only-cmd --list'"]
        );
    }
}
