//! Ready state implementation for interactive command execution.

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{
    super::{
        protocol::{Osc133Decoder, PromptPhase, TerminalEvent},
        shell::RemoteShell,
        terminal::LocalTerminal,
        transport::RemoteTransport,
    },
    Connecting, Ready, RemoteContext, RemoteSession,
};
use crate::{
    config::Config,
    errors::{AppError, UserFacingError},
};

/// Output and status resulting from executing a command in a remote session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExecutionResult {
    /// Captured stdout/stderr text (populated in non-terminal mode; empty in interactive mode).
    pub output: String,
    /// Exit status code returned by the remote command.
    pub status: i32,
    /// Whether the command's output ended with a trailing newline (or produced no output).
    pub trailing_newline: bool,
}

/// Execution options controlling command timeout and cooperative cancellation.
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// Optional maximum timeout allowed for execution.
    pub timeout: Option<Duration>,
    /// Optional cancellation token allowing cooperative interruption.
    pub cancellation: Option<CancellationToken>,
}

impl ExecOptions {
    /// Creates a default set of execution options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an execution timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets a cancellation token.
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }
}

/// Lightweight incremental ANSI/OSC escape sequence parser state for tracking visible output bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum EscapeParseState {
    #[default]
    Normal,
    /// Saw ESC (`0x1b`)
    Esc,
    /// Inside CSI (`ESC [`), ends on `0x40..=0x7e`
    Csi,
    /// Inside OSC (`ESC ]`), ends on BEL (`0x07`) or ST (`ESC \`)
    Osc,
    /// Saw ESC inside OSC (potential ST `ESC \`)
    OscEsc,
    /// Inside DCS/APC/PM/SOS (`ESC P`, `ESC _`, `ESC ^`, `ESC X`), ends on ST (`ESC \`) or BEL (`0x07`)
    StringSeq,
    /// Saw ESC inside DCS/APC/PM/SOS
    StringEsc,
    /// Saw charset designation introducer (`ESC (`, `ESC )`, `ESC *`, `ESC +`), consumes 1 final byte
    Charset,
}

fn is_title_osc(seq: &[u8]) -> bool {
    seq.starts_with(b"\x1b]0;") || seq.starts_with(b"\x1b]1;") || seq.starts_with(b"\x1b]2;")
}

/// Accumulator tracking output bytes, last visible byte, and exit status during command execution.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExecutionAccumulator {
    pub(crate) captured: Vec<u8>,
    pub(crate) last_visible_byte: Option<u8>,
    pub(crate) status: i32,
    escape_state: EscapeParseState,
    pending_osc: Vec<u8>,
}

impl ExecutionAccumulator {
    fn handle_esc_byte(&mut self, b: u8, is_interactive: bool) {
        match b {
            b'[' => {
                self.escape_state = EscapeParseState::Csi;
                if !is_interactive {
                    self.captured.extend_from_slice(&self.pending_osc);
                    self.pending_osc.clear();
                    self.captured.push(b);
                }
            }
            b']' => {
                self.escape_state = EscapeParseState::Osc;
                if !is_interactive {
                    self.pending_osc.push(b);
                }
            }
            b'P' | b'_' | b'^' | b'X' => {
                self.escape_state = EscapeParseState::StringSeq;
                if !is_interactive {
                    self.captured.extend_from_slice(&self.pending_osc);
                    self.pending_osc.clear();
                    self.captured.push(b);
                }
            }
            b'(' | b')' | b'*' | b'+' => {
                self.escape_state = EscapeParseState::Charset;
                if !is_interactive {
                    self.captured.extend_from_slice(&self.pending_osc);
                    self.pending_osc.clear();
                    self.captured.push(b);
                }
            }
            0x1b => {
                self.escape_state = EscapeParseState::Esc;
                if !is_interactive {
                    self.captured.extend_from_slice(&self.pending_osc);
                    self.pending_osc.clear();
                    self.pending_osc.push(b);
                }
            }
            _ => {
                self.escape_state = EscapeParseState::Normal;
                if !is_interactive {
                    self.captured.extend_from_slice(&self.pending_osc);
                    self.pending_osc.clear();
                    self.captured.push(b);
                }
            }
        }
    }

    pub(crate) fn record_output(&mut self, chunk: &[u8], is_interactive: bool) {
        for &b in chunk {
            match self.escape_state {
                EscapeParseState::Normal => {
                    if b == 0x1b {
                        self.escape_state = EscapeParseState::Esc;
                        if !is_interactive {
                            self.pending_osc.clear();
                            self.pending_osc.push(b);
                        }
                    } else {
                        if matches!(b, b'\n' | b'\r' | b'\t') || (b >= 0x20 && b != 0x7f) {
                            self.last_visible_byte = Some(b);
                        }
                        if !is_interactive {
                            self.captured.push(b);
                        }
                    }
                }
                EscapeParseState::Esc => {
                    self.handle_esc_byte(b, is_interactive);
                }
                EscapeParseState::Csi => {
                    if b == 0x1b {
                        self.escape_state = EscapeParseState::Esc;
                        if !is_interactive {
                            self.pending_osc.clear();
                            self.pending_osc.push(b);
                        }
                    } else {
                        if !is_interactive {
                            self.captured.push(b);
                        }
                        if (0x40..=0x7e).contains(&b) {
                            self.escape_state = EscapeParseState::Normal;
                        }
                    }
                }
                EscapeParseState::Osc => {
                    if b == 0x07 {
                        self.escape_state = EscapeParseState::Normal;
                        if !is_interactive {
                            self.pending_osc.push(b);
                            if !is_title_osc(&self.pending_osc) {
                                self.captured.extend_from_slice(&self.pending_osc);
                            }
                            self.pending_osc.clear();
                        }
                    } else if b == 0x1b {
                        self.escape_state = EscapeParseState::OscEsc;
                        if !is_interactive {
                            self.pending_osc.push(b);
                        }
                    } else if !is_interactive {
                        self.pending_osc.push(b);
                    }
                }
                EscapeParseState::OscEsc => {
                    if b == b'\\' {
                        self.escape_state = EscapeParseState::Normal;
                        if !is_interactive {
                            self.pending_osc.push(b);
                            if !is_title_osc(&self.pending_osc) {
                                self.captured.extend_from_slice(&self.pending_osc);
                            }
                            self.pending_osc.clear();
                        }
                    } else {
                        if !is_interactive {
                            let trailing_esc = self.pending_osc.pop();
                            self.captured.extend_from_slice(&self.pending_osc);
                            self.pending_osc.clear();
                            if let Some(esc) = trailing_esc {
                                self.pending_osc.push(esc);
                            }
                        }
                        self.handle_esc_byte(b, is_interactive);
                    }
                }
                EscapeParseState::StringSeq => {
                    if !is_interactive {
                        self.captured.push(b);
                    }
                    if b == 0x07 {
                        self.escape_state = EscapeParseState::Normal;
                    } else if b == 0x1b {
                        self.escape_state = EscapeParseState::StringEsc;
                    }
                }
                EscapeParseState::StringEsc => {
                    if !is_interactive {
                        self.captured.push(b);
                    }
                    if b == b'\\' {
                        self.escape_state = EscapeParseState::Normal;
                    } else if b != 0x1b {
                        self.escape_state = EscapeParseState::StringSeq;
                    }
                }
                EscapeParseState::Charset => {
                    if !is_interactive {
                        self.captured.push(b);
                    }
                    self.escape_state = EscapeParseState::Normal;
                }
            }
        }
    }

