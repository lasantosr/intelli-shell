use std::time::Duration;

use tracing::instrument;

use super::{
    super::{
        protocol::{
            DSR_QUERY, HandshakeParser, HandshakeResult, INIT_SENTINEL_END, INIT_SENTINEL_START, Osc133Decoder,
            TerminalEvent,
        },
        shell::RemoteShell,
    },
    Connecting, Ready, RemoteSession,
};
use crate::errors::{AppError, UserFacingError};

const MAX_HANDSHAKE_TRANSCRIPT_BYTES: usize = 64 * 1024;
const MAX_HANDSHAKE_LINE_BYTES: usize = 64 * 1024;

/// Contextual information provided to format actionable remote connection failure errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeErrorInfo<'a> {
    pub exit_status: Option<crate::remote::transport::TransportExitStatus>,
    pub connection_established: bool,
    pub destination: &'a str,
    pub filtered_transcript: Option<&'a str>,
    pub reason: &'a str,
}

/// Formats a clear, user-facing error explaining why remote connection or handshake failed.
pub fn format_handshake_error(info: HandshakeErrorInfo<'_>) -> AppError {
    if let Some(status) = info.exit_status {
        if let Some(err_text) = info.filtered_transcript {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                "Failed to connect to remote destination '{}' (exit status {}):\n{err_text}",
                info.destination, status.exit_code
            )))
        } else {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                "Failed to connect to remote destination '{}': process exited with status {}",
                info.destination, status.exit_code
            )))
        }
    } else if !info.connection_established && !info.destination.is_empty() {
        let details = if let Some(err_text) = info.filtered_transcript {
            format!(":\n{err_text}")
        } else if !info.reason.is_empty() && info.reason != "handshake timed out" {
            format!(":\n{}", info.reason)
        } else {
            ": connection timed out or failed before session initialization.".to_string()
        };
        AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
            "Failed to connect to remote destination '{}'{details}",
            info.destination
        )))
    } else {
        AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
            "Connected to '{}', but the remote shell did not respond to initialization commands ({}). Remote sessions \
             require a supported shell (such as bash, zsh, fish, pwsh, powershell, or a POSIX-compatible sh).",
            info.destination, info.reason
        )))
    }
}

pub(super) struct HandshakeProbeState<'a> {
    pub(super) parser: HandshakeParser,
    pub(super) line_bytes: Vec<u8>,
    pub(super) transcript_bytes: Vec<u8>,
    pub(super) sent_init: bool,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) setup_cmd: &'a str,
    pub(super) init_cmd: &'a str,
}

impl RemoteSession<Connecting> {
    async fn check_premature_exit(
        &mut self,
        auth_transcript: &mut Vec<u8>,
        preauth_buf: &mut [u8],
    ) -> Option<AppError> {
        let status = self.transport.try_wait()?;
        let disconnect_drain = self.timeouts.disconnect_drain;
        Self::drain_transport_bounded(&mut self.transport, auth_transcript, preauth_buf, disconnect_drain).await;
        let transcript_str = String::from_utf8_lossy(auth_transcript).to_string();
        Some(
            self.build_handshake_error(&format!("Remote transport exited with {status}"), &transcript_str)
                .await,
        )
    }

    /// Performs initial environment probe and metadata handshake on the remote host, transitioning to `Ready`
    #[instrument(skip_all)]
    pub async fn handshake(mut self) -> crate::errors::Result<RemoteSession<Ready>> {
        self.await_preauth_readiness().await?;

        let allow_shell_refinement = self
            .context
            .remote_shell()
            .is_none_or(|s| matches!(s, RemoteShell::Unknown(_)));
        let (cols, rows) = self.terminal.size().unwrap_or((80, 24));
        let parsed = self.run_handshake_probe(cols, rows).await?;
        self.apply_handshake_metadata(parsed, allow_shell_refinement)?;

        let mut ready: RemoteSession<Ready> = self.transition();

        if let Some((cur_cols, cur_rows)) = ready.terminal.size() {
            let _ = ready.resize(cur_cols, cur_rows);
        }

        Ok(ready)
    }

