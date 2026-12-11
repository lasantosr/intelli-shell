use futures_util::{Stream, stream};
use itertools::Itertools;
use lazy_regex::{Lazy, Regex, lazy_regex};
use regex::Captures;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::IntelliShellService;
use crate::{
    ai::CommandFix,
    errors::{AppError, Result, UserFacingError},
    model::{CATEGORY_USER, Command, SOURCE_AI, SearchMode},
    utils::{add_tags_to_description, extract_root_cmd},
};

/// Progress events for AI fix command
#[derive(Debug)]
pub enum AiFixProgress {
    /// The command has already been executed and the AI is now processing the request
    Thinking,
}

impl IntelliShellService {
    /// Tries to fix a failing command by using an AI model.
    ///
    /// If the command was successfully executed, this method will return [None].
    #[instrument(skip_all)]
    pub async fn fix_command<F>(
        &self,
        command: &str,
        history: Option<&str>,
        mut on_progress: F,
        cancellation_token: CancellationToken,
    ) -> Result<Option<CommandFix>>
    where
        F: FnMut(AiFixProgress),
    {
        // Check if ai is enabled
        if !self.ai.enabled {
            return Err(UserFacingError::AiRequired.into());
        }

        // Make sure we've got a command to fix
        if command.trim().is_empty() {
            return Err(UserFacingError::AiEmptyCommand.into());
        }

        // Execute the command and capture its output
        let capture = self
            .execute_command_capture(command, cancellation_token.clone())
            .await?;

        // If the command was interrupted by Ctrl+C, skip the fix
        if capture.cancelled {
            tracing::info!("Command execution was interrupted by user (Ctrl+C), skipping fix");
            return Ok(None);
        }

        // If the command succeeded, return without fix
        if capture.is_success() {
            tracing::info!("The command to fix was successfully executed, skipping fix");
            return Ok(None);
        }

        on_progress(AiFixProgress::Thinking);

        // Prepare prompts and call the AI provider
        let root_cmd = extract_root_cmd(command);
        let sys_prompt = self
            .replace_prompt_placeholders(&self.ai.prompts.fix, root_cmd.as_deref(), history)
            .await;
        let user_prompt = format!(
            "I've run a command but it failed, help me fix it.\n\ncommand: {command}\n{}\noutput:\n```\n{}\n```",
            capture.status_str, capture.output
        );

        tracing::trace!("System Prompt:\n{sys_prompt}");
        tracing::trace!("User Prompt:\n{user_prompt}");

        // Call provider
        let fix = self
            .ai
            .fix_client()?
            .generate_command_fix(&sys_prompt, &user_prompt, cancellation_token)
            .await?;

        Ok(Some(fix))
    }

    /// Suggest command templates from an user prompt using an AI model
    #[instrument(skip_all)]
    pub async fn suggest_commands(&self, prompt: &str, cancellation_token: CancellationToken) -> Result<Vec<Command>> {
        // Check if ai is enabled
        if !self.ai.enabled {
            return Err(UserFacingError::AiRequired.into());
        }

        // Prepare prompts and call the AI provider
        let sys_prompt = self
            .replace_prompt_placeholders(&self.ai.prompts.suggest, None, None)
            .await;

        tracing::trace!("System Prompt:\n{sys_prompt}");

        // Call provider
        let res = self
            .ai
            .suggest_client()?
            .generate_command_suggestions(&sys_prompt, prompt, cancellation_token)
            .await?;

        Ok(res
            .suggestions
            .into_iter()
            .map(|s| Command::new(CATEGORY_USER, SOURCE_AI, s.command).with_description(Some(s.description)))
            .collect())
    }