    pub(crate) fn into_result(mut self, is_interactive: bool) -> RemoteExecutionResult {
        if !is_interactive && !self.pending_osc.is_empty() {
            if !is_title_osc(&self.pending_osc) {
                self.captured.extend_from_slice(&self.pending_osc);
            }
            self.pending_osc.clear();
        }

        let trailing_newline = self.last_visible_byte.is_none() || self.last_visible_byte == Some(b'\n');

        let output = if is_interactive {
            String::new()
        } else {
            String::from_utf8_lossy(&self.captured).to_string()
        };

        RemoteExecutionResult {
            output,
            status: self.status,
            trailing_newline,
        }
    }
}

#[cfg(test)]
pub(crate) fn finalize_execution(accumulator: ExecutionAccumulator, is_interactive: bool) -> RemoteExecutionResult {
    accumulator.into_result(is_interactive)
}

/// Action resulting from processing a single decoded terminal event in a ready session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalEventAction {
    /// Output bytes to forward to the local terminal or accumulator.
    Output(Vec<u8>),
    /// Nonced `OSC 133;C` marker indicating command execution has started (echo finished).
    CommandExecuted,
    /// Prompt boundary indicating remote command finished with the given exit code.
    Finished(i32),
    /// Handled internally (e.g., CPR query responded or intermediate prompt boundary).
    Handled,
}

/// Maximum bytes buffered before `OSC 133;C` (`CommandExecuted`) before failing open.
const MAX_PRE_EXEC_ECHO_BUFFER: usize = 64 * 1024;

/// Buffers pre-execution terminal output for shells that ignore `stty -echo` (e.g. Fish)
/// until the nonced `OSC 133;C` (`CommandExecuted`) marker signals that command output has begun.
#[derive(Debug, Default)]
struct PreExecEchoFilter {
    active: bool,
    buffered: Vec<u8>,
}

impl PreExecEchoFilter {
    fn new(suppress: bool) -> Self {
        Self {
            active: suppress,
            buffered: Vec::new(),
        }
    }

    fn on_output(&mut self, chunk: Vec<u8>) -> Option<Vec<u8>> {
        if !self.active {
            return Some(chunk);
        }
        if self.buffered.len().saturating_add(chunk.len()) > MAX_PRE_EXEC_ECHO_BUFFER {
            self.active = false;
            let mut out = std::mem::take(&mut self.buffered);
            out.extend_from_slice(&chunk);
            return Some(out);
        }
        self.buffered.extend_from_slice(&chunk);
        None
    }

    fn on_command_executed(&mut self) {
        self.active = false;
        self.buffered.clear();
    }

    fn flush_pending(&mut self) -> Option<Vec<u8>> {
        self.active = false;
        if self.buffered.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buffered))
        }
    }
}

impl RemoteSession<Ready> {
    /// Connects a transport and completes the environment handshake and setup using the provided local terminal.
    #[instrument(skip_all)]
    pub async fn connect_with_transport(
        transport: Box<dyn RemoteTransport>,
        context: RemoteContext,
        terminal: Box<dyn LocalTerminal>,
        config: &Config,
    ) -> crate::errors::Result<Self> {
        let connecting = RemoteSession::<Connecting>::from_transport(transport, context).with_terminal(terminal);
        let mut session = connecting.handshake().await?;
        session.setup(config).await?;
        let effective_shell = session.context().effective_shell();
        let shell_name = effective_shell.name();
        tracing::info!(
            "Connected to remote session: {} ({}) [{}]",
            session.context().canonical_destination(),
            session.context().cwd(),
            shell_name
        );
        Ok(session)
    }

    /// Sends interrupt signal down the remote channel
    pub async fn send_ctrl_c(&mut self) -> crate::errors::Result<()> {
        self.transport.send_interrupt().await
    }