    async fn handle_preauth_output(
        &mut self,
        res: crate::errors::Result<usize>,
        auth_transcript: &mut Vec<u8>,
        chunk: &[u8],
    ) -> crate::errors::Result<bool> {
        match res {
            Ok(0) => {
                let transcript_str = String::from_utf8_lossy(auth_transcript).to_string();
                Err(self
                    .build_handshake_error("Connection closed before authentication completed", &transcript_str)
                    .await)
            }
            Ok(n) => {
                let bytes = &chunk[..n];
                push_bounded_tail(auth_transcript, bytes, MAX_HANDSHAKE_TRANSCRIPT_BYTES);
                let window_start = auth_transcript
                    .len()
                    .saturating_sub(n + DSR_QUERY.len().saturating_sub(1));
                if auth_transcript[window_start..]
                    .windows(DSR_QUERY.len())
                    .any(|w| w == DSR_QUERY)
                {
                    let _ = self.send_cpr_response().await;
                }
                if !self.transport.poll_auth_ready().await {
                    self.terminal.write_output(bytes).await;
                    if !self.terminal.is_interactive()
                        && let Some(reason) = self.transport.interactive_confirmation_required(auth_transcript)
                    {
                        let _ = self.transport.send_interrupt().await;
                        let transcript_str = String::from_utf8_lossy(auth_transcript).to_string();
                        return Err(self.build_handshake_error(reason, &transcript_str).await);
                    }
                }
                Ok(self.transport.poll_auth_ready().await)
            }
            Err(err) => Err(err),
        }
    }

