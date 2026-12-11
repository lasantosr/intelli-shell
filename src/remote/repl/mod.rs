//! Interactive remote REPL session engine.
//!
//! Decoupled from any concrete transport layer, [`RemoteRepl`] drives the interactive REPL
//! lifecycle using a local [`reedline`] line editor, ANSI OSC 133 / OSC 1337 prompt synchronization,
//! local inline TUI interception for bookmarks/variables/fix actions, and graceful fallback for
//! non-terminal pipelines.

pub mod editor;
pub mod history;
pub mod history_menu;
pub mod local_cmd;
pub mod output;
pub mod prompt;

use std::{
    io::{self, IsTerminal},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub use editor::build_line_editor;
use editor::{drain_crossterm_events, fetch_recent_history};
use history::SharedHistory;
pub use history::{build_history, record_history};
use local_cmd::resolve_buffer_replacement;
pub use local_cmd::{HotkeyAction, LocalCommandDispatcher, LocalCommandOutcome, NoopLocalCommandDispatcher};
pub use output::ReplOutput;
pub use prompt::RemotePrompt;
use prompt::{PromptContext, PromptFormatter};
use reedline::{EditCommand, Reedline, Signal};
use tokio::io::AsyncBufReadExt;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{Ready, RemoteContext, RemoteSession};
use crate::{
    config::Config,
    errors::{AppError, Result, UserFacingError},
    utils::should_use_color,
};

/// Checks whether a command string begins with `intelli-shell`, indicating that it should
/// be intercepted and executed locally rather than forwarded across the wire to the remote shell.
pub fn is_intelli_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    trimmed == "intelli-shell" || trimmed.starts_with("intelli-shell ") || trimmed.starts_with("intelli-shell\t")
}

/// Returns `true` if `cmd.trim()` is `"exit"`, `"quit"`, or `"logout"`.
pub fn is_repl_exit_command(cmd: &str) -> bool {
    matches!(cmd.trim(), "exit" | "quit" | "logout")
}

/// Controls whether the interactive REPL continues its execution loop or terminates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopControl {
    /// Continue running the REPL loop.
    Continue,
    /// Terminate and exit the REPL loop.
    Exit,
}

impl LoopControl {
    /// Returns `true` if the loop should terminate.
    pub fn is_exit(&self) -> bool {
        matches!(self, Self::Exit)
    }
}

/// Reads a single newline-delimited command string from non-terminal `reader`.
///
/// Used as a fallback when `stdin` is redirected (e.g. CI pipelines, scripts, or automated tests).
pub(crate) async fn read_non_terminal_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> crate::errors::Result<Option<String>> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| AppError::UserFacing(UserFacingError::RemoteSessionFailed(e.to_string())))?;
    if n == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

/// Prepares a command string for remote execution.
///
/// Returns `None` if `line.trim().is_empty()`.
/// Preserves leading whitespace if `line.starts_with(char::is_whitespace)` by returning `Some(line.trim_end())`,
/// otherwise `Some(line.trim())`.
pub(crate) fn prepare_remote_command(line: &str) -> Option<&str> {
    if line.trim().is_empty() {
        return None;
    }
    if line.starts_with(char::is_whitespace) {
        Some(line.trim_end())
    } else {
        Some(line.trim())
    }
}

/// Describes the origin of a command executed remotely from the REPL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandOrigin {
    /// Entered directly at the REPL prompt (Reedline already saved the history item; update its context).
    ReplLine,
    /// Returned by a local `intelli-shell` subcommand (`ProcessOutput::Execute`).
    LocalSubcommand,
    /// Returned by an inline hotkey TUI (`ProcessOutput::Execute`); save to history and clear line buffer.
    HotkeyTui,
}

/// Reusable driving engine for interactive remote REPL sessions.
///
/// Orchestrates local line editing via [`reedline`], ANSI OSC 133 / OSC 1337 prompt updates,
/// client-side command and hotkey interception for local TUI workflows, and non-TTY fallback.
pub struct RemoteRepl {
    session: Option<RemoteSession<Ready>>,
    config: Config,
    dispatcher: Arc<dyn LocalCommandDispatcher>,
    disable_history: bool,
    line_editor: Option<Reedline>,
    shared_history: Option<SharedHistory>,
    break_signal: Arc<AtomicBool>,
    use_color: bool,
    last_exit_code: i32,
    last_duration: Option<std::time::Duration>,
    output: ReplOutput,
}