    /// Executes a command in the remote session with specified execution options,
    /// returning [`RemoteExecutionResult`].
    pub async fn execute_with(
        &mut self,
        command: &str,
        opts: ExecOptions,
    ) -> crate::errors::Result<RemoteExecutionResult> {
        let is_terminal = self.terminal.is_interactive();
        let effective_timeout = match opts.timeout {
            Some(t) => Some(t),
            None if !is_terminal => Some(self.timeouts.non_interactive_command),
            None => None,
        };

        if let Some(dur) = effective_timeout {
            match tokio::time::timeout(dur, self.execute_inner(command, opts.cancellation.as_ref())).await {
                Ok(res) => res,
                Err(_) => {
                    let _ = self.send_ctrl_c().await;
                    self.drain_after_interrupt().await;
                    Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                        "Remote command execution timed out after {dur:?}: {command}"
                    ))))
                }
            }
        } else {
            self.execute_inner(command, opts.cancellation.as_ref()).await
        }
    }

    /// Executes a command in the remote session with default options, returning [`RemoteExecutionResult`].
    pub async fn execute(&mut self, command: &str) -> crate::errors::Result<RemoteExecutionResult> {
        self.execute_with(command, ExecOptions::default()).await
    }

    /// Dispatches a single decoded terminal event, updating session state and responding to CPR queries.
    pub(crate) async fn handle_terminal_event(
        &mut self,
        event: TerminalEvent,
    ) -> crate::errors::Result<TerminalEventAction> {
        match event {
            TerminalEvent::Output(chunk) => Ok(TerminalEventAction::Output(chunk)),
            TerminalEvent::QueryCursorPosition => {
                self.send_cpr_response().await?;
                Ok(TerminalEventAction::Handled)
            }
            TerminalEvent::PromptBoundary(PromptPhase::CommandExecuted) => Ok(TerminalEventAction::CommandExecuted),
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code,
                new_cwd,
                telemetry,
            }) => {
                self.apply_execution_finished(new_cwd, telemetry);
                Ok(TerminalEventAction::Finished(exit_code))
            }
            TerminalEvent::PromptBoundary(_) => Ok(TerminalEventAction::Handled),
        }
    }

    async fn dispatch_pump_events(
        &mut self,
        events: impl IntoIterator<Item = TerminalEvent>,
        on_output: &mut impl FnMut(&[u8]),
        status: &mut Option<i32>,
    ) -> crate::errors::Result<()> {
        for event in events {
            match self.handle_terminal_event(event).await? {
                TerminalEventAction::Output(chunk) => {
                    on_output(&chunk);
                }
                TerminalEventAction::Finished(code) => {
                    *status = Some(code);
                }
                TerminalEventAction::CommandExecuted | TerminalEventAction::Handled => {}
            }
        }
        Ok(())
    }

    /// Consumes incoming transport output, feeds the OSC 133 decoder, and processes terminal events
    /// until the decoder signals completion.
    async fn pump_until_done(
        &mut self,
        decoder: &mut Osc133Decoder,
        on_output: &mut impl FnMut(&[u8]),
    ) -> crate::errors::Result<Option<i32>> {
        let mut buf = [0u8; 1024];
        let mut status = None;
        while !decoder.is_done() {
            let n = self.transport.read_output(&mut buf).await?;
            if n == 0 {
                self.disconnected = true;
                return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                    "Remote session disconnected".to_string(),
                )));
            }
            self.dispatch_pump_events(decoder.feed(&buf[..n]), on_output, &mut status)
                .await?;
        }

        self.dispatch_pump_events(decoder.flush(), on_output, &mut status)
            .await?;

        Ok(status)
    }

    /// Briefly waits for the remote shell to process an interrupt (`SIGINT`) and emit its
    /// prompt completion boundary so that a subsequent command does not consume a stale marker.
    pub(crate) async fn drain_after_interrupt(&mut self) {
        let grace = self.timeouts.interrupt_drain;
        let mut decoder = Osc133Decoder::with_nonce(&self.nonce);
        match tokio::time::timeout(grace, self.pump_until_done(&mut decoder, &mut |_| {})).await {
            Ok(Ok(_)) => {
                self.pending_stale_done = false;
            }
            Ok(Err(_)) | Err(_) => {
                self.pending_stale_done = true;
            }
        }
        self.transport.drain_pending_output();
    }

    async fn dispatch_execution_events(
        &mut self,
        events: impl IntoIterator<Item = TerminalEvent>,
        is_terminal: bool,
        accumulator: &mut ExecutionAccumulator,
        echo_filter: &mut PreExecEchoFilter,
    ) -> crate::errors::Result<()> {
        for event in events {
            match self.handle_terminal_event(event).await? {
                TerminalEventAction::Output(chunk) => {
                    if let Some(filtered) = echo_filter.on_output(chunk) {
                        accumulator.record_output(&filtered, is_terminal);
                        self.terminal.write_output(&filtered).await;
                    }
                }
                TerminalEventAction::CommandExecuted => {
                    echo_filter.on_command_executed();
                }
                TerminalEventAction::Finished(exit_code) => {
                    if let Some(pending) = echo_filter.flush_pending() {
                        accumulator.record_output(&pending, is_terminal);
                        self.terminal.write_output(&pending).await;
                    }
                    accumulator.status = exit_code;
                }
                TerminalEventAction::Handled => {}
            }
        }
        Ok(())
    }

    async fn flush_drain_events(&mut self, events: impl IntoIterator<Item = TerminalEvent>, is_terminal: bool) {
        if !is_terminal {
            return;
        }
        for event in events {
            if let TerminalEvent::Output(chunk) = event {
                self.terminal.write_output(&chunk).await;
            }
        }
    }

    async fn drain_on_unexpected_disconnect(&mut self, decoder: &mut Osc133Decoder, is_terminal: bool) {
        let per_read_timeout = self.timeouts.disconnect_drain;
        let mut drained = Vec::new();
        let mut drain_chunk = [0u8; 4096];
        Self::drain_transport_bounded(&mut self.transport, &mut drained, &mut drain_chunk, per_read_timeout).await;
        if !drained.is_empty() {
            let events = decoder.feed(&drained);
            self.flush_drain_events(events, is_terminal).await;
        }
        let events = decoder.flush();
        self.flush_drain_events(events, is_terminal).await;
    }

    async fn prepare_execution(
        &mut self,
        command: &str,
    ) -> crate::errors::Result<super::super::terminal::RawModeGuard> {
        if !self.is_alive() {
            return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                "Remote session disconnected".to_string(),
            )));
        }

        let is_terminal = self.terminal.is_interactive();
        if is_terminal && let Some((cols, rows)) = self.terminal.size() {
            let _ = self.resize(cols, rows);
        }

        let raw_guard = self.terminal.enter_raw()?;
        self.transport.drain_pending_output();
        if self.pending_stale_done {
            let mut decoder = Osc133Decoder::with_nonce(&self.nonce);
            let _ = tokio::time::timeout(
                self.timeouts.interrupt_drain,
                self.pump_until_done(&mut decoder, &mut |_| {}),
            )
            .await;
            self.pending_stale_done = false;
            self.transport.drain_pending_output();
        }

        let cmd_formatted = self.remote_shell().format_command(command);
        self.transport.send(cmd_formatted.as_bytes()).await?;

        Ok(raw_guard)
    }

    async fn run_execution_loop(
        &mut self,
        cancellation_token: Option<&CancellationToken>,
    ) -> crate::errors::Result<ExecutionAccumulator> {
        let is_terminal = self.terminal.is_interactive();
        let mut decoder = Osc133Decoder::with_nonce(&self.nonce);
        let mut accumulator = ExecutionAccumulator::default();
        let mut echo_filter = PreExecEchoFilter::new(matches!(
            self.remote_shell(),
            RemoteShell::Fish | RemoteShell::PowerShellCore | RemoteShell::WindowsPowerShell
        ));

        let mut check_interval = tokio::time::interval(Duration::from_millis(50));
        check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut read_chunk = [0u8; 4096];

        while !decoder.is_done() {
            tokio::select! {
                res = self.transport.read_output(&mut read_chunk) => {
                    let n = res?;
                    if n == 0 {
                        self.disconnected = true;
                        if is_terminal && let Some(pending) = echo_filter.flush_pending() {
                            self.terminal.write_output(&pending).await;
                        }
                        self.drain_on_unexpected_disconnect(&mut decoder, is_terminal).await;
                        return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                            "Remote session disconnected".to_string(),
                        )));
                    }
                    self.dispatch_execution_events(
                        decoder.feed(&read_chunk[..n]),
                        is_terminal,
                        &mut accumulator,
                        &mut echo_filter,
                    )
                    .await?;
                }
                event_opt = self.terminal.next_event() => {
                    if let Some(event) = event_opt {
                        let _ = self.handle_local_terminal_event(event, false).await?;
                    }
                }
                _ = async {
                    match cancellation_token {
                        Some(token) => token.cancelled().await,
                        None => futures_util::future::pending().await,
                    }
                } => {
                    let _ = self.transport.send_interrupt().await;
                    self.drain_after_interrupt().await;
                    return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                        "Remote command cancelled".to_string(),
                    )));
                }
                _ = check_interval.tick() => {
                    if self.transport.try_wait().is_some() {
                        self.disconnected = true;
                        if is_terminal && let Some(pending) = echo_filter.flush_pending() {
                            self.terminal.write_output(&pending).await;
                        }
                        self.drain_on_unexpected_disconnect(&mut decoder, is_terminal).await;
                        return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                            "Remote session disconnected".to_string(),
                        )));
                    }
                }
            }
        }

        self.dispatch_execution_events(decoder.flush(), is_terminal, &mut accumulator, &mut echo_filter)
            .await?;

        Ok(accumulator)
    }

    async fn execute_inner(
        &mut self,
        command: &str,
        cancellation_token: Option<&CancellationToken>,
    ) -> crate::errors::Result<RemoteExecutionResult> {
        let mut raw_guard = self.prepare_execution(command).await?;
        let is_interactive = self.terminal.is_interactive();
        let loop_res = self.run_execution_loop(cancellation_token).await;
        raw_guard.disable();
        let accumulator = loop_res?;
        Ok(accumulator.into_result(is_interactive))
    }

    /// Configures shell integration on the remote host (prompt hooks, telemetry, and window sizes)
    #[instrument(skip_all)]
    pub async fn setup(&mut self, config: &Config) -> crate::errors::Result<()> {
        let (cols, rows) = self.terminal.size().unwrap_or((80, 24));
        let shell = self.remote_shell();
        let active_elements = config.remote.active_elements();
        let resolved_elements: Vec<(&str, &str)> = active_elements
            .iter()
            .filter_map(|(token, cfg)| shell.resolve_element_command(cfg).map(|cmd| (*token, cmd)))
            .collect();
        let integration_cmd = shell.setup_script(cols, rows, &resolved_elements, Some(&self.nonce));

        self.transport.send(integration_cmd.as_bytes()).await?;

        let mut setup_decoder = Osc133Decoder::with_nonce(&self.nonce);
        let timeout_duration = self.timeouts.setup;
        let pump_res =
            tokio::time::timeout(timeout_duration, self.pump_until_done(&mut setup_decoder, &mut |_| {})).await;

        match pump_res {
            Ok(Ok(_)) => {}
            Ok(Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))))
                if msg.contains("disconnected") =>
            {
                return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                    "Remote session disconnected during shell integration setup".to_string(),
                )));
            }
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                    "Shell integration setup timed out".to_string(),
                )));
            }
        }

        self.transport.drain_pending_output();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        config::Config,
        errors::{AppError, UserFacingError},
        remote::{
            RemoteContext,
            shell::RemoteShell,
            testing::{ScriptedTerminal, ScriptedTransport},
            transport::TransportExitStatus,
        },
    };

    #[test]
    fn test_finalize_execution_interactive() {
        // 1. Empty output in interactive mode -> empty string, trailing_newline = true
        let acc_empty = ExecutionAccumulator {
            captured: vec![b'a', b'b'],
            last_visible_byte: None,
            status: 0,
            ..Default::default()
        };
        let res = finalize_execution(acc_empty, true);
        assert_eq!(res.status, 0);
        assert_eq!(res.output, "");
        assert!(res.trailing_newline);

        // 2. Interactive with newline last byte -> trailing_newline = true
        let acc_nl = ExecutionAccumulator {
            last_visible_byte: Some(b'\n'),
            status: 42,
            ..Default::default()
        };
        let res = finalize_execution(acc_nl, true);
        assert_eq!(res.status, 42);
        assert_eq!(res.output, "");
        assert!(res.trailing_newline);

        // 3. Interactive with bare carriage return last byte -> trailing_newline = false (cursor not on a fresh line)
        let acc_cr = ExecutionAccumulator {
            last_visible_byte: Some(b'\r'),
            status: 0,
            ..Default::default()
        };
        let res = finalize_execution(acc_cr, true);
        assert!(!res.trailing_newline);

        // 4. Interactive without trailing newline -> trailing_newline = false
        let acc_no_nl = ExecutionAccumulator {
            last_visible_byte: Some(b'z'),
            status: 1,
            ..Default::default()
        };
        let res = finalize_execution(acc_no_nl, true);
        assert_eq!(res.status, 1);
        assert_eq!(res.output, "");
        assert!(!res.trailing_newline);
    }

    #[test]
    fn test_finalize_execution_non_interactive() {
        // 1. Non-interactive empty output -> empty string, trailing_newline = true
        let acc_empty = ExecutionAccumulator::default();
        let res = finalize_execution(acc_empty, false);
        assert_eq!(res.status, 0);
        assert_eq!(res.output, "");
        assert!(res.trailing_newline);

        // 2. Non-interactive output with trailing newline -> output preserved, trailing_newline = true
        let mut acc_nl = ExecutionAccumulator::default();
        acc_nl.record_output(b"hello world\n", false);
        let res = finalize_execution(acc_nl, false);
        assert_eq!(res.status, 0);
        assert_eq!(res.output, "hello world\n");
        assert!(res.trailing_newline);

        // 3. Non-interactive output without trailing newline -> output preserved, trailing_newline = false
        let mut acc_no_nl = ExecutionAccumulator {
            status: 127,
            ..Default::default()
        };
        acc_no_nl.record_output(b"no newline here", false);
        let res = finalize_execution(acc_no_nl, false);
        assert_eq!(res.status, 127);
        assert_eq!(res.output, "no newline here");
        assert!(!res.trailing_newline);
    }

    #[test]
    fn test_accumulator_ignores_trailing_osc_and_ansi_csi_for_trailing_newline() {
        // 1. Trailing OSC 0 window title (BEL) after newline -> trailing_newline = true, stripped from non-interactive
        let mut acc_title = ExecutionAccumulator::default();
        acc_title.record_output(b"hello\n\x1b]0;user@host: ~\x07", false);
        let res = finalize_execution(acc_title, false);
        assert!(res.trailing_newline);
        assert_eq!(res.output, "hello\n");

        // 2. Trailing OSC 2 window title (ST) after newline in interactive mode -> trailing_newline = true
        let mut acc_title_st = ExecutionAccumulator::default();
        acc_title_st.record_output(b"hello\n\x1b]2;user@host\x1b\\", true);
        let res = finalize_execution(acc_title_st, true);
        assert!(res.trailing_newline);
        assert_eq!(res.output, "");

        // 3. Trailing ANSI SGR reset after newline, split across chunks -> trailing_newline = true
        let mut acc_csi = ExecutionAccumulator::default();
        acc_csi.record_output(b"\x1b[32mhello\n\x1b[", true);
        acc_csi.record_output(b"0m", true);
        let res = finalize_execution(acc_csi, true);
        assert!(res.trailing_newline);

        // 4. Output WITHOUT trailing newline followed by OSC title and CSI reset -> trailing_newline = false
        let mut acc_no_nl = ExecutionAccumulator::default();
        acc_no_nl.record_output(b"no-nl\x1b[0m\x1b]0;title\x07", false);
        let res = finalize_execution(acc_no_nl, false);
        assert!(!res.trailing_newline);
        assert_eq!(res.output, "no-nl\x1b[0m");

        // 5. Only OSC title (no visible output) -> trailing_newline = true, empty non-interactive output
        let mut acc_only_osc = ExecutionAccumulator::default();
        acc_only_osc.record_output(b"\x1b]0;user@host: ~\x07", false);
        let res = finalize_execution(acc_only_osc, false);
        assert!(res.trailing_newline);
        assert_eq!(res.output, "");
    }

    #[tokio::test]
    async fn test_handle_terminal_event_routing() {
        use std::collections::HashMap;

        let mock_transport = ScriptedTransport::canned(Vec::new());
        let input_written = mock_transport.input_written.clone();
        let mut session =
            RemoteSession::ready_from_transport(Box::new(mock_transport), RemoteContext::mock("user@host:22"));

        // 1. Output event
        let out_action = session
            .handle_terminal_event(TerminalEvent::Output(b"data".to_vec()))
            .await
            .unwrap();
        assert_eq!(out_action, TerminalEventAction::Output(b"data".to_vec()));

        // 2. QueryCursorPosition responds with CPR
        let cpr_action = session
            .handle_terminal_event(TerminalEvent::QueryCursorPosition)
            .await
            .unwrap();
        assert_eq!(cpr_action, TerminalEventAction::Handled);
        assert_eq!(*input_written.lock().unwrap(), crate::remote::protocol::CPR_RESPONSE);

        // 3. PromptBoundary updates cwd and telemetry and finishes
        let mut telemetry = HashMap::new();
        telemetry.insert("branch".to_string(), "feat/repl".to_string());
        let boundary_action = session
            .handle_terminal_event(TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: Some("/new/path".to_string()),
                telemetry,
            }))
            .await
            .unwrap();
        assert_eq!(boundary_action, TerminalEventAction::Finished(0));
        assert_eq!(session.context().cwd(), "/new/path");
        assert_eq!(session.telemetry().get("branch"), Some(&"feat/repl".to_string()));

        // 4. Intermediate prompt boundary is handled as no-op
        let start_action = session
            .handle_terminal_event(TerminalEvent::PromptBoundary(PromptPhase::PromptStart))
            .await
            .unwrap();
        assert_eq!(start_action, TerminalEventAction::Handled);
    }

    #[tokio::test]
    async fn test_session_execute_command_and_osc_1337_cwd_update() {
        let transport = ScriptedTransport::responder(|input| {
            let input_str = String::from_utf8_lossy(input);
            if input_str.contains("echo 'output of command'") {
                return b"output of command\n\x1b]1337;CurrentDir=testnc;/new/cwd\x07\x1b]1337;IntelliShellDone=testnc;0\x07".to_vec();
            }
            Vec::new()
        });

        let mut context = RemoteContext::mock("testuser@testhost:22");
        context.set_cwd("/old/cwd".to_string());
        context.set_remote_shell(Some(RemoteShell::Bash));

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnc");
        let res = session.execute("echo 'output of command'").await.unwrap();

        assert_eq!(res.status, 0);
        assert_eq!(res.output, "output of command\n");
        assert_eq!(session.context().cwd(), "/new/cwd");
    }

    #[tokio::test]
    async fn test_session_execute_nonzero_exit_code() {
        let transport = ScriptedTransport::responder(|_input| {
            b"command error\n\x1b]1337;IntelliShellDone=testexit;127\x07".to_vec()
        });

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testexit");
        let res = session.execute("failing_cmd").await.unwrap();
        assert_eq!(res.status, 127);
        assert_eq!(res.output, "command error\n");
    }

    #[tokio::test]
    async fn test_session_execute_eof_returns_error() {
        let mock_transport = ScriptedTransport::canned(Vec::new());

        let mut session = RemoteSession::ready_try_from_transport(Box::new(mock_transport), "user@host:22").unwrap();
        let res = session.execute("ls -la").await;

        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote session disconnected"),
                    "Expected disconnect message, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed error, got {other:?}"),
        }

        session.terminate();
    }

    #[tokio::test]
    async fn test_session_execute_alternate_screen_forwards_and_captures() {
        let mut large_payload = vec![b'A'; 10_000];
        large_payload.extend_from_slice(b"trailing-tail-line\n");
        large_payload.extend_from_slice(b"\x1b]1337;IntelliShellDone=testnc;0\x07");

        let payload_clone = large_payload.clone();
        let transport = ScriptedTransport::responder(move |_input| payload_clone.clone());

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testnc")
            .with_terminal(Box::new(ScriptedTerminal::new(vec![])));

        // 1. In interactive mode, memory is bounded and output string is empty
        let res = session.execute("cat bigfile").await.unwrap();
        assert_eq!(res.status, 0);
        assert_eq!(
            res.output, "",
            "Interactive output should be bounded and not retain captured output"
        );
        assert!(res.trailing_newline);

        // 2. In non-interactive mode, full output is retained
        let payload_clone2 = large_payload.clone();
        let transport2 = ScriptedTransport::responder(move |_input| payload_clone2.clone());
        let mut session2 = RemoteSession::ready_try_from_transport(Box::new(transport2), "user@host:22")
            .unwrap()
            .with_nonce("testnc");
        let res2 = session2.execute("cat bigfile").await.unwrap();
        assert_eq!(res2.status, 0);
        assert!(
            res2.output.len() > 10_000,
            "Non-interactive execution should capture complete output, got length {}",
            res2.output.len()
        );
        assert!(res2.output.ends_with("trailing-tail-line\n"));
        assert!(res2.trailing_newline);
    }

    #[tokio::test]
    async fn test_session_execute_chunked_osc_sequences() {
        let full_payload =
            b"output part 1\n\x1b]1337;CurrentDir=testchunk;/new/dir\x07\x1b]1337;IntelliShellDone=testchunk;0\x07"
                .to_vec();
        // Return 7 bytes at a time, forcing OSC sequences to be chunked across multiple read_output calls
        let transport = ScriptedTransport::responder(move |_input| full_payload.clone()).with_chunk_size(7);

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testchunk");

        let res = session.execute("chunked_cmd").await.unwrap();
        assert_eq!(res.status, 0);
        assert_eq!(res.output, "output part 1\n");
        assert_eq!(session.context().cwd(), "/new/dir");
    }

    #[tokio::test]
    async fn test_trailing_newline_detection() {
        // 1. Output ending with newline: trailing_newline = true
        let transport =
            ScriptedTransport::responder(|_input| b"hello\n\x1b]1337;IntelliShellDone=testnl;0\x07".to_vec());
        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testnl");
        let res = session.execute("echo hello").await.unwrap();
        assert!(res.trailing_newline);
        assert_eq!(res.output, "hello\n");

        // 2. Output lacking newline: trailing_newline = false
        let transport_nonl =
            ScriptedTransport::responder(|_input| b"no-newline\x1b]1337;IntelliShellDone=testnonl;0\x07".to_vec());
        let mut session_nonl = RemoteSession::ready_try_from_transport(Box::new(transport_nonl), "user@host:22")
            .unwrap()
            .with_nonce("testnonl");
        let res_nonl = session_nonl.execute("printf no-newline").await.unwrap();
        assert!(!res_nonl.trailing_newline);
        assert_eq!(res_nonl.output, "no-newline");

        // 3. Empty output: trailing_newline = true
        let transport_empty =
            ScriptedTransport::responder(|_input| b"\x1b]1337;IntelliShellDone=testempty;0\x07".to_vec());
        let mut session_empty = RemoteSession::ready_try_from_transport(Box::new(transport_empty), "user@host:22")
            .unwrap()
            .with_nonce("testempty");
        let res_empty = session_empty.execute("true").await.unwrap();
        assert!(res_empty.trailing_newline);
        assert_eq!(res_empty.output, "");

        // 4. Output ending with newline followed by OSC 0 title, Fish native un-nonced OSC 133, and ANSI SGR reset
        let transport_osc = ScriptedTransport::responder(|_input| {
            b"\x1b]133;C\x07hello\n\x1b[0m\x1b]0;user@host: ~\x07\x1b]133;D;0\x07\x1b]133;A\x07\x1b]1337;IntelliShellDone=testosc;0\x07".to_vec()
        });
        let mut session_osc = RemoteSession::ready_try_from_transport(Box::new(transport_osc), "user@host:22")
            .unwrap()
            .with_nonce("testosc");
        let res_osc = session_osc.execute("echo hello").await.unwrap();
        assert!(res_osc.trailing_newline);
        assert_eq!(res_osc.output, "hello\n\x1b[0m");

        // 5. Interactive mode with trailing OSC title after newline -> trailing_newline = true
        let transport_interactive = ScriptedTransport::responder(|_input| {
            b"hello\n\x1b]0;user@host: ~\x07\x1b]1337;IntelliShellDone=testint;0\x07".to_vec()
        });
        let mut session_interactive =
            RemoteSession::ready_try_from_transport(Box::new(transport_interactive), "user@host:22")
                .unwrap()
                .with_nonce("testint")
                .with_terminal(Box::new(ScriptedTerminal::new(vec![])));
        let res_interactive = session_interactive.execute("echo hello").await.unwrap();
        assert!(res_interactive.trailing_newline);
        assert_eq!(res_interactive.output, "");
    }

    #[test]
    fn test_accumulator_ignores_trailing_control_bytes_for_trailing_newline() {
        for payload in [
            b"hello\n\x1b[m\x0f".as_slice(),
            b"hello\n\x1b(B\x0f".as_slice(),
            b"hello\n\x07".as_slice(),
            b"hello\n\x00".as_slice(),
            b"hello\n\x7f".as_slice(),
        ] {
            let mut acc = ExecutionAccumulator::default();
            acc.record_output(payload, false);
            let res = acc.into_result(false);
            assert!(res.trailing_newline, "expected trailing_newline=true for {payload:?}");
        }

        let mut acc = ExecutionAccumulator::default();
        acc.record_output(b"hello\x0f", false);
        let res = acc.into_result(false);
        assert!(!res.trailing_newline);
    }

    #[tokio::test]
    async fn test_session_resize_forwarding() {
        let mock_transport = ScriptedTransport::canned(Vec::new());
        let last_resize = mock_transport.last_resize.clone();

        let mut context = RemoteContext::mock("user@host:22");
        context.set_cwd("/".to_string());

        let mut session = RemoteSession::ready_from_transport(Box::new(mock_transport), context);
        session.resize(132, 43).unwrap();

        assert_eq!(*last_resize.lock().unwrap(), Some((132, 43)));
    }

    #[tokio::test]
    async fn test_session_is_alive_and_terminate() {
        let mock_transport = ScriptedTransport::canned(Vec::new());
        mock_transport.set_exit_status(None);

        let mut session = RemoteSession::ready_try_from_transport(Box::new(mock_transport), "user@host:22").unwrap();
        assert!(session.is_alive());

        // Now test termination
        session.terminate();
    }

    #[tokio::test]
    async fn test_session_is_alive_detects_exit_status() {
        let mock_transport = ScriptedTransport::canned(Vec::new());
        mock_transport.set_exit_status(TransportExitStatus::new(1));

        let mut session = RemoteSession::ready_try_from_transport(Box::new(mock_transport), "user@host:22").unwrap();
        assert!(!session.is_alive());
    }

    #[tokio::test]
    async fn test_terminal_dimensions_synced_at_command_launch() {
        let transport =
            ScriptedTransport::responder(|_input| b"\x1b]1337;IntelliShellDone=testdim;0\x07\x1b]133;D;0\x07".to_vec());
        let last_resize = transport.last_resize.clone();

        let terminal = ScriptedTerminal::new(vec![]).with_size(120, 40);
        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testdim")
            .with_terminal(Box::new(terminal));

        let res = session.execute("echo dim").await.unwrap();
        assert_eq!(res.status, 0);

        let recorded = *last_resize.lock().unwrap();
        assert_eq!(recorded, Some((120, 40)));
    }

    #[tokio::test]
    async fn test_session_execute_child_exit_detects_disconnect() {
        let transport = ScriptedTransport::responder(|_input| b"partial output before process was killed\n".to_vec());
        let shared_exit = transport.exit_status.clone();
        let notify = transport.notify.clone();
        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testexit");

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Ok(mut lock) = shared_exit.lock() {
                *lock = Some(TransportExitStatus::new(137));
            }
            notify.notify_waiters();
        });

        let res = session.execute("cat bigfile").await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote session disconnected"),
                    "Expected disconnect error, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed disconnect, got: {other:?}"),
        }
        assert!(!session.is_alive());
    }

    #[tokio::test]
    async fn test_session_execute_eof_without_exit_status_marks_session_dead() {
        let transport = ScriptedTransport::canned(b"partial output before eof\n".to_vec());
        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testeof");

        let res = session.execute("exit 0").await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote session disconnected"),
                    "Expected disconnect error, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed disconnect, got: {other:?}"),
        }
        assert!(!session.is_alive());
    }

    #[tokio::test]
    async fn test_session_execute_clears_stale_telemetry() {
        let mut cycle = 0;
        let transport = ScriptedTransport::responder(move |_input| {
            cycle += 1;
            if cycle == 1 {
                b"\x1b]1337;Ext;testtelem;git_branch=main\x07\x1b]1337;IntelliShellDone=testtelem;0\x07".to_vec()
            } else {
                b"\x1b]1337;IntelliShellDone=testtelem;0\x07".to_vec()
            }
        });

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testtelem");

        let res1 = session.execute("cd /repo").await.unwrap();
        assert_eq!(res1.status, 0);
        assert_eq!(session.telemetry().get("git_branch"), Some(&"main".to_string()));

        let res2 = session.execute("cd /tmp").await.unwrap();
        assert_eq!(res2.status, 0);
        assert!(
            session.telemetry().is_empty(),
            "Stale telemetry must be cleared between commands"
        );
    }

    #[tokio::test]
    async fn test_session_setup_populates_initial_telemetry_and_cwd() {
        let canned = [
            "\x1b]1337;CurrentDir=testsetup;/var/www\x07",
            "\x1b]1337;Ext;testsetup;git_branch=feat/repl\x07",
            "\x1b]1337;IntelliShellDone=testsetup;0\x07",
        ]
        .concat();
        let mock_transport = ScriptedTransport::canned(canned.into_bytes());
        let mut session =
            RemoteSession::ready_from_transport(Box::new(mock_transport), RemoteContext::mock("user@host:22"))
                .with_nonce("testsetup");

        let config = Config::default();
        session.setup(&config).await.unwrap();

        assert_eq!(session.context().cwd(), "/var/www");
        assert_eq!(session.telemetry().get("git_branch"), Some(&"feat/repl".to_string()));
    }

    #[tokio::test]
    async fn test_session_execute_cancellation_token() {
        let transport = ScriptedTransport::responder(|_input| Vec::new());
        let last_interrupted = transport.last_interrupted.clone();
        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testcancel");

        let cancel_token = CancellationToken::new();
        let token_clone = cancel_token.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token_clone.cancel();
        });

        let res = session
            .execute_with("sleep 100", ExecOptions::default().with_cancellation(cancel_token))
            .await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote command cancelled"),
                    "Expected cancelled msg, got {msg}"
                );
            }
            other => panic!("Expected cancelled error, got {other:?}"),
        }
        assert!(
            last_interrupted.load(std::sync::atomic::Ordering::SeqCst),
            "send_interrupt should be called on cancellation"
        );
    }

    #[tokio::test]
    async fn test_session_drain_after_interrupt_prevents_stale_completion_marker() {
        let mut step = 0;
        let transport = ScriptedTransport::responder(move |input| {
            let s = String::from_utf8_lossy(input);
            if s.contains("sleep 100") {
                step = 1;
                Vec::new()
            } else if input == [0x03] && step == 1 {
                step = 2;
                b"^C\n\x1b]1337;CurrentDir=testint;/interrupted/dir\x07\x1b]1337;IntelliShellDone=testint;130\x07"
                    .to_vec()
            } else if s.contains("echo after") {
                b"fresh output\n\x1b]1337;CurrentDir=testint;/fresh/dir\x07\x1b]1337;IntelliShellDone=testint;0\x07"
                    .to_vec()
            } else {
                Vec::new()
            }
        });

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testint");

        let cancel_token = CancellationToken::new();
        let token_clone = cancel_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token_clone.cancel();
        });

        let cancel_res = session
            .execute_with("sleep 100", ExecOptions::default().with_cancellation(cancel_token))
            .await;
        assert!(cancel_res.is_err());

        let res = session.execute("echo after").await.unwrap();
        assert_eq!(res.status, 0);
        assert_eq!(res.output, "fresh output\n");
        assert_eq!(session.context().cwd(), "/fresh/dir");
    }

    #[tokio::test]
    async fn test_session_execute_forwards_keystrokes_from_local_terminal() {
        use std::sync::{Arc, Mutex};

        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let written = Arc::new(Mutex::new(Vec::new()));
        let written_clone = written.clone();
        let mut step = 0;
        let transport = ScriptedTransport::responder(move |input| {
            if let Ok(mut lock) = written_clone.lock() {
                lock.extend_from_slice(input);
            }
            let s = String::from_utf8_lossy(input);
            if s.contains("interactive_prog") {
                step = 1;
                Vec::new()
            } else if input.contains(&b'x') && step == 1 {
                step = 2;
                Vec::new()
            } else if input.contains(&b'\r') && step == 2 {
                b"\x1b]1337;IntelliShellDone=testkeys;0\x07".to_vec()
            } else {
                Vec::new()
            }
        });

        let key_x = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let key_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let terminal = ScriptedTerminal::new(vec![key_x, key_enter]);

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testkeys")
            .with_terminal(Box::new(terminal));

        let res = session.execute("interactive_prog").await.unwrap();
        assert_eq!(res.status, 0);

        let captured_written = written.lock().unwrap().clone();
        assert!(
            captured_written.contains(&b'x'),
            "Expected 'x' to be forwarded to transport, got: {captured_written:?}"
        );
        assert!(
            captured_written.contains(&b'\r'),
            "Expected carriage return to be forwarded to transport, got: {captured_written:?}"
        );
    }

    #[tokio::test]
    async fn test_session_execute_cpr_query_and_malformed_sequences() {
        let transport = ScriptedTransport::responder(|input| {
            let s = String::from_utf8_lossy(input);
            if s.contains("query_cpr") {
                b"header\n\x1b[6n\x1b[999;\x1b[;Rdata line\n\x1b]1337;IntelliShellDone=testcpr;0\x07".to_vec()
            } else {
                Vec::new()
            }
        });
        let written = transport.input_written.clone();

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testcpr");

        let res = session.execute("query_cpr").await.unwrap();
        assert_eq!(res.status, 0);
        assert!(res.output.contains("header\n"));
        assert!(res.output.contains("data line\n"));

        let input_bytes = written.lock().unwrap().clone();
        assert!(
            input_bytes
                .windows(crate::remote::protocol::CPR_RESPONSE.len())
                .any(|w| w == crate::remote::protocol::CPR_RESPONSE),
            "Expected CPR response in written input: {input_bytes:?}"
        );
    }

    #[tokio::test]
    async fn test_session_execute_interrupted_prompt_markers() {
        let transport = ScriptedTransport::responder(|_input| {
            let mut payload = Vec::new();
            payload.extend_from_slice(b"beginning\n\x1b]133;broken_not_an_osc\n");
            payload.extend_from_slice(b"middle\n");
            payload.extend_from_slice(b"\x1b]1337;CurrentDir=testinterrupted;/recovered/path\x07");
            payload.extend_from_slice(b"\x1b]1337;IntelliShellDone=testinterrupted;42\x07");
            payload
        });

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testinterrupted");

        let res = session.execute("test_cmd").await.unwrap();
        assert_eq!(res.status, 42);
        assert!(res.output.contains("beginning\n"));
        assert!(res.output.contains("middle\n"));
        assert_eq!(session.context().cwd(), "/recovered/path");
    }

    #[tokio::test]
    async fn test_session_execute_sudden_transport_eof() {
        let transport = ScriptedTransport::responder(|_input| b"partial crash dump before death\n".to_vec());
        let shared_exit = transport.exit_status.clone();
        let notify = transport.notify.clone();

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testeof");

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if let Ok(mut lock) = shared_exit.lock() {
                *lock = Some(TransportExitStatus::new(255));
            }
            notify.notify_waiters();
        });

        let res = session.execute("run_and_die").await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote session disconnected"),
                    "Expected disconnect message, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_session_execute_exit_code_and_cwd_variants() {
        let transport = ScriptedTransport::responder(|input| {
            let s = String::from_utf8_lossy(input);
            if s.contains("cmd_133") {
                b"output_133\n\x1b]1337;CurrentDir=testvar;/var/unicode_\xe6\xb5\x8b\xe8\xaf\x95\x07\x1b]133;D;testvar;127\x07".to_vec()
            } else if s.contains("cmd_done") {
                b"output_done\n\x1b]1337;CurrentDir=testvar;/opt/bin\x07\x1b]1337;IntelliShellDone=testvar;255\x07"
                    .to_vec()
            } else {
                Vec::new()
            }
        });

        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("testvar");

        let res1 = session.execute("cmd_133").await.unwrap();
        assert_eq!(res1.status, 127);
        assert!(res1.output.contains("output_133"));
        assert_eq!(session.context().cwd(), "/var/unicode_测试");

        let res2 = session.execute("cmd_done").await.unwrap();
        assert_eq!(res2.status, 255);
        assert!(res2.output.contains("output_done"));
        assert_eq!(session.context().cwd(), "/opt/bin");
    }

    #[tokio::test]
    async fn test_session_suppresses_redundant_resizes() {
        let transport = ScriptedTransport::responder(|input| {
            let s = String::from_utf8_lossy(input);
            if s.contains("cmd1") || s.contains("cmd2") {
                b"ok\n\x1b]1337;IntelliShellDone=n1;0\x07".to_vec()
            } else {
                Vec::new()
            }
        });
        let resize_count = transport.resize_count.clone();
        let last_resize = transport.last_resize.clone();

        let terminal = crate::remote::testing::ScriptedTerminal::new(Vec::new()).with_size(120, 40);
        let mut session = RemoteSession::ready_try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_nonce("n1")
            .with_terminal(Box::new(terminal));

        session.execute("cmd1").await.unwrap();
        session.execute("cmd2").await.unwrap();

        assert_eq!(resize_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(*last_resize.lock().unwrap(), Some((120, 40)));
    }

    #[tokio::test]
    async fn test_interactive_unexpected_disconnect_writes_buffered_output_to_terminal() {
        use std::sync::{Arc, Mutex};

        // 1. End-to-end execute: output plus incomplete OSC sequence buffered in decoder must be flushed to the
        //    interactive terminal when the child exits unexpectedly.
        let transport = ScriptedTransport::responder(|_input| b"final message before exit\n\x1b]0;title".to_vec());
        let shared_exit = transport.exit_status.clone();
        let notify = transport.notify.clone();

        let capture = Arc::new(Mutex::new(Vec::new()));
        let terminal = ScriptedTerminal::new(Vec::new()).with_capture(capture.clone());

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"))
            .with_nonce("testdrain")
            .with_timeouts(super::super::SessionTimeouts::fast_for_tests())
            .with_terminal(Box::new(terminal));

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Ok(mut lock) = shared_exit.lock() {
                *lock = Some(TransportExitStatus::new(137));
            }
            notify.notify_waiters();
        });

        let res = session.execute("crash_cmd").await;
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Remote session disconnected"),
                    "Expected disconnect error, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed disconnect, got: {other:?}"),
        }
        assert_eq!(
            *capture.lock().unwrap(),
            b"final message before exit\n\x1b]0;title",
            "Interactive terminal should receive both pre-disconnect output and flushed decoder bytes"
        );

        // 2. Direct drain_on_unexpected_disconnect: unread transport bytes and buffered decoder bytes are both written
        //    to the interactive terminal.
        let transport2 = ScriptedTransport::canned(b"buffered tail output\n".to_vec());
        let capture2 = Arc::new(Mutex::new(Vec::new()));
        let terminal2 = ScriptedTerminal::new(Vec::new()).with_capture(capture2.clone());
        let mut session2 =
            RemoteSession::ready_from_transport(Box::new(transport2), RemoteContext::mock("user@host:22"))
                .with_nonce("testdrain2")
                .with_timeouts(super::super::SessionTimeouts::fast_for_tests())
                .with_terminal(Box::new(terminal2));

        let mut decoder = Osc133Decoder::with_nonce("testdrain2");
        session2.drain_on_unexpected_disconnect(&mut decoder, true).await;
        assert_eq!(
            *capture2.lock().unwrap(),
            b"buffered tail output\n",
            "Interactive terminal should receive unread transport bytes drained on disconnect"
        );
    }

    #[tokio::test]
    async fn test_fish_session_suppresses_command_echo_and_post_done_padding() {
        let transport = ScriptedTransport::responder(|input| {
            let input_str = String::from_utf8_lossy(input);
            if input_str.contains("echo \"hey\"") {
                return b"\recho \recho \"hey\"\recho \"hey\"\r\n\x1b[?2004l\x1b]133;C;testnc\x07hey\r\n\x1b]1337;IntelliShellDone=testnc;0\x07\xe2\x8f\x8e   \r\xe2\x8f\x8e \r\x1b[?2004h".to_vec();
            }
            Vec::new()
        });

        let mut context = RemoteContext::mock("testuser@testhost:22");
        context.set_remote_shell(Some(RemoteShell::Fish));

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnc");
        let res = session.execute("echo \"hey\"").await.unwrap();

        assert_eq!(res.status, 0);
        assert_eq!(res.output, "hey\r\n");
        assert!(res.trailing_newline);
    }

    #[tokio::test]
    async fn test_fish_session_flushes_syntax_error_when_133_c_is_absent() {
        let transport = ScriptedTransport::responder(|input| {
            let input_str = String::from_utf8_lossy(input);
            if input_str.contains("echo )") {
                return b"\recho )\r\nfish: Unexpected ')'\r\n\x1b]1337;IntelliShellDone=testnc;127\x07".to_vec();
            }
            Vec::new()
        });

        let mut context = RemoteContext::mock("testuser@testhost:22");
        context.set_remote_shell(Some(RemoteShell::Fish));

        let mut session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnc");
        let res = session.execute("echo )").await.unwrap();

        assert_eq!(res.status, 127);
        assert!(res.output.contains("fish: Unexpected ')'"), "got: {:?}", res.output);
        assert!(res.trailing_newline);
    }
}
