//! Application-side adapter implementing [`LocalCommandDispatcher`] for remote REPL sessions.
//!
//! Bridges intercepted `intelli-shell` subcommands and hotkey workflows from [`crate::remote::RemoteRepl`]
//! to [`Cli`] parsing and [`App::run_in_remote_session`].

use async_trait::async_trait;
use clap::{ArgMatches, CommandFactory, Parser};
use color_eyre::Result;
use tokio_util::sync::CancellationToken;

use crate::{
    app::App,
    cli::{Cli, CliProcess},
    config::Config,
    format_error,
    process::{ProcessOutput, write_file_output},
    remote::{
        RemoteContext,
        repl::{HotkeyAction, LocalCommandDispatcher, LocalCommandOutcome},
    },
    service::{IntelliShellService, RemoteTarget, RemoteWorkspaceCache},
    utils::LazyMaybeStdin,
};

/// Bridges remote REPL local subcommand/hotkey requests to [`Cli`] parsing and [`App::run_in_remote_session`].
pub struct AppLocalCommandDispatcher {
    config: Config,
    service: IntelliShellService,
    workspace_cache: RemoteWorkspaceCache,
}

impl AppLocalCommandDispatcher {
    /// Creates a new dispatcher bound to the given application configuration and service.
    pub fn new(config: Config, service: IntelliShellService) -> Self {
        Self {
            config,
            service,
            workspace_cache: RemoteWorkspaceCache::new(),
        }
    }
}

#[async_trait]
impl LocalCommandDispatcher for AppLocalCommandDispatcher {
    fn is_interactive_subcommand(&self, trimmed_cmd: &str) -> bool {
        let Ok(args) = shell_words::split(trimmed_cmd) else {
            return false;
        };
        let Ok(matches) = Cli::command().try_get_matches_from(&args) else {
            return false;
        };
        is_interactive_matches(&matches)
    }