impl Drop for RemoteRepl {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.terminate();
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Awaits `fut` while listening for OS `SIGINT` (`Ctrl+C`), cancelling `child_ct` on signal
/// without aborting `fut` so the in-flight operation can clean up gracefully.
async fn run_with_sigint<F, T>(child_ct: &CancellationToken, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            res = &mut fut => return res,
            _ = tokio::signal::ctrl_c(), if !child_ct.is_cancelled() => {
                tracing::debug!("SIGINT received during REPL operation, cancelling child operation");
                child_ct.cancel();
            }
        }
    }
}

impl RemoteRepl {
    /// Creates a new `RemoteRepl` driving engine.
    ///
    /// # Arguments
    ///
    /// * `session` - Active connected remote session in [`Ready`] state.
    /// * `config` - Client configuration.
    pub fn new(session: RemoteSession<Ready>, config: Config, disable_history: bool) -> Self {
        Self {
            session: Some(session),
            config,
            dispatcher: Arc::new(NoopLocalCommandDispatcher),
            disable_history,
            line_editor: None,
            shared_history: None,
            break_signal: Arc::new(AtomicBool::new(false)),
            use_color: false,
            last_exit_code: 0,
            last_duration: None,
            output: ReplOutput::new(),
        }
    }

    fn reset_line_editor(&mut self) {
        if self.line_editor.is_some()
            && let Some(ref history) = self.shared_history
        {
            self.line_editor = Some(build_line_editor(
                &self.config,
                Box::new(history.clone()),
                Some(self.cwd()),
                self.break_signal.clone(),
                self.use_color,
            ));
        }
    }

    /// Sets the local command and hotkey dispatcher for intercepted `intelli-shell` invocations.
    pub fn with_dispatcher(mut self, dispatcher: Arc<dyn LocalCommandDispatcher>) -> Self {
        self.dispatcher = dispatcher;
        self
    }

    /// Sets the output sink for the REPL engine.
    pub fn with_output(mut self, output: ReplOutput) -> Self {
        self.output = output;
        self
    }

    /// Returns a reference to the REPL output sink.
    pub fn output(&self) -> &ReplOutput {
        &self.output
    }

    /// Returns a mutable reference to the REPL output sink.
    pub fn output_mut(&mut self) -> &mut ReplOutput {
        &mut self.output
    }

    /// Returns a reference to the remote context, if the session is present.
    pub fn context(&self) -> Option<&RemoteContext> {
        self.session.as_ref().map(|s| s.context())
    }

    fn session_alive(&mut self) -> bool {
        self.session.as_mut().map(|s| s.is_alive()).unwrap_or(false)
    }

