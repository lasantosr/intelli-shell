//! # Remote Session Management & Lifecycle Typestates
//!
//! Provides a type-safe typestate machine governing interactive remote sessions:
//! - [`Connecting`]: Pre-authenticated state. Transport is spawned, and the remote host environment is probed.
//! - [`Ready`]: Post-handshake verified state. Safe for interactive command execution, local TUI interruption, and
//!   multiplexed background queries.

#[cfg(feature = "remote")]
pub mod connecting;
pub mod context;
#[cfg(feature = "remote")]
pub mod ready;

pub use context::{CommandCapture, NoopRemoteExecutor, RemoteContext, RemoteExecutor, RemotePathKind};
#[cfg(feature = "remote")]
pub use ready::{ExecOptions, RemoteExecutionResult};

#[cfg(feature = "remote")]
mod inner {
    use std::{collections::HashMap, time::Duration};

    use super::{
        super::{
            shell::RemoteShell,
            terminal::{LocalTerminal, key_event_to_bytes},
            transport::RemoteTransport,
        },
        RemoteContext,
    };

    /// Configurable timeouts governing remote session connection and command lifecycle phases.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SessionTimeouts {
        /// Maximum time allowed for remote environment probe and sentinel parsing during handshake.
        pub handshake: Duration,
        /// Maximum time allowed waiting for authentication readiness in interactive mode.
        pub preauth_interactive: Duration,
        /// Maximum time allowed waiting for authentication readiness in non-interactive/headless mode.
        pub preauth_non_interactive: Duration,
        /// Maximum time allowed for shell integration script execution and hook registration.
        pub setup: Duration,
        /// Default execution timeout for non-interactive commands when none is explicitly specified.
        pub non_interactive_command: Duration,
        /// Grace period to drain output after sending Ctrl+C before considering prompt markers settled.
        pub interrupt_drain: Duration,
        /// Grace period to drain trailing output when an unexpected EOF or child exit is detected.
        pub disconnect_drain: Duration,
    }

    impl Default for SessionTimeouts {
        fn default() -> Self {
            Self {
                handshake: Duration::from_secs(30),
                preauth_interactive: Duration::from_secs(120),
                preauth_non_interactive: Duration::from_secs(30),
                setup: Duration::from_secs(120),
                non_interactive_command: Duration::from_secs(120),
                interrupt_drain: Duration::from_millis(250),
                disconnect_drain: Duration::from_millis(50),
            }
        }
    }

    #[cfg(test)]
    impl SessionTimeouts {
        /// Short timeouts suitable for fast execution in unit test suites.
        pub fn fast_for_tests() -> Self {
            Self {
                handshake: Duration::from_millis(50),
                preauth_interactive: Duration::from_millis(100),
                preauth_non_interactive: Duration::from_millis(50),
                setup: Duration::from_millis(500),
                non_interactive_command: Duration::from_millis(500),
                interrupt_drain: Duration::from_millis(50),
                disconnect_drain: Duration::from_millis(10),
            }
        }
    }

    mod sealed {
        pub trait Sealed {}
    }

    /// Sealed marker trait defining valid lifecycle typestates for [`RemoteSession`].
    pub trait SessionState: sealed::Sealed {}

    /// Transport process is spawned, but handshake and capability verification have not occurred.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Connecting;

    /// Handshake succeeded; session is authenticated and ready to execute user commands.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Ready;

    impl sealed::Sealed for Connecting {}
    impl sealed::Sealed for Ready {}

    impl SessionState for Connecting {}
    impl SessionState for Ready {}

    pub(crate) fn generate_session_nonce() -> String {
        format!("{:032x}", uuid::Uuid::new_v4().as_u128())
    }

    /// Interactive session state machine driving a remote connection across lifecycle phases.
    pub struct RemoteSession<State: SessionState = Ready> {
        pub(crate) transport: Box<dyn RemoteTransport>,
        pub(crate) context: RemoteContext,
        pub(crate) terminal: Box<dyn LocalTerminal>,
        pub(crate) timeouts: SessionTimeouts,
        pub(crate) telemetry: HashMap<String, String>,
        pub(crate) nonce: String,
        pub(crate) disconnected: bool,
        pub(crate) pending_stale_done: bool,
        pub(crate) last_size: Option<(u16, u16)>,
        pub(crate) _state: std::marker::PhantomData<State>,
    }

    impl<State: SessionState> RemoteSession<State> {
        pub(crate) fn new(transport: Box<dyn RemoteTransport>, context: RemoteContext) -> Self {
            let nonce = generate_session_nonce();
            Self {
                transport,
                context,
                terminal: Box::new(crate::remote::terminal::HeadlessTerminal::new()),
                timeouts: SessionTimeouts::default(),
                telemetry: HashMap::new(),
                nonce,
                disconnected: false,
                pending_stale_done: false,
                last_size: None,
                _state: std::marker::PhantomData,
            }
        }

        pub(crate) fn transition<NewState: SessionState>(self) -> RemoteSession<NewState> {
            RemoteSession {
                transport: self.transport,
                context: self.context,
                terminal: self.terminal,
                timeouts: self.timeouts,
                telemetry: self.telemetry,
                nonce: self.nonce,
                disconnected: self.disconnected,
                pending_stale_done: self.pending_stale_done,
                last_size: self.last_size,
                _state: std::marker::PhantomData,
            }
        }

        pub(crate) async fn drain_transport_bounded(
            transport: &mut Box<dyn RemoteTransport>,
            out: &mut Vec<u8>,
            buf: &mut [u8],
            per_read_timeout: Duration,
        ) {
            const MAX_DRAIN_BYTES: usize = 64 * 1024;
            let deadline = tokio::time::Instant::now() + per_read_timeout.saturating_mul(10);
            let mut drained_bytes = 0usize;
            while drained_bytes < MAX_DRAIN_BYTES {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let read_timeout = per_read_timeout.min(remaining);
                match tokio::time::timeout(read_timeout, transport.read_output(buf)).await {
                    Ok(Ok(n)) if n > 0 => {
                        let to_copy = n.min(MAX_DRAIN_BYTES - drained_bytes);
                        out.extend_from_slice(&buf[..to_copy]);
                        drained_bytes += to_copy;
                    }
                    _ => break,
                }
            }
        }

        /// Returns the session nonce used for command completion verification
        pub fn nonce(&self) -> &str {
            &self.nonce
        }

        /// Returns a reference to the remote context
        pub fn context(&self) -> &RemoteContext {
            &self.context
        }

        /// Returns a mutable reference to the remote context
        pub fn context_mut(&mut self) -> &mut RemoteContext {
            &mut self.context
        }

        /// Returns the telemetry key-value map extracted from the last command's execution
        pub fn telemetry(&self) -> &HashMap<String, String> {
            &self.telemetry
        }

        /// Sets the session nonce (primarily used for testing)
        pub fn with_nonce(mut self, nonce: impl Into<String>) -> Self {
            self.nonce = nonce.into();
            self
        }

        /// Replaces the configured session timeouts.
        pub fn with_timeouts(mut self, timeouts: SessionTimeouts) -> Self {
            self.timeouts = timeouts;
            self
        }

        /// Returns a reference to the configured session timeouts.
        pub fn timeouts(&self) -> &SessionTimeouts {
            &self.timeouts
        }

        /// Injects a custom local terminal implementation.
        pub fn with_terminal(mut self, terminal: Box<dyn LocalTerminal>) -> Self {
            self.terminal = terminal;
            self
        }

        /// Returns a reference to the local terminal implementation.
        pub fn terminal(&self) -> &dyn LocalTerminal {
            &*self.terminal
        }

        /// Returns a mutable reference to the local terminal implementation.
        pub fn terminal_mut(&mut self) -> &mut dyn LocalTerminal {
            &mut *self.terminal
        }

        /// Returns whether the underlying local terminal is configured for interactive mode.
        pub fn is_interactive(&self) -> bool {
            self.terminal.is_interactive()
        }

        /// Resizes the remote pseudo-terminal window dimensions if they have changed
        pub fn resize(&mut self, cols: u16, rows: u16) -> crate::errors::Result<()> {
            if self.last_size == Some((cols, rows)) {
                return Ok(());
            }
            self.transport.resize(cols, rows)?;
            self.last_size = Some((cols, rows));
            Ok(())
        }

        /// Forwards a single crossterm terminal event (Key, Paste, Resize) to the remote transport.
        /// If `intercept_ctrl_c` is true, returns `Ok(true)` when Ctrl+C is pressed instead of forwarding it.
        pub(super) async fn handle_local_terminal_event(
            &mut self,
            event: crossterm::event::Event,
            intercept_ctrl_c: bool,
        ) -> crate::errors::Result<bool> {
            match event {
                crossterm::event::Event::Key(key) => {
                    if matches!(
                        key.kind,
                        crossterm::event::KeyEventKind::Press | crossterm::event::KeyEventKind::Repeat
                    ) {
                        if intercept_ctrl_c
                            && (key.code == crossterm::event::KeyCode::Char('c')
                                || key.code == crossterm::event::KeyCode::Char('C'))
                            && key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL)
                        {
                            return Ok(true);
                        }
                        if let Some(bytes) = key_event_to_bytes(&key) {
                            self.transport.send(&bytes).await?;
                        }
                    }
                }
                crossterm::event::Event::Paste(paste_str) => {
                    self.transport.send(paste_str.as_bytes()).await?;
                }
                crossterm::event::Event::Resize(cols, rows) => {
                    let _ = self.resize(cols, rows);
                }
                _ => {}
            }
            Ok(false)
        }

        pub(super) fn apply_execution_finished(&mut self, new_cwd: Option<String>, telemetry: HashMap<String, String>) {
            if let Some(cwd) = new_cwd {
                self.context.set_cwd(cwd);
            }
            self.telemetry = telemetry;
        }

        /// Returns the detected remote shell family
        pub fn remote_shell(&self) -> RemoteShell {
            self.context.effective_shell()
        }

        /// Responds to cursor position report queries (`CPR_RESPONSE`).
        pub async fn send_cpr_response(&mut self) -> crate::errors::Result<()> {
            self.transport.send(crate::remote::protocol::CPR_RESPONSE).await
        }
    }

    impl<State: SessionState> RemoteSession<State> {
        /// Checks if the underlying transport process is still running and the connection has not closed
        pub fn is_alive(&mut self) -> bool {
            if self.disconnected {
                return false;
            }
            if self.transport.try_wait().is_some() {
                self.disconnected = true;
                return false;
            }
            true
        }

        /// Gracefully closes and releases remote session and transport resources.
        pub fn terminate(self) {
            drop(self);
        }
    }

    impl RemoteSession<Connecting> {
        /// Constructs an unverified session directly from a pre-allocated transport and context.
        pub fn from_transport(transport: Box<dyn RemoteTransport>, context: RemoteContext) -> Self {
            Self::new(transport, context)
        }

        /// Constructs a session directly from a transport and an item convertible into [`RemoteContext`].
        pub fn try_from_transport(
            transport: Box<dyn RemoteTransport>,
            context: impl TryInto<RemoteContext, Error: std::fmt::Display>,
        ) -> crate::errors::Result<Self> {
            let context = context.try_into().map_err(|e| {
                crate::errors::AppError::UserFacing(crate::errors::UserFacingError::RemoteSessionFailed(format!(
                    "invalid remote context: {e}"
                )))
            })?;
            Ok(Self::new(transport, context))
        }
    }

    #[cfg(test)]
    impl RemoteSession<Ready> {
        pub(crate) fn ready_from_transport(transport: Box<dyn RemoteTransport>, context: RemoteContext) -> Self {
            Self::new(transport, context)
        }

        pub(crate) fn ready_try_from_transport(
            transport: Box<dyn RemoteTransport>,
            context: impl TryInto<RemoteContext, Error: std::fmt::Display>,
        ) -> crate::errors::Result<Self> {
            let context = context.try_into().map_err(|e| {
                crate::errors::AppError::UserFacing(crate::errors::UserFacingError::RemoteSessionFailed(format!(
                    "invalid remote context: {e}"
                )))
            })?;
            Ok(Self::new(transport, context))
        }
    }

    impl<State: SessionState> std::fmt::Debug for RemoteSession<State> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RemoteSession")
                .field("context", &self.context)
                .field("interactive", &self.terminal.is_interactive())
                .field("timeouts", &self.timeouts)
                .field("telemetry", &self.telemetry)
                .field("nonce", &self.nonce)
                .finish()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::remote::testing::{HandshakeScript, ScriptedTransport};

        #[tokio::test]
        async fn test_typestate_transitions() {
            let canned = HandshakeScript::posix("bash")
                .user("user")
                .host("host")
                .cwd("/home/user")
                .build();
            let mock_transport = ScriptedTransport::canned(canned);

            // 1. Connecting state
            let connecting = RemoteSession::try_from_transport(Box::new(mock_transport), "user@host:22").unwrap();

            // 2. Transition Connecting -> Ready
            let mut ready = connecting.handshake().await.unwrap();
            assert!(ready.is_alive());

            // 3. Graceful termination
            ready.terminate();
        }

        #[test]
        fn test_non_panicking_session_constructors() {
            let invalid_dest = "not-a-valid-ssh-uri:0";
            let mock_transport = ScriptedTransport::canned(Vec::new());
            let session_res = RemoteSession::<Connecting>::try_from_transport(Box::new(mock_transport), invalid_dest);
            assert!(session_res.is_err(), "Invalid destination should fail cleanly");

            let mock_transport2 = ScriptedTransport::canned(Vec::new());
            let ready_res = RemoteSession::ready_try_from_transport(Box::new(mock_transport2), invalid_dest);
            assert!(ready_res.is_err(), "Invalid destination should fail cleanly");
        }

        #[tokio::test]
        async fn test_handle_local_terminal_event_dispatch() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

            let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let written_clone = written.clone();
            let transport = ScriptedTransport::responder(move |input| {
                if let Ok(mut lock) = written_clone.lock() {
                    lock.extend_from_slice(input);
                }
                Vec::new()
            });
            let last_resize = transport.last_resize.clone();
            let mut session =
                RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"));

            // 1. Regular character key press
            let key_a = crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
            let intercepted = session.handle_local_terminal_event(key_a, false).await.unwrap();
            assert!(!intercepted);
            assert_eq!(*written.lock().unwrap(), b"a");
            written.lock().unwrap().clear();

            // 2. Ctrl+C with intercept_ctrl_c = true
            let ctrl_c = crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            let intercepted = session.handle_local_terminal_event(ctrl_c.clone(), true).await.unwrap();
            assert!(intercepted);
            assert!(written.lock().unwrap().is_empty()); // Nothing written to transport

            // 3. Ctrl+C with intercept_ctrl_c = false
            let intercepted = session.handle_local_terminal_event(ctrl_c, false).await.unwrap();
            assert!(!intercepted);
            assert_eq!(*written.lock().unwrap(), vec![0x03]); // Forwarded Ctrl+C byte
            written.lock().unwrap().clear();

            // 4. Paste event
            let paste = crossterm::event::Event::Paste("pasted text".to_string());
            let intercepted = session.handle_local_terminal_event(paste, false).await.unwrap();
            assert!(!intercepted);
            assert_eq!(*written.lock().unwrap(), b"pasted text");
            written.lock().unwrap().clear();

            // 5. Resize event
            let resize = crossterm::event::Event::Resize(120, 40);
            let intercepted = session.handle_local_terminal_event(resize, false).await.unwrap();
            assert!(!intercepted);
            assert_eq!(*last_resize.lock().unwrap(), Some((120, 40)));
        }

        #[tokio::test]
        async fn test_handle_local_terminal_event_forwards_key_repeat_and_ignores_release() {
            use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

            let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let written_clone = written.clone();
            let transport = ScriptedTransport::responder(move |input| {
                if let Ok(mut lock) = written_clone.lock() {
                    lock.extend_from_slice(input);
                }
                Vec::new()
            });
            let mut session =
                RemoteSession::ready_from_transport(Box::new(transport), RemoteContext::mock("user@host:22"));

            // 1. Key repeat should be forwarded like key press
            let repeat_a = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            ));
            let intercepted = session.handle_local_terminal_event(repeat_a, false).await.unwrap();
            assert!(!intercepted);
            assert_eq!(*written.lock().unwrap(), b"a");
            written.lock().unwrap().clear();

            // 2. Ctrl+C repeat with intercept_ctrl_c = true should be intercepted
            let repeat_ctrl_c = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat,
            ));
            let intercepted = session.handle_local_terminal_event(repeat_ctrl_c, true).await.unwrap();
            assert!(intercepted);
            assert!(written.lock().unwrap().is_empty());

            // 3. Key release should still be ignored
            let release_a = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ));
            let intercepted = session.handle_local_terminal_event(release_a, false).await.unwrap();
            assert!(!intercepted);
            assert!(written.lock().unwrap().is_empty());
        }
    }
}

#[cfg(feature = "remote")]
pub use inner::*;