    async fn handle_preauth_event(
        &mut self,
        event_opt: Option<crossterm::event::Event>,
    ) -> crate::errors::Result<bool> {
        if let Some(event) = event_opt
            && self.handle_local_terminal_event(event, true).await?
        {
            let _ = self.transport.send_interrupt().await;
            return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                "Authentication cancelled by user".to_string(),
            )));
        }
        Ok(false)
    }

    async fn check_preauth_liveness(
        &mut self,
        auth_transcript: &mut Vec<u8>,
        preauth_buf: &mut [u8],
    ) -> crate::errors::Result<bool> {
        if self.transport.poll_auth_ready().await {
            return Ok(true);
        }
        if let Some(err) = self.check_premature_exit(auth_transcript, preauth_buf).await {
            return Err(err);
        }
        Ok(false)
    }

    pub(crate) async fn await_preauth_readiness(&mut self) -> crate::errors::Result<()> {
        if self.transport.poll_auth_ready().await {
            return Ok(());
        }

        let is_terminal = self.terminal.is_interactive();
        let mut raw_guard = self.terminal.enter_raw()?;
        let mut check_interval = tokio::time::interval(Duration::from_millis(25));
        check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut preauth_buf = [0u8; 1024];
        let mut auth_transcript = Vec::new();

        let preauth_timeout = if is_terminal {
            self.timeouts.preauth_interactive
        } else {
            self.timeouts.preauth_non_interactive
        };
        let preauth_res = tokio::time::timeout(preauth_timeout, async {
            loop {
                if self
                    .check_preauth_liveness(&mut auth_transcript, &mut preauth_buf)
                    .await?
                {
                    break Ok(());
                }

                let ready = tokio::select! {
                    res = self.transport.read_output(&mut preauth_buf) => {
                        self.handle_preauth_output(res, &mut auth_transcript, &preauth_buf).await?
                    }
                    event_opt = self.terminal.next_event() => {
                        self.handle_preauth_event(event_opt).await?
                    }
                    _ = check_interval.tick() => {
                        self.check_preauth_liveness(&mut auth_transcript, &mut preauth_buf).await?
                    }
                };

                if ready {
                    break Ok(());
                }
            }
        })
        .await;

        raw_guard.disable();

        match preauth_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                let transcript_str = String::from_utf8_lossy(&auth_transcript).to_string();
                Err(self
                    .build_handshake_error("Authentication timed out", &transcript_str)
                    .await)
            }
        }
    }

    async fn send_or_handshake_err(&mut self, bytes: &[u8], what: &str) -> crate::errors::Result<()> {
        if let Err(err) = self.transport.send(bytes).await {
            let reason = format!("Failed to send {what}: {err:?}");
            return Err(self.build_handshake_error(&reason, "").await);
        }
        Ok(())
    }

    async fn send_handshake_commands(
        &mut self,
        precheck_cmd: Option<&str>,
        setup_cmd: &str,
        init_cmd: &str,
    ) -> crate::errors::Result<bool> {
        if let Some(precheck) = precheck_cmd {
            self.send_or_handshake_err(precheck.as_bytes(), "precheck probe")
                .await?;
            Ok(false)
        } else {
            self.send_or_handshake_err(setup_cmd.as_bytes(), "setup command")
                .await?;
            self.send_or_handshake_err(init_cmd.as_bytes(), "init command").await?;
            Ok(true)
        }
    }

    async fn process_handshake_chunk(
        &mut self,
        chunk: &[u8],
        state: &mut HandshakeProbeState<'_>,
    ) -> crate::errors::Result<bool> {
        push_bounded_tail(&mut state.transcript_bytes, chunk, MAX_HANDSHAKE_TRANSCRIPT_BYTES);
        for &b in chunk {
            if b == b'\n' {
                let line_str = String::from_utf8_lossy(&state.line_bytes);
                let is_end = state.parser.feed_line(&line_str);
                state.line_bytes.clear();
                if !state.sent_init && state.parser.is_probe_verified() {
                    let (setup, init) = if self
                        .context
                        .remote_shell()
                        .is_none_or(|s| matches!(s, RemoteShell::Unknown(_)))
                        && let Some(detected) = state.parser.detected_shell()
                    {
                        self.context.set_remote_shell(Some(detected.clone()));
                        (
                            detected.handshake_setup_command(state.cols, state.rows),
                            detected.handshake_init_command(INIT_SENTINEL_START, INIT_SENTINEL_END),
                        )
                    } else {
                        (state.setup_cmd.to_string(), state.init_cmd.to_string())
                    };
                    self.transport.send(setup.as_bytes()).await?;
                    self.transport.send(init.as_bytes()).await?;
                    state.sent_init = true;
                }
                if is_end {
                    return Ok(true);
                }
            } else if b != b'\r' && state.line_bytes.len() < MAX_HANDSHAKE_LINE_BYTES {
                state.line_bytes.push(b);
            }
        }
        Ok(false)
    }

    async fn run_handshake_probe(&mut self, cols: u16, rows: u16) -> crate::errors::Result<HandshakeResult> {
        let shell = self.remote_shell();
        let parser = HandshakeParser::for_shell(&shell);

        let setup_cmd = shell.handshake_setup_command(cols, rows);
        let init_cmd = shell.handshake_init_command(INIT_SENTINEL_START, INIT_SENTINEL_END);

        let sent_init = self
            .send_handshake_commands(shell.precheck_command().as_deref(), &setup_cmd, &init_cmd)
            .await?;

        let mut probe_state = HandshakeProbeState {
            parser,
            line_bytes: Vec::new(),
            transcript_bytes: Vec::new(),
            sent_init,
            cols,
            rows,
            setup_cmd: &setup_cmd,
            init_cmd: &init_cmd,
        };

        let mut handshake_decoder = Osc133Decoder::new();
        let mut read_buf = [0u8; 1024];

        let handshake_timeout = self.timeouts.handshake;
        let handshake_res = tokio::time::timeout(handshake_timeout, async {
            loop {
                let n = self.transport.read_output(&mut read_buf).await?;
                if n == 0 {
                    return Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(
                        "Connection closed prematurely during handshake (unexpected EOF)".to_string(),
                    )));
                }
                let events = handshake_decoder.feed(&read_buf[..n]);
                let mut is_finished = false;
                for event in events {
                    match event {
                        TerminalEvent::QueryCursorPosition => {
                            self.send_cpr_response().await?;
                        }
                        TerminalEvent::Output(chunk) => {
                            if self.process_handshake_chunk(&chunk, &mut probe_state).await? {
                                is_finished = true;
                            }
                        }
                        TerminalEvent::PromptBoundary(_) => {}
                    }
                }
                if is_finished {
                    for event in handshake_decoder.flush() {
                        if matches!(event, TerminalEvent::QueryCursorPosition) {
                            self.send_cpr_response().await?;
                        }
                    }
                    return Ok::<(), AppError>(());
                }
            }
        })
        .await;

        let transcript_str = String::from_utf8_lossy(&probe_state.transcript_bytes).to_string();

        match handshake_res {
            Ok(Ok(())) => {}
            Ok(Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(reason)))) => {
                return Err(self.build_handshake_error(&reason, &transcript_str).await);
            }
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(self.build_handshake_error("handshake timed out", &transcript_str).await);
            }
        }

        match probe_state.parser.finish() {
            Ok(p) => Ok(p),
            Err(reason) => Err(self.build_handshake_error(reason, &transcript_str).await),
        }
    }

    fn apply_handshake_metadata(
        &mut self,
        parsed: HandshakeResult,
        allow_shell_refinement: bool,
    ) -> crate::errors::Result<()> {
        if allow_shell_refinement && let Some(ref sh) = parsed.shell {
            let parsed_shell = RemoteShell::parse(sh).map_err(AppError::UserFacing)?;
            self.context.set_remote_shell(Some(parsed_shell));
        }

        self.context.set_prompt_user(parsed.user);
        self.context.set_prompt_host(parsed.host);
        self.context.set_cwd(parsed.cwd);
        self.context.set_home(parsed.home);
        Ok(())
    }

    fn filter_handshake_transcript(&self, transcript: &str) -> Option<String> {
        let filtered = transcript
            .lines()
            .map(|l| l.trim())
            .filter(|l| {
                !l.is_empty()
                    && !RemoteShell::is_handshake_echo(l)
                    && !l.contains(INIT_SENTINEL_START)
                    && !l.contains(INIT_SENTINEL_END)
                    && !self.transport.is_diagnostic_noise(l)
            })
            .collect::<Vec<_>>()
            .join("\n");
        if filtered.is_empty() { None } else { Some(filtered) }
    }

    pub(crate) async fn build_handshake_error(&mut self, reason: &str, transcript: &str) -> AppError {
        let filtered = self.filter_handshake_transcript(transcript);
        format_handshake_error(HandshakeErrorInfo {
            exit_status: self.transport.try_wait(),
            connection_established: self.transport.is_connection_established().await,
            destination: self.context.destination(),
            filtered_transcript: filtered.as_deref(),
            reason,
        })
    }
}