    async fn dispatch_subcommand(
        &self,
        trimmed_cmd: &str,
        remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome> {
        let args = match shell_words::split(trimmed_cmd) {
            Ok(args) => args,
            Err(err) => {
                return Ok(LocalCommandOutcome::Printed {
                    failed: true,
                    text: format_error!(self.config.theme, "Syntax error: {err}"),
                });
            }
        };
        let cli = match Cli::try_parse_from(&args) {
            Ok(cli) => cli,
            Err(err) => {
                return Ok(LocalCommandOutcome::Printed {
                    failed: err.use_stderr(),
                    text: err.render().to_string(),
                });
            }
        };
        tracing::info!("Executing local intelli-shell subcommand...");
        let is_trust_cmd = matches!(cli.process, CliProcess::Trust(_));
        let service = self.service_for_context(remote_ctx);
        let output = Self::run_local_process(
            self.config.clone(),
            service,
            cli.process,
            cli.extra_line,
            cancellation_token,
        )
        .await?;
        if is_trust_cmd {
            self.workspace_cache.invalidate().await;
        }
        if let Some(ref path_str) = cli.file_output {
            write_file_output(&output, path_str, cli.skip_execution).await?;
        }
        Ok(Self::map_output(output, cli.skip_execution, cli.file_output.is_some()))
    }

    async fn dispatch_hotkey(
        &self,
        action: HotkeyAction,
        user_buf: &str,
        history: &[String],
        remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> Result<LocalCommandOutcome> {
        let Some(cli) = parse_hotkey_cli(action, user_buf, history) else {
            return Ok(LocalCommandOutcome::Output {
                failed: true,
                stdout: None,
                stderr: Some(format!("Failed to parse hotkey action: {action:?}")),
                fileout: None,
            });
        };
        let service = self.service_for_context(remote_ctx);
        let output = Self::run_local_process(
            self.config.clone(),
            service,
            cli.process,
            action.is_interactive(),
            cancellation_token,
        )
        .await?;
        Ok(Self::map_output(output, false, false))
    }

    async fn on_remote_command_executed(&self) {
        self.workspace_cache.invalidate().await;
    }
}

impl AppLocalCommandDispatcher {
    fn service_for_context(&self, remote_ctx: Option<&RemoteContext>) -> IntelliShellService {
        match remote_ctx {
            Some(ctx) => {
                let target = RemoteTarget::with_cache(ctx.clone(), self.workspace_cache.clone());
                self.service.clone().with_remote_target(target)
            }
            None => self.service.clone().with_remote_context(None),
        }
    }

    fn map_output(output: ProcessOutput, skip_execution: bool, has_file_output: bool) -> LocalCommandOutcome {
        match output {
            ProcessOutput::Execute { cmd } => {
                if skip_execution {
                    LocalCommandOutcome::Output {
                        failed: false,
                        stdout: None,
                        stderr: None,
                        fileout: None,
                    }
                } else {
                    LocalCommandOutcome::Execute { cmd }
                }
            }
            ProcessOutput::Output(info) => LocalCommandOutcome::Output {
                failed: info.failed,
                stdout: if has_file_output { None } else { info.stdout },
                stderr: info.stderr,
                fileout: info.fileout,
            },
        }
    }

    fn run_local_process(
        mut config: Config,
        service: IntelliShellService,
        cli_process: CliProcess,
        extra_line: bool,
        cancellation_token: CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ProcessOutput>> + Send>> {
        Box::pin(async move {
            config.tui.keyboard_enhancement = false;
            let app = App::new(cancellation_token)?;
            app.run_in_remote_session(config, service, cli_process, extra_line)
                .await
        })
    }
}

/// Walks parsed `clap` matches to the leaf subcommand and checks [`crate::cli::InteractiveOptions::interactive`].
///
/// Every command wrapped in [`crate::cli::Interactive`] flattens `InteractiveOptions`, exposing a boolean
/// `"interactive"` argument. The `"interactive"` argument ID is pinned by
/// `test_interactive_options_arg_name_is_pinned`.
fn is_interactive_matches(mut matches: &ArgMatches) -> bool {
    while let Some((_name, sub)) = matches.subcommand() {
        matches = sub;
    }
    matches.try_get_one::<bool>("interactive").ok().flatten().copied() == Some(true)
}

fn parse_hotkey_cli(action: HotkeyAction, user_buf: &str, history: &[String]) -> Option<Cli> {
    let args = build_hotkey_args(action, user_buf, history);
    let mut cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => {
            tracing::warn!("Failed to parse hotkey CLI arguments {args:?}: {err}");
            return None;
        }
    };
    if let CliProcess::Replace(it) = &mut cli.process {
        // Treat the prompt buffer as literal inline text even when it is `"-"`.
        it.process.command = LazyMaybeStdin::Inline(user_buf.to_string());
    }
    Some(cli)
}

fn build_hotkey_args(action: HotkeyAction, user_buf: &str, history: &[String]) -> Vec<String> {
    let trimmed = user_buf.trim();
    let subcmd = match action {
        HotkeyAction::Search => "search",
        HotkeyAction::New => "new",
        HotkeyAction::Replace => "replace",
        HotkeyAction::Fix => "fix",
    };
    let mut v = vec!["intelli-shell".to_string(), subcmd.to_string()];
    match action {
        HotkeyAction::Search | HotkeyAction::New => {
            v.push("-i".to_string());
            if !trimmed.is_empty() {
                v.push("--".to_string());
                v.push(user_buf.to_string());
            }
        }
        HotkeyAction::Replace => {
            v.push("-i".to_string());
            v.push("--".to_string());
            v.push(user_buf.to_string());
        }
        HotkeyAction::Fix => {
            let (cmd, hist) = if !trimmed.is_empty() {
                (user_buf.to_string(), history.join("\n"))
            } else if let Some((last, prior)) = history.split_last() {
                (last.clone(), prior.join("\n"))
            } else {
                (String::new(), String::new())
            };
            if !hist.is_empty() {
                v.push(format!("--history={hist}"));
            }
            v.push("--".to_string());
            v.push(cmd);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::storage::SqliteStorage;

    async fn test_dispatcher(config: Config) -> (AppLocalCommandDispatcher, IntelliShellService) {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        let service = IntelliShellService::new(
            storage,
            crate::config::SearchTuning::default(),
            config.ai.clone(),
            config.data_dir.clone(),
            false,
        );
        let dispatcher = AppLocalCommandDispatcher::new(config, service.clone());
        (dispatcher, service)
    }

    #[tokio::test]
    async fn test_app_dispatcher_build_hotkey_args_and_interactive_detection() {
        let (dispatcher, _) = test_dispatcher(Config::default()).await;
        assert!(dispatcher.is_interactive_subcommand("intelli-shell search -i"));
        assert!(!dispatcher.is_interactive_subcommand("intelli-shell config -p"));

        let args = build_hotkey_args(HotkeyAction::Search, "-la", &[]);
        assert_eq!(args, vec!["intelli-shell", "search", "-i", "--", "-la"]);
        Cli::try_parse_from(&args).expect("Search with leading dash must parse");

        let fix_args = build_hotkey_args(HotkeyAction::Fix, "", &["-echo 1".into(), "ls -la".into()]);
        assert_eq!(
            fix_args,
            vec!["intelli-shell", "fix", "--history=-echo 1", "--", "ls -la"]
        );
        Cli::try_parse_from(&fix_args).expect("Fix with leading dash in history and command must parse");
    }

    #[tokio::test]
    async fn test_app_dispatcher_executes_config_and_new_subcommands() {
        use crate::model::SearchMode;

        let config = Config {
            config_path: std::path::PathBuf::from("/tmp/config.toml"),
            ..Config::default()
        };
        let (dispatcher, service) = test_dispatcher(config).await;
        let cancel = CancellationToken::new();

        let cfg_out = dispatcher
            .dispatch_subcommand("intelli-shell config -p", None, cancel.clone())
            .await
            .unwrap();
        match cfg_out {
            LocalCommandOutcome::Output { failed, stdout, .. } => {
                assert!(!failed);
                assert!(stdout.unwrap_or_default().contains("config.toml"));
            }
            other => panic!("Expected Output, got {other:?}"),
        }

        let new_out = dispatcher
            .dispatch_subcommand("intelli-shell new \"echo hello\" -d \"test bookmark\"", None, cancel)
            .await
            .unwrap();
        match new_out {
            LocalCommandOutcome::Output { failed, .. } => assert!(!failed),
            other => panic!("Expected Output, got {other:?}"),
        }

        let (saved, _) = service
            .search_commands(SearchMode::Fuzzy, true, "echo hello")
            .await
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].cmd, "echo hello");
        assert_eq!(saved[0].description.as_deref(), Some("test bookmark"));
    }

    #[tokio::test]
    async fn test_app_dispatcher_workspace_cache_preserved_across_invocations() {
        use crate::remote::{CommandCapture, RemoteShell, testing::RecordingExecutor};

        let executor = Arc::new(RecordingExecutor::with_handler(|command| {
            if command.contains("cat ") {
                Ok(CommandCapture::new(
                    0,
                    "# Deploy service\nkubectl rollout restart deploy/{{service}}\n".to_string(),
                ))
            } else if command.contains("/var/www") {
                Ok(CommandCapture::new(0, "/var/www/.intellishell\0".to_string()))
            } else {
                Ok(CommandCapture::new(0, "/app/my-service/.intellishell\0".to_string()))
            }
        }));

        let mut context = RemoteContext::mock("testuser@remote-box:22").with_executor(executor.clone());
        context.set_cwd("/app/my-service".to_string());
        context.set_remote_shell(Some(RemoteShell::Bash));

        let config = Config {
            config_path: std::path::PathBuf::from("/tmp/config.toml"),
            ..Config::default()
        };
        let (dispatcher, _) = test_dispatcher(config).await;

        let svc1 = dispatcher.service_for_context(Some(&context));
        assert!(svc1.load_workspace_items(&[], true).await.unwrap().is_empty());
        assert_eq!(executor.call_count(), 2);

        let svc2 = dispatcher.service_for_context(Some(&context));
        assert!(svc2.load_workspace_items(&[], true).await.unwrap().is_empty());
        assert_eq!(
            executor.call_count(),
            2,
            "Remote workspace files should not be re-queried when cwd is unchanged"
        );

        context.set_cwd("/var/www".to_string());
        let svc3 = dispatcher.service_for_context(Some(&context));
        assert!(svc3.load_workspace_items(&[], true).await.unwrap().is_empty());
        assert_eq!(
            executor.call_count(),
            4,
            "Remote workspace files should be re-queried when cwd changes"
        );
    }

    #[tokio::test]
    async fn test_build_hotkey_args_empty_replace_and_fix() {
        let replace_args = build_hotkey_args(HotkeyAction::Replace, "", &[]);
        assert_eq!(replace_args, vec!["intelli-shell", "replace", "-i", "--", ""]);
        let replace_matches = Cli::command()
            .try_get_matches_from(&replace_args)
            .expect("Empty replace must parse without stdin");
        assert!(is_interactive_matches(&replace_matches));

        let fix_args = build_hotkey_args(HotkeyAction::Fix, "", &[]);
        assert_eq!(fix_args, vec!["intelli-shell", "fix", "--", ""]);
        Cli::try_parse_from(&fix_args).expect("Empty fix must parse");
    }

    #[tokio::test]
    async fn test_interactive_options_arg_name_is_pinned() {
        use clap::Args;

        use crate::cli::InteractiveOptions;

        // `is_interactive_matches` infers interactivity by looking up the `"interactive"` bool arg flattened
        // from `InteractiveOptions`. If that field is ever renamed, update `is_interactive_matches` too.
        let cmd = InteractiveOptions::augment_args(clap::Command::new("test"));
        assert!(
            cmd.get_arguments().any(|arg| arg.get_id() == "interactive"),
            "InteractiveOptions must expose an 'interactive' arg ID for is_interactive_matches"
        );

        let (dispatcher, _) = test_dispatcher(Config::default()).await;
        assert!(dispatcher.is_interactive_subcommand("intelli-shell search -i"));
        assert!(dispatcher.is_interactive_subcommand("intelli-shell completion new -i"));
        assert!(dispatcher.is_interactive_subcommand("intelli-shell replace -i"));
        assert!(!dispatcher.is_interactive_subcommand("intelli-shell config -p"));
        // `-i` on `ssh` is `--identity`, not `--interactive`
        assert!(!dispatcher.is_interactive_subcommand("intelli-shell ssh -i /keys/id user@host"));
    }

    #[tokio::test]
    async fn test_app_dispatcher_rejects_stdin_subcommands_without_hanging() {
        let (dispatcher, _) = test_dispatcher(Config::default()).await;

        assert!(dispatcher.is_interactive_subcommand("intelli-shell replace -i"));
        assert!(!dispatcher.is_interactive_subcommand("intelli-shell replace"));

        let remote_ctx = RemoteContext::mock("testuser@remote-box:22");
        let cancel = CancellationToken::new();
        for cmd in [
            "intelli-shell replace",
            "intelli-shell replace -",
            "intelli-shell replace -i",
            "intelli-shell replace -i -",
            "intelli-shell import -",
            #[cfg(feature = "tldr")]
            "intelli-shell tldr fetch -C",
            #[cfg(feature = "tldr")]
            "intelli-shell tldr fetch -C -",
            #[cfg(debug_assertions)]
            "intelli-shell query",
        ] {
            let out = dispatcher
                .dispatch_subcommand(cmd, Some(&remote_ctx), cancel.clone())
                .await
                .unwrap();
            match out {
                LocalCommandOutcome::Output { failed, stderr, .. } => {
                    assert!(failed, "Expected failed=true for {cmd}");
                    let text = stderr.unwrap_or_default();
                    assert!(
                        text.contains("standard input"),
                        "Expected stdin error for {cmd}, got: {text}"
                    );
                }
                other => panic!("Expected Output error for {cmd}, got {other:?}"),
            }
        }

        // `intelli-shell import` without `<LOCATION>` or `--history` fails via clap without blocking
        let import_out = dispatcher
            .dispatch_subcommand("intelli-shell import", None, cancel)
            .await
            .unwrap();
        match import_out {
            LocalCommandOutcome::Printed { failed, text } => {
                assert!(failed);
                assert!(
                    text.contains("<LOCATION>"),
                    "Expected clap missing <LOCATION> error, got: {text}"
                );
            }
            other => panic!("Expected Printed clap error for `intelli-shell import`, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_app_dispatcher_fix_hotkey_empty_buffer_and_history() {
        use crate::errors::UserFacingError;

        let mut config = Config::default();
        config.ai.enabled = true;
        let (dispatcher, _) = test_dispatcher(config).await;

        let cancel = CancellationToken::new();
        for buf in ["", "   "] {
            let outcome = dispatcher
                .dispatch_hotkey(HotkeyAction::Fix, buf, &[], None, cancel.clone())
                .await
                .unwrap();
            match outcome {
                LocalCommandOutcome::Output {
                    failed,
                    stdout,
                    stderr,
                    fileout,
                } => {
                    assert!(failed);
                    assert!(stdout.is_none());
                    assert!(fileout.is_none());
                    let msg = stderr.expect("Expected error message on stderr");
                    assert!(
                        msg.contains(&UserFacingError::AiEmptyCommand.to_string()),
                        "Expected AiEmptyCommand message, got: {msg}"
                    );
                }
                other => panic!("Expected Output for empty fix hotkey, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_parse_hotkey_replace_dash_treats_buffer_as_inline() {
        let cli = parse_hotkey_cli(HotkeyAction::Replace, "-", &[])
            .expect("parse_hotkey_cli for '-' must succeed without reading stdin");
        match cli.process {
            CliProcess::Replace(it) => {
                assert!(it.opts.interactive);
                assert_eq!(it.process.command, LazyMaybeStdin::Inline("-".to_string()));
            }
            other => panic!("Expected Replace process, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_dispatch_subcommand_respects_file_output_and_skip_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let file_out_path = tmp.path().join("out.txt");

        let (dispatcher, _) = test_dispatcher(Config::default()).await;

        let cmd = format!(
            "intelli-shell --file-output {} replace 'echo hi'",
            shell_words::quote(&file_out_path.to_string_lossy())
        );
        let outcome = dispatcher
            .dispatch_subcommand(&cmd, None, CancellationToken::new())
            .await
            .unwrap();

        assert!(
            file_out_path.exists(),
            "--file-output path must be written by dispatch_subcommand"
        );
        assert_eq!(
            std::fs::read_to_string(&file_out_path).unwrap(),
            "CLEAN\nREPLACE\necho hi"
        );
        match outcome {
            LocalCommandOutcome::Output { stdout, .. } => {
                assert!(
                    stdout.is_none(),
                    "stdout should be suppressed when --file-output is set, got: {stdout:?}"
                );
            }
            other => panic!("Expected Output, got {other:?}"),
        }

        // Verify --skip-execution prevents Execute outcome and writes EXECUTE to file_output
        let exec_out = ProcessOutput::execute("echo ran");
        let skipped_file = tmp.path().join("skipped_exec.txt");
        write_file_output(&exec_out, &skipped_file.to_string_lossy(), true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&skipped_file).unwrap(),
            "CLEAN\nEXECUTE\necho ran"
        );
        assert_eq!(
            AppLocalCommandDispatcher::map_output(exec_out, true, true),
            LocalCommandOutcome::Output {
                failed: false,
                stdout: None,
                stderr: None,
                fileout: None,
            }
        );
    }

    #[tokio::test]
    async fn test_dispatch_subcommand_rejects_nested_ssh() {
        let (dispatcher, _) = test_dispatcher(Config::default()).await;
        let outcome = dispatcher
            .dispatch_subcommand("intelli-shell ssh user@host", None, CancellationToken::new())
            .await
            .unwrap();
        match outcome {
            LocalCommandOutcome::Output { failed, stderr, .. } => {
                assert!(failed);
                assert!(
                    stderr
                        .unwrap_or_default()
                        .contains("Already inside an active remote SSH session"),
                    "Expected nested SSH rejection message"
                );
            }
            other => panic!("Expected Output error for nested ssh, got {other:?}"),
        }
    }
}