    fn cwd(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.context().cwd().to_string())
            .unwrap_or_default()
    }

    fn render_current_prompt(&self, use_color: bool) -> (RemotePrompt, String) {
        let (context, telemetry) = match &self.session {
            Some(s) => (s.context(), s.telemetry()),
            None => {
                let fallback_indicator = self.config.remote.prompt.indicator.clone();
                return (
                    RemotePrompt {
                        left: String::new(),
                        right: String::new(),
                        indicator: fallback_indicator.clone(),
                    },
                    fallback_indicator,
                );
            }
        };

        let prompt_ctx = PromptContext::new(
            context,
            self.last_exit_code,
            self.last_duration,
            telemetry,
            Some(&self.config.theme),
        );
        let prompt_left = PromptFormatter::render_prompt(
            &self.config.remote.prompt.left,
            &prompt_ctx,
            &self.config.remote.prompt.elements,
            use_color,
        );
        let prompt_right = PromptFormatter::render_prompt(
            &self.config.remote.prompt.right,
            &prompt_ctx,
            &self.config.remote.prompt.elements,
            use_color,
        );
        let prompt_indicator = self.config.remote.prompt.indicator.clone();
        let prompt_display = format!("{prompt_left}{prompt_indicator}");
        let prompt = RemotePrompt {
            left: prompt_left,
            right: prompt_right,
            indicator: prompt_indicator,
        };
        (prompt, prompt_display)
    }

    async fn read_next_signal<R: tokio::io::AsyncBufRead + Unpin>(
        &mut self,
        non_terminal_reader: &mut Option<R>,
        prompt: &RemotePrompt,
        cwd: &str,
        cancellation_token: &CancellationToken,
    ) -> crate::errors::Result<(Signal, String)> {
        if let Some(mut editor) = self.line_editor.take() {
            editor = editor.with_cwd(Some(cwd.to_string()));
            let prompt_clone = prompt.clone();
            let (editor, sig) = match tokio::task::spawn_blocking(move || {
                let sig = editor.read_line(&prompt_clone);
                (editor, sig)
            })
            .await
            {
                Ok((editor, sig)) => (editor, sig),
                Err(e) => {
                    return Err(AppError::Unexpected(
                        color_eyre::Report::new(e).wrap_err("REPL input reader task failed"),
                    ));
                }
            };

            let current = editor.current_buffer_contents().to_string();
            self.line_editor = Some(editor);
            let sig = match sig {
                Ok(sig) => sig,
                Err(err) => {
                    return Err(AppError::Unexpected(
                        color_eyre::Report::new(err).wrap_err("Reedline read_line failed"),
                    ));
                }
            };
            Ok((sig, current))
        } else if let Some(reader) = non_terminal_reader {
            tokio::select! {
                _ = cancellation_token.cancelled() => Ok((Signal::ExternalBreak(String::new()), String::new())),
                line_res = read_non_terminal_line(reader) => match line_res? {
                    Some(line) => Ok((Signal::Success(line.clone()), line)),
                    None => Ok((Signal::CtrlD, String::new())),
                }
            }
        } else {
            Ok((Signal::CtrlD, String::new()))
        }
    }

    async fn apply_local_outcome(
        &mut self,
        res: color_eyre::Result<LocalCommandOutcome>,
        origin: CommandOrigin,
        interactive: bool,
        prompt_display: &str,
        fallback_buf: &str,
        ct: &CancellationToken,
    ) -> crate::errors::Result<LoopControl> {
        match res {
            Ok(LocalCommandOutcome::Execute { cmd }) => {
                tracing::debug!("Executing selected command remotely: {cmd}");
                if origin == CommandOrigin::HotkeyTui && interactive {
                    self.output.print_prompt_and_command(prompt_display, Some(&cmd));
                    // Clear Reedline's suspended painter state so a short/silent remote command
                    // does not get overwritten by the next prompt re-anchoring to start_row.
                    self.reset_line_editor();
                } else {
                    self.output.println(format!("{prompt_display}{cmd}"));
                    self.output.flush();
                }
                self.execute_remote_and_record(&cmd, origin, ct).await
            }
            Ok(LocalCommandOutcome::Printed { failed, text }) => {
                self.last_exit_code = if failed { 1 } else { 0 };
                if failed {
                    self.output.eprintln(text);
                } else {
                    self.output.println(text);
                }
                self.output.flush();
                if origin == CommandOrigin::HotkeyTui {
                    self.reset_line_editor();
                }
                Ok(LoopControl::Continue)
            }
            Ok(LocalCommandOutcome::Output {
                failed,
                stdout,
                stderr,
                fileout,
            }) => {
                if origin == CommandOrigin::HotkeyTui {
                    self.last_exit_code = i32::from(failed);
                    if interactive {
                        self.output.clear_prompt_area(prompt_display);
                    }
                    let (stderr, target_cmd) =
                        resolve_buffer_replacement(stdout, stderr, fileout, fallback_buf.to_string());
                    if let Some(stderr) = stderr {
                        self.output.eprintln(stderr);
                        self.output.flush();
                    }
                    self.reset_line_editor();
                    if let Some(editor) = &mut self.line_editor {
                        editor.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(target_cmd)]);
                    }
                } else {
                    self.last_exit_code = if failed { 1 } else { 0 };
                    if let Some(stderr) = stderr.filter(|s| !s.is_empty()) {
                        self.output.eprintln(stderr);
                        self.output.flush();
                    }
                    if interactive && let Some(editor) = &mut self.line_editor {
                        if let Some(cmd) = fileout.filter(|c| !c.is_empty()) {
                            editor.run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(cmd)]);
                        } else if let Some(stdout) = stdout.filter(|s| !s.is_empty()) {
                            self.output.println(stdout);
                            self.output.flush();
                        }
                    } else if let Some(stdout) = stdout.filter(|s| !s.is_empty()) {
                        self.output.println(stdout);
                        self.output.flush();
                    }
                }
                Ok(LoopControl::Continue)
            }
            Err(err) => {
                self.last_exit_code = 1;
                if origin == CommandOrigin::HotkeyTui {
                    tracing::error!("TUI error: {err}");
                    if interactive {
                        self.output.clear_prompt_area(prompt_display);
                    }
                    self.output.error(&self.config.theme, &err);
                    self.output.flush();
                    self.reset_line_editor();
                    if let Some(editor) = &mut self.line_editor {
                        editor.run_edit_commands(&[
                            EditCommand::Clear,
                            EditCommand::InsertString(fallback_buf.to_string()),
                        ]);
                    }
                } else {
                    tracing::error!("Local subcommand error: {err}");
                    self.output.error(&self.config.theme, &err);
                    self.output.flush();
                }
                Ok(LoopControl::Continue)
            }
        }
    }

    async fn handle_local_subcommand(
        &mut self,
        trimmed_cmd: &str,
        prompt_display: &str,
        ct: &CancellationToken,
    ) -> crate::errors::Result<LoopControl> {
        let start_time = std::time::Instant::now();
        let invocation_cwd = self.cwd();
        let interactive = self.dispatcher.is_interactive_subcommand(trimmed_cmd);
        if interactive {
            self.output.flush();
            drain_crossterm_events();
        }
        let sub_ct = ct.child_token();
        let res = run_with_sigint(
            &sub_ct,
            self.dispatcher
                .dispatch_subcommand(trimmed_cmd, self.context(), sub_ct.clone()),
        )
        .await;
        if interactive {
            self.output.flush();
            drain_crossterm_events();
        }
        let elapsed = start_time.elapsed();
        let status = match &res {
            Ok(LocalCommandOutcome::Execute { .. }) => 0,
            Ok(LocalCommandOutcome::Printed { failed, .. }) | Ok(LocalCommandOutcome::Output { failed, .. }) => {
                i32::from(*failed)
            }
            Err(_) => 1,
        };
        if let Some(ctx) = self.session.as_ref().map(|s| s.context().clone()) {
            self.record_history_async(
                CommandOrigin::ReplLine,
                trimmed_cmd.to_string(),
                ctx,
                invocation_cwd,
                status,
                elapsed,
            )
            .await?;
        }
        self.apply_local_outcome(res, CommandOrigin::LocalSubcommand, interactive, prompt_display, "", ct)
            .await
    }

    async fn handle_hotkey_action(
        &mut self,
        action: &str,
        user_buf: &str,
        prompt_display: &str,
        ct: &CancellationToken,
    ) -> crate::errors::Result<LoopControl> {
        let Ok(hotkey) = action.parse::<HotkeyAction>() else {
            tracing::warn!("Unrecognized host command action: {action}");
            return Ok(LoopControl::Continue);
        };
        let history = fetch_recent_history(self.line_editor.as_ref(), 5);
        let interactive = hotkey.is_interactive();
        let cursor_byte = self
            .line_editor
            .as_ref()
            .map_or(user_buf.len(), |e| e.current_insertion_point());
        let prompt_owned = prompt_display.to_string();
        let buf_owned = user_buf.to_string();
        self.with_output_blocking(move |out| {
            out.clear_prompt_area_with_buffer(&prompt_owned, &buf_owned, cursor_byte);
            if interactive {
                let _ = std::io::Write::write_all(out, prompt_owned.as_bytes());
            }
            out.flush();
        })
        .await?;
        drain_crossterm_events();
        let hotkey_ct = ct.child_token();
        let res = run_with_sigint(
            &hotkey_ct,
            self.dispatcher
                .dispatch_hotkey(hotkey, user_buf, &history, self.context(), hotkey_ct.clone()),
        )
        .await;
        self.with_output_blocking(|out| out.flush()).await?;
        drain_crossterm_events();
        self.apply_local_outcome(res, CommandOrigin::HotkeyTui, interactive, prompt_display, user_buf, ct)
            .await
    }

    /// Executes a command on the remote host, streams output if in non-interactive mode,
    /// formats newlines, updates exit code and duration, and optionally records it to history.
    ///
    /// Returns `Ok(LoopControl::Continue)` if the session remains alive, or `Ok(LoopControl::Exit)` if disconnected.
    async fn execute_remote_and_record(
        &mut self,
        cmd: &str,
        origin: CommandOrigin,
        cancellation_token: &CancellationToken,
    ) -> crate::errors::Result<LoopControl> {
        let start_time = std::time::Instant::now();
        let Some(ref mut session) = self.session else {
            return Ok(LoopControl::Exit);
        };
        let invocation_cwd = session.context().cwd().to_string();
        let is_interactive = session.is_interactive();
        let exec_ct = cancellation_token.child_token();
        let opts = crate::remote::session::ready::ExecOptions::default().with_cancellation(exec_ct.clone());
        let exec_res = run_with_sigint(&exec_ct, session.execute_with(cmd, opts)).await;
        let ctx = session.context().clone();
        let is_alive = session.is_alive();
        match exec_res {
            Ok(result) => {
                let elapsed = start_time.elapsed();
                self.last_exit_code = result.status;
                self.last_duration = Some(elapsed);
                if !is_interactive {
                    self.output.print(&result.output);
                }
                if !result.trailing_newline {
                    self.output.println("");
                }
                self.output.flush();

                self.record_history_async(origin, cmd.to_string(), ctx, invocation_cwd, result.status, elapsed)
                    .await?;
            }
            Err(AppError::UserFacing(err)) => {
                self.last_exit_code = 1;
                if origin == CommandOrigin::HotkeyTui
                    && let Some(editor) = &mut self.line_editor
                {
                    editor.run_edit_commands(&[EditCommand::Clear]);
                }
                self.output.error(&self.config.theme, &err);
                self.output.flush();
                if !is_alive {
                    tracing::info!("Remote session disconnected, exiting REPL.");
                    return Ok(LoopControl::Exit);
                }
            }
            Err(AppError::Unexpected(report)) => return Err(AppError::Unexpected(report)),
        }

        self.dispatcher.on_remote_command_executed().await;

        if !is_alive {
            tracing::info!("Remote session disconnected, exiting REPL.");
            return Ok(LoopControl::Exit);
        }
        Ok(LoopControl::Continue)
    }

    /// Executes the interactive remote REPL loop until exit, EOF, or cancellation.
    #[instrument(skip_all)]
    pub async fn run(mut self, cancellation_token: CancellationToken) -> crate::errors::Result<()> {
        if io::stdin().is_terminal() {
            self.run_loop::<tokio::io::BufReader<tokio::io::Stdin>>(None, cancellation_token)
                .await
        } else {
            let reader = tokio::io::BufReader::new(tokio::io::stdin());
            self.run_with_reader(reader, cancellation_token).await
        }
    }

    /// Executes the REPL using a custom asynchronous non-terminal reader.
    ///
    /// Used in tests and non-interactive scripted environments.
    pub async fn run_with_reader<R: tokio::io::AsyncBufRead + Unpin>(
        &mut self,
        reader: R,
        cancellation_token: CancellationToken,
    ) -> crate::errors::Result<()> {
        self.run_loop(Some(reader), cancellation_token).await
    }

    async fn run_loop<R: tokio::io::AsyncBufRead + Unpin>(
        &mut self,
        mut non_terminal_reader: Option<R>,
        cancellation_token: CancellationToken,
    ) -> crate::errors::Result<()> {
        let is_tty = non_terminal_reader.is_none() && io::stdin().is_terminal();
        let use_color = should_use_color(std::io::stdout().is_terminal());
        self.use_color = use_color;

        let break_signal = Arc::new(AtomicBool::new(false));
        self.break_signal = break_signal.clone();
        let break_sig_clone = break_signal.clone();
        let cancel_token = cancellation_token.clone();
        let cancel_task = tokio::spawn(async move {
            cancel_token.cancelled().await;
            break_sig_clone.store(true, Ordering::Relaxed);
        });
        let _cancel_guard = AbortOnDrop(cancel_task);

        if is_tty {
            let (target_scope, cwd) = self
                .session
                .as_ref()
                .map(|s| (s.context().target_scope(), s.context().cwd().to_string()))
                .unwrap_or_else(|| (crate::model::TargetScope::Local, String::new()));
            let config_clone = self.config.clone();
            let disable_history = self.disable_history;
            let built_history =
                tokio::task::spawn_blocking(move || build_history(&config_clone, target_scope, disable_history))
                    .await
                    .map_err(|e| AppError::Unexpected(color_eyre::Report::from(e)))?;
            let history = SharedHistory::new(built_history);
            self.shared_history = Some(history.clone());
            self.line_editor = Some(build_line_editor(
                &self.config,
                Box::new(history),
                Some(cwd),
                break_signal.clone(),
                use_color,
            ));
        } else {
            self.shared_history = None;
            self.line_editor = None;
        }

        self.last_exit_code = 0;
        self.last_duration = None;

        loop {
            if cancellation_token.is_cancelled() {
                tracing::info!("Cancellation received, exiting REPL session.");
                break;
            }

            if !self.session_alive() {
                tracing::info!("Remote session is no longer active, exiting REPL.");
                break;
            }

            let (prompt, prompt_display) = self.render_current_prompt(use_color);
            let cwd = self.cwd();

            let (signal, current_line) = self
                .read_next_signal(&mut non_terminal_reader, &prompt, &cwd, &cancellation_token)
                .await?;

            let loop_control = match signal {
                Signal::Success(line) => {
                    let Some(cmd) = prepare_remote_command(&line) else {
                        continue;
                    };

                    if is_repl_exit_command(cmd) {
                        tracing::info!("Closing remote REPL session.");
                        LoopControl::Exit
                    } else if is_intelli_shell_command(cmd.trim()) {
                        self.handle_local_subcommand(cmd.trim(), &prompt_display, &cancellation_token)
                            .await?
                    } else {
                        self.execute_remote_and_record(cmd, CommandOrigin::ReplLine, &cancellation_token)
                            .await?
                    }
                }
                Signal::HostCommand(action) => {
                    self.handle_hotkey_action(&action, &current_line, &prompt_display, &cancellation_token)
                        .await?
                }
                Signal::CtrlC(_) => {
                    self.output.print_ctrl_c();
                    if let Some(ref mut editor) = self.line_editor {
                        editor.run_edit_commands(&[EditCommand::Clear]);
                    }
                    LoopControl::Continue
                }
                Signal::CtrlD => {
                    self.output.print_ctrl_d();
                    tracing::info!("EOF received, exiting REPL session.");
                    LoopControl::Exit
                }
                Signal::ExternalBreak(_) if cancellation_token.is_cancelled() => {
                    tracing::info!("Cancellation received, exiting REPL session.");
                    LoopControl::Exit
                }
                _ => LoopControl::Continue,
            };

            if loop_control.is_exit() {
                break;
            }
        }

        Ok(())
    }

    async fn with_output_blocking(&mut self, f: impl FnOnce(&mut ReplOutput) + Send + 'static) -> Result<()> {
        let mut output = std::mem::replace(&mut self.output, ReplOutput::sink());
        let restored = tokio::task::spawn_blocking(move || {
            f(&mut output);
            output
        })
        .await
        .map_err(|e| AppError::Unexpected(color_eyre::Report::from(e)))?;
        self.output = restored;
        Ok(())
    }

    async fn record_history_async(
        &mut self,
        origin: CommandOrigin,
        cmd: String,
        ctx: crate::remote::RemoteContext,
        invocation_cwd: String,
        status: i32,
        elapsed: std::time::Duration,
    ) -> Result<()> {
        let Some(mut editor) = self.line_editor.take() else {
            return Ok(());
        };
        let restored = tokio::task::spawn_blocking(move || {
            record_history(&mut editor, origin, &cmd, &ctx, &invocation_cwd, status, elapsed);
            editor
        })
        .await
        .map_err(|e| AppError::Unexpected(color_eyre::Report::from(e)))?;
        self.line_editor = Some(restored);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