fn push_bounded_tail(buf: &mut Vec<u8>, data: &[u8], max_bytes: usize) {
    if data.len() >= max_bytes {
        buf.clear();
        buf.extend_from_slice(&data[data.len() - max_bytes..]);
        return;
    }
    let overflow = (buf.len() + data.len()).saturating_sub(max_bytes);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend_from_slice(data);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        errors::{AppError, UserFacingError},
        model::TargetScope,
        remote::{
            NoopRemoteExecutor, RemoteContext, SessionTimeouts, SshConnectionSpec,
            shell::RemoteShell,
            testing::{HandshakeScript, ScriptedTransport},
            transport::{RemoteTransport, TransportExitStatus},
        },
    };

    #[test]
    fn test_format_handshake_error_branches() {
        // Branch 1a: Child exit status with filtered stderr
        let info_1a = HandshakeErrorInfo {
            exit_status: Some(TransportExitStatus::new(255)),
            connection_established: false,
            destination: "user@remote.host",
            filtered_transcript: Some("Permission denied (publickey)."),
            reason: "process exited",
        };
        let err_1a = format_handshake_error(info_1a);
        match err_1a {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains("Failed to connect to remote destination 'user@remote.host' (exit status 255):"));
                assert!(msg.contains("Permission denied (publickey)."));
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }

        // Branch 1b: Child exit status without filtered stderr
        let info_1b = HandshakeErrorInfo {
            exit_status: Some(TransportExitStatus::new(1)),
            connection_established: false,
            destination: "user@remote.host",
            filtered_transcript: None,
            reason: "process exited",
        };
        let err_1b = format_handshake_error(info_1b);
        match err_1b {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains(
                    "Failed to connect to remote destination 'user@remote.host': process exited with status 1"
                ));
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }

        // Branch 2a: Connection not established, with filtered transcript
        let info_2a = HandshakeErrorInfo {
            exit_status: None,
            connection_established: false,
            destination: "bastion.corp",
            filtered_transcript: Some("ssh: connect to host bastion.corp port 22: Connection refused"),
            reason: "connection failed",
        };
        let err_2a = format_handshake_error(info_2a);
        match err_2a {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains(
                    "Failed to connect to remote destination 'bastion.corp':\nssh: connect to host bastion.corp port \
                     22: Connection refused"
                ));
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }

        // Branch 2b: Connection not established, without filtered transcript
        let info_2b = HandshakeErrorInfo {
            exit_status: None,
            connection_established: false,
            destination: "bastion.corp",
            filtered_transcript: None,
            reason: "handshake timed out",
        };
        let err_2b = format_handshake_error(info_2b);
        match err_2b {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains(
                    "Failed to connect to remote destination 'bastion.corp': connection timed out or failed before \
                     session initialization."
                ));
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }

        // Branch 3: Connected, but unsupported shell / probe rejection
        let info_3 = HandshakeErrorInfo {
            exit_status: None,
            connection_established: true,
            destination: "bastion.corp",
            filtered_transcript: None,
            reason: "probe rejected",
        };
        let err_3 = format_handshake_error(info_3);
        match err_3 {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(msg.contains(
                    "Connected to 'bastion.corp', but the remote shell did not respond to initialization commands \
                     (probe rejected)."
                ));
                assert!(msg.contains("Remote sessions require a supported shell"));
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_session_init_handshake_with_mock_transport() {
        let canned = HandshakeScript::posix("zsh")
            .user("testuser")
            .host("testhost")
            .cwd("/app/root")
            .build();
        let mock_transport = ScriptedTransport::canned(canned);

        let session = RemoteSession::try_from_transport(Box::new(mock_transport), "testuser@testhost:22").unwrap();
        let ready_session = session.handshake().await.unwrap();

        assert_eq!(ready_session.context().user(), Some("testuser"));
        assert_eq!(ready_session.context().host(), "testhost");
        assert_eq!(ready_session.context().cwd(), "/app/root");
        assert_eq!(ready_session.context().remote_shell(), Some(&RemoteShell::Zsh));
    }

    #[tokio::test]
    async fn test_session_handshake_poll_auth_ready() {
        let canned = HandshakeScript::posix("bash")
            .user("testuser")
            .host("testhost")
            .cwd("/app/root")
            .build();
        let mut mock_transport = ScriptedTransport::canned(canned);
        assert!(mock_transport.poll_auth_ready().await);

        let session = RemoteSession::try_from_transport(Box::new(mock_transport), "testuser@testhost:22").unwrap();
        let ready_session = session.handshake().await.unwrap();
        assert_eq!(ready_session.context().user(), Some("testuser"));
        assert_eq!(ready_session.context().host(), "testhost");
    }

    #[tokio::test]
    async fn test_await_preauth_readiness_fast_path() {
        let mut mock_transport = ScriptedTransport::canned(Vec::new());
        mock_transport.auth_ready = true;
        let mut session = RemoteSession::from_transport(Box::new(mock_transport), RemoteContext::mock("user@host:22"));

        let res = session.await_preauth_readiness().await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_windows_control_socket_diagnostics() {
        let mut mock_transport = ScriptedTransport::canned(Vec::new());
        mock_transport.auth_ready = true;
        let mut session = RemoteSession::from_transport(Box::new(mock_transport), RemoteContext::mock("user@host:22"));

        let err = session.build_handshake_error("probe rejected", "").await;
        match err {
            AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg)) => {
                assert!(
                    msg.contains(
                        "Connected to 'host', but the remote shell did not respond to initialization commands"
                    ),
                    "Expected shell rejection diagnostic, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_destination_host_preserved_after_handshake() {
        let canned = HandshakeScript::posix("bash")
            .user("testuser")
            .host("internal-ip-10-0-1-50")
            .cwd("/app")
            .build();
        let mock_transport = ScriptedTransport::canned(canned);

        // User connects to alias "prod-bastion"
        let context = RemoteContext::try_new("testuser@prod-bastion:22", Arc::new(NoopRemoteExecutor)).unwrap();
        let session = RemoteSession::from_transport(Box::new(mock_transport), context);
        let ready = session.handshake().await.unwrap();

        // Destination host and target scope MUST remain "prod-bastion"
        assert_eq!(ready.context().destination(), "prod-bastion");
        assert_eq!(
            ready.context().target_scope(),
            TargetScope::ssh("testuser@prod-bastion:22").unwrap()
        );

        // Prompt host should reflect remote discovered hostname
        assert_eq!(ready.context().host(), "internal-ip-10-0-1-50");
    }

    #[tokio::test]
    async fn test_session_handshake_timeout_on_unresponsive_transport() {
        let transport = ScriptedTransport::responder(|_input| Vec::new());
        let session = RemoteSession::try_from_transport(Box::new(transport), "user@host:22")
            .unwrap()
            .with_timeouts(SessionTimeouts::fast_for_tests());
        let res = session.handshake().await;

        assert!(res.is_err());
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("handshake timed out") || msg.contains("Connected to 'host'"),
                    "Expected handshake timeout message, got: {msg}"
                );
            }
            other => panic!("Expected RemoteSessionFailed timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_session_handshake_exit_status_formatting() {
        let transport = ScriptedTransport::canned(b"Permission denied (publickey).\n".to_vec());
        transport.set_exit_status(TransportExitStatus::new(255));

        let session = RemoteSession::try_from_transport(Box::new(transport), "deploy@k8s-node:2222")
            .unwrap()
            .with_timeouts(SessionTimeouts::fast_for_tests());
        let res = session.handshake().await;

        assert!(res.is_err());
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains("Failed to connect to remote destination 'k8s-node' (exit status 255):"),
                    "Expected exit status 255 header, got: {msg}"
                );
                assert!(
                    msg.contains("Permission denied (publickey)"),
                    "Expected permission denied details, got: {msg}"
                );
            }
            other => panic!("Expected UserFacing RemoteSessionFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_session_handshake_non_posix_shell_rejection() {
        // Simulate a shell that fails POSIX syntax probe (e.g. csh/tcsh syntax error)
        let canned = b"csh: Undefined variable: BASH_VERSION.\n".to_vec();
        let transport = ScriptedTransport::canned(canned);

        let session = RemoteSession::try_from_transport(Box::new(transport), "dev@legacy-bsd:22")
            .unwrap()
            .with_timeouts(SessionTimeouts::fast_for_tests());
        let res = session.handshake().await;

        assert!(res.is_err());
        match res {
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg))) => {
                assert!(
                    msg.contains(
                        "Connected to 'legacy-bsd', but the remote shell did not respond to initialization commands"
                    ) || msg.contains("Remote sessions require a supported shell"),
                    "Expected non-POSIX shell rejection message, got: {msg}"
                );
            }
            other => panic!("Expected UserFacing RemoteSessionFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_session_handshake_motd_and_prompt_filtering() {
        let canned = HandshakeScript::posix("bash")
            .with_prelude("Welcome to Ubuntu 24.04 LTS (GNU/Linux 6.8.0-generic x86_64)")
            .with_prelude(" * Documentation:  https://help.ubuntu.com")
            .with_prelude(" * Management:     https://landscape.canonical.com")
            .with_prelude("Last login: Mon Oct 26 09:00:00 2026 from 10.0.0.1")
            .with_prelude("user@prod-server:~$ ")
            .user("user")
            .host("prod-server")
            .cwd("/home/user")
            .build();
        let transport = ScriptedTransport::canned(canned);

        let session = RemoteSession::try_from_transport(Box::new(transport), "user@prod-server:22").unwrap();
        let ready = session.handshake().await.unwrap();

        assert_eq!(ready.context().user(), Some("user"));
        assert_eq!(ready.context().host(), "prod-server");
        assert_eq!(ready.context().cwd(), "/home/user");
        assert_eq!(ready.context().remote_shell(), Some(&RemoteShell::Bash));
    }

    #[test]
    fn test_ssh_connection_spec_normalize_destination_and_ports() {
        use std::path::PathBuf;

        // user@host:port syntax
        let raw = SshConnectionSpec {
            destination: "admin@example.com:2222".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let (dest, spec) = raw.normalize().unwrap();
        assert_eq!(spec.destination, "admin@example.com");
        assert_eq!(spec.port, Some(2222));
        assert_eq!(dest.user(), Some("admin"));
        assert_eq!(dest.host(), "example.com");
        assert_eq!(dest.port(), Some(2222));
        // Idempotent when normalized again
        assert_eq!(spec.normalize().unwrap(), (dest, spec));

        // host-only syntax (no user, no port — relies on ssh config / OpenSSH defaults)
        let raw_host_only = SshConnectionSpec {
            destination: "example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let (dest_host_only, spec_host_only) = raw_host_only.normalize().unwrap();
        assert_eq!(spec_host_only.destination, "example.com");
        assert_eq!(spec_host_only.port, None);
        assert_eq!(dest_host_only.user(), None);
        assert_eq!(dest_host_only.host(), "example.com");
        assert_eq!(dest_host_only.port(), None);
        assert_eq!(spec_host_only.normalize().unwrap(), (dest_host_only, spec_host_only));

        // bracketed IPv6 with explicit port in destination
        let raw_ipv6 = SshConnectionSpec {
            destination: "user@[2001:db8::1]:8022".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let (dest_ipv6, spec_ipv6) = raw_ipv6.normalize().unwrap();
        assert_eq!(spec_ipv6.destination, "user@2001:db8::1");
        assert_eq!(spec_ipv6.port, Some(8022));
        assert_eq!(dest_ipv6.user(), Some("user"));
        assert_eq!(dest_ipv6.host(), "[2001:db8::1]");
        assert_eq!(dest_ipv6.port(), Some(8022));
        // Idempotent when normalized again
        let (dest_ipv6_again, spec_ipv6_again) = spec_ipv6.normalize().unwrap();
        assert_eq!((dest_ipv6_again.clone(), spec_ipv6_again), (dest_ipv6, spec_ipv6));
        assert_eq!(dest_ipv6_again.host(), "[2001:db8::1]");
        assert_eq!(dest_ipv6_again.port(), Some(8022));

        // login_name overrides destination user and strips user@ from spec.destination
        let raw_login = SshConnectionSpec {
            destination: "user@example.com:2222".to_string(),
            port: None,
            identity: Some(PathBuf::from("/key")),
            login_name: Some("override_user".to_string()),
            shell: None,
            extra_args: Vec::new(),
        };
        let (dest_login, spec_login) = raw_login.normalize().unwrap();
        assert_eq!(spec_login.destination, "example.com");
        assert_eq!(spec_login.login_name, Some("override_user".to_string()));
        assert_eq!(spec_login.port, Some(2222));
        assert_eq!(dest_login.user(), Some("override_user"));
        // Idempotent when normalized again
        assert_eq!(spec_login.normalize().unwrap(), (dest_login, spec_login));

        // explicit CLI port flag overrides
        let raw_port_flag = SshConnectionSpec {
            destination: "user@example.com".to_string(),
            port: Some(9022),
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        let (dest_flag, spec_flag) = raw_port_flag.normalize().unwrap();
        assert_eq!(spec_flag.destination, "user@example.com");
        assert_eq!(spec_flag.port, Some(9022));
        assert_eq!(dest_flag.port(), Some(9022));
    }

    #[test]
    fn test_ssh_connection_spec_normalize_invalid_inputs_rejected() {
        // Invalid destination starting with -
        let raw_dash = SshConnectionSpec {
            destination: "-oProxyCommand=calc".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        assert!(raw_dash.normalize().is_err());

        // Invalid port 0
        let raw_p0 = SshConnectionSpec {
            destination: "user@example.com".to_string(),
            port: Some(0),
            identity: None,
            login_name: None,
            shell: None,
            extra_args: Vec::new(),
        };
        assert!(raw_p0.normalize().is_err());

        // Invalid login_name with leading dash
        let raw_login_dash = SshConnectionSpec {
            destination: "example.com".to_string(),
            port: None,
            identity: None,
            login_name: Some("-root".to_string()),
            shell: None,
            extra_args: Vec::new(),
        };
        assert!(raw_login_dash.normalize().is_err());

        // Invalid login_name with whitespace
        let raw_login_space = SshConnectionSpec {
            destination: "example.com".to_string(),
            port: None,
            identity: None,
            login_name: Some("user name".to_string()),
            shell: None,
            extra_args: Vec::new(),
        };
        assert!(raw_login_space.normalize().is_err());

        // Unsupported remote shell
        let raw_nu = SshConnectionSpec {
            destination: "example.com".to_string(),
            port: None,
            identity: None,
            login_name: None,
            shell: Some("nu".to_string()),
            extra_args: Vec::new(),
        };
        assert!(raw_nu.normalize().is_err());
    }

    #[tokio::test]
    async fn test_unknown_shell_refines_to_windows_powershell_from_handshake_metadata() {
        let mut script = Vec::new();
        script
            .extend_from_slice(b"__PROBE_START__\nBASH:\nZSH:\nFISH:\nPS:System.Collections.Hashtable\n__POSIX_OK__\n");
        script.extend_from_slice(format!("{INIT_SENTINEL_START}\n").as_bytes());
        script.extend_from_slice(b"alice\nwin-box\nC:\\Users\\alice\npowershell\n");
        script.extend_from_slice(format!("{INIT_SENTINEL_END}\n").as_bytes());

        let transport = ScriptedTransport::canned(script);
        let ctx = RemoteContext::try_new("alice@win-box:22", Arc::new(NoopRemoteExecutor)).unwrap();
        assert!(ctx.remote_shell().is_none());

        let session = RemoteSession::from_transport(Box::new(transport), ctx);
        let ready = session.handshake().await.expect("Handshake should succeed");
        assert_eq!(ready.context().remote_shell(), Some(&RemoteShell::WindowsPowerShell));
    }

    #[tokio::test]
    async fn test_handle_preauth_output_detects_split_dsr_query() {
        let mut transport = ScriptedTransport::canned(Vec::new());
        transport.auth_ready = false;
        let input_written = Arc::clone(&transport.input_written);
        let ctx = RemoteContext::try_new("alice@example.com:22", Arc::new(NoopRemoteExecutor)).unwrap();
        let mut session = RemoteSession::from_transport(Box::new(transport), ctx);

        let mut auth_transcript = Vec::new();
        let chunk1 = b"Password:\x1b[";
        let ready1 = session
            .handle_preauth_output(Ok(chunk1.len()), &mut auth_transcript, chunk1)
            .await
            .unwrap();
        assert!(!ready1);
        assert!(input_written.lock().unwrap().is_empty());

        let chunk2 = b"6n ";
        let ready2 = session
            .handle_preauth_output(Ok(chunk2.len()), &mut auth_transcript, chunk2)
            .await
            .unwrap();
        assert!(!ready2);
        assert_eq!(*input_written.lock().unwrap(), crate::remote::protocol::CPR_RESPONSE);
    }
}