    /// Suggest a command template from a command and description using an AI model
    #[instrument(skip_all)]
    pub async fn suggest_command(
        &self,
        cmd: impl AsRef<str>,
        description: impl AsRef<str>,
        cancellation_token: CancellationToken,
    ) -> Result<Option<Command>> {
        // Check if ai is enabled
        if !self.ai.enabled {
            return Err(UserFacingError::AiRequired.into());
        }

        let cmd = Some(cmd.as_ref().trim()).filter(|c| !c.is_empty());
        let description = Some(description.as_ref().trim()).filter(|d| !d.is_empty());

        // Prepare prompts and call the AI provider
        let intro = "Output a single suggestion, with just one command template.";
        let sys_prompt = self
            .replace_prompt_placeholders(&self.ai.prompts.suggest, None, None)
            .await;
        let user_prompt = match (cmd, description) {
            (Some(cmd), Some(desc)) => format!("{intro}\nGoal: {desc}\nYou can use this as the base: {cmd}"),
            (Some(prompt), None) | (None, Some(prompt)) => format!("{intro}\nGoal: {prompt}"),
            (None, None) => return Ok(None),
        };

        tracing::trace!("System Prompt:\n{sys_prompt}");
        tracing::trace!("User Prompt:\n{user_prompt}");

        // Call provider
        let res = self
            .ai
            .suggest_client()?
            .generate_command_suggestions(&sys_prompt, &user_prompt, cancellation_token)
            .await?;

        Ok(res
            .suggestions
            .into_iter()
            .next()
            .map(|s| Command::new(CATEGORY_USER, SOURCE_AI, s.command).with_description(Some(s.description))))
    }

    /// Extracts command templates from a given content using an AI model
    #[instrument(skip_all)]
    pub(super) async fn prompt_commands_import(
        &self,
        mut content: impl AsyncRead + Unpin + Send,
        tags: Vec<String>,
        category: impl Into<String>,
        source: impl Into<String>,
        cancellation_token: CancellationToken,
    ) -> Result<impl Stream<Item = Result<Command>> + Send + 'static> {
        // Check if ai is enabled
        if !self.ai.enabled {
            return Err(UserFacingError::AiRequired.into());
        }

        // Read the content
        let mut prompt = String::new();
        content.read_to_string(&mut prompt).await?;

        let suggestions = if prompt.is_empty() {
            Vec::new()
        } else {
            // Prepare prompts and call the AI provider
            let sys_prompt = self
                .replace_prompt_placeholders(&self.ai.prompts.import, None, None)
                .await;

            tracing::trace!("System Prompt:\n{sys_prompt}");

            // Call provider
            let res = self
                .ai
                .suggest_client()?
                .generate_command_suggestions(&sys_prompt, &prompt, cancellation_token)
                .await?;

            res.suggestions
        };

        // Return commands
        let category = category.into();
        let source = source.into();
        Ok(stream::iter(
            suggestions
                .into_iter()
                .map(move |s| {
                    let mut description = s.description;
                    if !tags.is_empty() {
                        description = add_tags_to_description(&tags, description);
                    }
                    Command::new(category.clone(), source.clone(), s.command).with_description(Some(description))
                })
                .map(Ok),
        ))
    }

    /// Suggest a command for a dynamic completion using an AI model
    #[instrument(skip_all)]
    pub async fn suggest_completion(
        &self,
        root_cmd: impl AsRef<str>,
        variable: impl AsRef<str>,
        description: impl AsRef<str>,
        cancellation_token: CancellationToken,
    ) -> Result<String> {
        // Check if ai is enabled
        if !self.ai.enabled {
            return Err(UserFacingError::AiRequired.into());
        }

        // Prepare variables
        let root_cmd = Some(root_cmd.as_ref().trim()).filter(|c| !c.is_empty());
        let variable = Some(variable.as_ref().trim()).filter(|v| !v.is_empty());
        let description = Some(description.as_ref().trim()).filter(|d| !d.is_empty());
        let Some(variable) = variable else {
            return Err(UserFacingError::CompletionEmptyVariable.into());
        };

        // Build a regex to match commands that would use the required completion
        let escaped_variable = regex::escape(variable);
        let variable_pattern = format!(r"\{{\{{(?:[^}}]+[|:])?{escaped_variable}(?:[|:][^}}]+)?\}}\}}");
        let cmd_regex = if let Some(root_cmd) = root_cmd {
            let root_cmd = regex::escape(root_cmd);
            format!(r"^{root_cmd}\s.*{variable_pattern}.*$")
        } else {
            format!(r"^.*{variable_pattern}.*$")
        };

        // Find those commands
        let (commands, _) = self
            .search_commands(SearchMode::Regex, false, &cmd_regex)
            .await
            .map_err(AppError::into_report)?;
        let commands_str = commands.into_iter().map(|c| c.cmd).join("\n");

        // Prepare prompts and call the AI provider
        let sys_prompt = self
            .replace_prompt_placeholders(&self.ai.prompts.completion, None, None)
            .await;
        let mut user_prompt = String::new();
        user_prompt.push_str(&format!(
            "Write a shell command that generates completion suggestions for the `{variable}` variable.\n"
        ));
        if let Some(rc) = root_cmd {
            user_prompt.push_str(&format!(
                "This completion will be used only for commands starting with `{rc}`.\n"
            ));
        }
        if !commands_str.is_empty() {
            user_prompt.push_str(&format!(
                "\nFor context, here are some existing command templates that use this \
                 variable:\n---\n{commands_str}\n---\n"
            ));
        }
        if let Some(d) = description {
            user_prompt.push_str(&format!("\n{d}\n"));
        }

        tracing::trace!("System Prompt:\n{sys_prompt}");
        tracing::trace!("User Prompt:\n{user_prompt}");

        // Call provider
        let res = self
            .ai
            .completion_client()?
            .generate_completion_suggestion(&sys_prompt, &user_prompt, cancellation_token)
            .await?;

        Ok(res.command)
    }

    /// Replace placeholders present on the prompt for its value, respecting active remote context
    async fn replace_prompt_placeholders(&self, prompt: &str, root_cmd: Option<&str>, history: Option<&str>) -> String {
        // Regex to find placeholders like ##VAR_NAME##
        static PROMPT_PLACEHOLDER_RE: Lazy<Regex> = lazy_regex!(r"##([A-Z_]+)##");

        let working_dir = if prompt.contains("##WORKING_DIR##") {
            Some(self.working_dir_summary().await)
        } else {
            None
        };

        PROMPT_PLACEHOLDER_RE
            .replace_all(prompt, |caps: &Captures| match &caps[1] {
                "OS_SHELL_INFO" => self.shell_environment_summary(root_cmd),
                "WORKING_DIR" => working_dir.clone().unwrap_or_default(),
                "SHELL_HISTORY" => history
                    .map(|h| format!("### User Shell History (oldest to newest):\n{h}\n"))
                    .unwrap_or_default(),
                _ => {
                    tracing::warn!("Prompt placeholder '{}' not recognized", &caps[0]);
                    String::default()
                }
            })
            .to_string()
    }

    /// Returns the OS and shell context summary formatted for AI prompts.
    fn shell_environment_summary(&self, root_cmd: Option<&str>) -> String {
        self.target.shell_environment_summary(root_cmd)
    }

    /// Returns the working directory context (directory tree locally, cwd info remotely) for AI prompts.
    async fn working_dir_summary(&self) -> String {
        self.target.working_dir_summary().await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        config::{AiConfig, SearchTuning},
        remote::{RemoteContext, RemoteShell},
        storage::SqliteStorage,
    };

    #[tokio::test]
    async fn test_replace_prompt_placeholders_remote_context() {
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

        let mut ctx = RemoteContext::mock("user@remote-host:22");
        ctx.set_cwd("/remote/workdir".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Fish));

        let remote_service = service.clone().with_remote_context(Some(ctx));

        let prompt = "OS: ##OS_SHELL_INFO##DIR: ##WORKING_DIR##HIST: ##SHELL_HISTORY##";
        let rendered = remote_service
            .replace_prompt_placeholders(prompt, None, Some("ls\npwd"))
            .await;

        assert!(rendered.contains("Shell: fish"));
        assert!(rendered.contains("Current working directory: /remote/workdir"));
        assert!(rendered.contains("ls\npwd"));

        // Direct helper tests
        assert!(remote_service.shell_environment_summary(None).contains("Shell: fish"));
        assert_eq!(
            remote_service.working_dir_summary().await,
            "Current working directory: /remote/workdir\n"
        );

        // Local helper tests
        let local_env = service.shell_environment_summary(None);
        assert!(local_env.contains("OS:"));
        assert!(local_env.contains("Shell:"));
    }
}
