//! Shared testing fixtures, scripted transports, and recording executors for the remote subsystem.

#[cfg(feature = "remote")]
use std::collections::VecDeque;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
#[cfg(feature = "remote")]
use crossterm::event::Event;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "remote")]
use crate::remote::{
    shell::{INIT_SENTINEL_END, INIT_SENTINEL_START},
    terminal::{LocalTerminal, RawModeGuard},
    transport::{RemoteTransport, TransportExitStatus},
};
use crate::{
    errors::{AppError, Result},
    remote::{CommandCapture, RemoteExecutor},
};

/// Dynamic error factory for `RecordingExecutor`.
type ErrorFactory = Arc<dyn Fn() -> AppError + Send + Sync>;

/// Dynamic responder closure generating output bytes from input bytes.
#[cfg(feature = "remote")]
pub type DynamicResponder = Box<dyn FnMut(&[u8]) -> Vec<u8> + Send + Sync>;

/// In-memory scripted transport combining canned output with dynamic reactive responses.
#[cfg(feature = "remote")]
pub struct ScriptedTransport {
    responder: Option<DynamicResponder>,
    output_queue: VecDeque<u8>,
    pub input_written: Arc<Mutex<Vec<u8>>>,
    pub last_resize: Arc<Mutex<Option<(u16, u16)>>>,
    pub resize_count: Arc<AtomicUsize>,
    pub last_interrupted: Arc<AtomicBool>,
    pub exit_status: Arc<Mutex<Option<TransportExitStatus>>>,
    pub auth_ready: bool,
    pub notify: Arc<tokio::sync::Notify>,
    pub chunk_size: Option<usize>,
}

#[cfg(feature = "remote")]
impl ScriptedTransport {
    /// Creates a transport pre-loaded with static canned output bytes.
    pub fn canned(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            responder: None,
            output_queue: VecDeque::from(bytes.into()),
            input_written: Arc::new(Mutex::new(Vec::new())),
            last_resize: Arc::new(Mutex::new(None)),
            resize_count: Arc::new(AtomicUsize::new(0)),
            last_interrupted: Arc::new(AtomicBool::new(false)),
            exit_status: Arc::new(Mutex::new(None)),
            auth_ready: true,
            notify: Arc::new(tokio::sync::Notify::new()),
            chunk_size: None,
        }
    }

    /// Creates a dynamic transport that invokes a responder callback upon receiving input.
    pub fn responder(responder: impl FnMut(&[u8]) -> Vec<u8> + Send + Sync + 'static) -> Self {
        Self {
            responder: Some(Box::new(responder)),
            output_queue: VecDeque::new(),
            input_written: Arc::new(Mutex::new(Vec::new())),
            last_resize: Arc::new(Mutex::new(None)),
            resize_count: Arc::new(AtomicUsize::new(0)),
            last_interrupted: Arc::new(AtomicBool::new(false)),
            exit_status: Arc::new(Mutex::new(None)),
            auth_ready: true,
            notify: Arc::new(tokio::sync::Notify::new()),
            chunk_size: None,
        }
    }

    /// Limits the number of bytes returned by a single `read_output` invocation.
    pub fn with_chunk_size(mut self, size: usize) -> Self {
        self.chunk_size = Some(size);
        self
    }

    /// Sets or clears the exit status of the transport.
    pub fn set_exit_status(&self, status: impl Into<Option<TransportExitStatus>>) {
        if let Ok(mut guard) = self.exit_status.lock() {
            *guard = status.into();
        }
    }
}

#[cfg(feature = "remote")]
#[async_trait]
impl RemoteTransport for ScriptedTransport {
    async fn write_input(&mut self, data: &[u8]) -> Result<()> {
        if let Ok(mut lock) = self.input_written.lock() {
            lock.extend_from_slice(data);
        }
        if let Some(responder) = &mut self.responder {
            let resp = (responder)(data);
            self.output_queue.extend(resp);
            self.notify.notify_waiters();
        }
        Ok(())
    }

    async fn flush_input(&mut self) -> Result<()> {
        Ok(())
    }

    async fn read_output(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !self.output_queue.is_empty() {
                let max_take = match self.chunk_size {
                    Some(cs) => buf.len().min(cs),
                    None => buf.len(),
                };
                let mut read_count = 0;
                while read_count < max_take && !self.output_queue.is_empty() {
                    if let Some(b) = self.output_queue.pop_front() {
                        buf[read_count] = b;
                        read_count += 1;
                    }
                }
                return Ok(read_count);
            }

            if let Ok(guard) = self.exit_status.lock()
                && guard.is_some()
            {
                return Ok(0);
            }

            // For static canned output without a responder, EOF is reached when queue is empty.
            if self.responder.is_none() {
                return Ok(0);
            }

            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), notified).await;
        }
    }

    async fn send_interrupt(&mut self) -> Result<()> {
        self.last_interrupted.store(true, Ordering::SeqCst);
        if let Ok(mut lock) = self.input_written.lock() {
            lock.push(0x03);
        }
        if let Some(responder) = &mut self.responder {
            let resp = (responder)(&[0x03]);
            self.output_queue.extend(resp);
            self.notify.notify_waiters();
        }
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        if let Ok(mut guard) = self.last_resize.lock() {
            *guard = Some((cols, rows));
        }
        self.resize_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn try_wait(&mut self) -> Option<TransportExitStatus> {
        self.exit_status.lock().ok().and_then(|guard| *guard)
    }

    fn drain_pending_output(&mut self) {
        self.output_queue.clear();
    }

    fn poll_auth_ready(&mut self) -> bool {
        self.auth_ready
    }
}

/// Dynamic command handler for `RecordingExecutor`.
type ExecutorHandler = Box<dyn Fn(&str) -> Result<CommandCapture> + Send + Sync>;

/// In-memory command recorder and scripted response executor for remote testing.
#[derive(Default)]
pub struct RecordingExecutor {
    calls: Arc<Mutex<Vec<String>>>,
    canned_responses: Arc<Mutex<HashMap<String, CommandCapture>>>,
    default_response: Arc<Mutex<Option<CommandCapture>>>,
    fail_next: Arc<AtomicBool>,
    fail_all: Arc<AtomicBool>,
    failure_error: Arc<Mutex<Option<ErrorFactory>>>,
    call_count: Arc<AtomicUsize>,
    dynamic_handler: Option<Arc<ExecutorHandler>>,
}

impl RecordingExecutor {
    /// Creates an empty `RecordingExecutor`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an executor with a default successful command output.
    pub fn with_default_output(self, output: impl Into<String>) -> Self {
        let capture = CommandCapture::new(0, output.into());
        if let Ok(mut guard) = self.default_response.lock() {
            *guard = Some(capture);
        }
        self
    }

    /// Creates an executor that routes execution to a custom closure.
    pub fn with_handler(handler: impl Fn(&str) -> Result<CommandCapture> + Send + Sync + 'static) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            canned_responses: Arc::new(Mutex::new(HashMap::new())),
            default_response: Arc::new(Mutex::new(None)),
            fail_next: Arc::new(AtomicBool::new(false)),
            fail_all: Arc::new(AtomicBool::new(false)),
            failure_error: Arc::new(Mutex::new(None)),
            call_count: Arc::new(AtomicUsize::new(0)),
            dynamic_handler: Some(Arc::new(Box::new(handler))),
        }
    }

    /// Creates an executor configured to unconditionally fail with an error produced by the factory.
    pub fn with_failure(error_factory: impl Fn() -> AppError + Send + Sync + 'static) -> Self {
        let exec = Self::new();
        exec.fail_all.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = exec.failure_error.lock() {
            *guard = Some(Arc::new(error_factory));
        }
        exec
    }

    /// Simulates a failure on the very next command executed.
    pub fn fail_next(&self) {
        self.fail_next.store(true, Ordering::SeqCst);
    }

    /// Returns the total number of command executions requested.
    pub fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    /// Returns a snapshot of all recorded command strings.
    pub async fn recorded_commands(&self) -> Vec<String> {
        self.calls.lock().map(|guard| guard.clone()).unwrap_or_default()
    }

    /// Returns the most recently executed command string, if any.
    pub async fn last_command(&self) -> Option<String> {
        self.calls.lock().ok().and_then(|guard| guard.last().cloned())
    }
}

#[async_trait]
impl RemoteExecutor for RecordingExecutor {
    async fn execute_capture(&self, command: &str, _cancellation_token: CancellationToken) -> Result<CommandCapture> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(command.to_string());
        }

        if self.fail_next.swap(false, Ordering::SeqCst) || self.fail_all.load(Ordering::SeqCst) {
            if let Ok(guard) = self.failure_error.lock()
                && let Some(err_fn) = guard.as_ref()
            {
                return Err(err_fn());
            }
            return Ok(CommandCapture::new(1, "simulated remote error".to_string()));
        }

        if let Some(handler) = &self.dynamic_handler {
            return handler(command);
        }

        if let Ok(guard) = self.canned_responses.lock()
            && let Some(cap) = guard.get(command)
        {
            return Ok(cap.clone());
        }

        if let Ok(guard) = self.default_response.lock()
            && let Some(def) = guard.as_ref()
        {
            return Ok(def.clone());
        }

        Ok(CommandCapture::new(0, String::new()))
    }
}

/// Builder for synthetic remote handshake and probe stream transcripts.
#[cfg(feature = "remote")]
pub struct HandshakeScript {
    prelude: Vec<String>,
    probe_token: Option<String>,
    user: String,
    host: String,
    cwd: String,
    shell: Option<String>,
}

#[cfg(feature = "remote")]
impl HandshakeScript {
    /// Creates a POSIX handshake transcript for the specified shell name.
    pub fn posix(shell_name: impl Into<String>) -> Self {
        Self {
            prelude: vec!["stty: 'standard input': Inappropriate ioctl for device".to_string()],
            probe_token: Some("__POSIX_OK__".to_string()),
            user: "user".to_string(),
            host: "host".to_string(),
            cwd: "/home/user".to_string(),
            shell: Some(shell_name.into()),
        }
    }

    /// Prepends a line of noise or MOTD before the probe sentinel.
    pub fn with_prelude(mut self, line: impl Into<String>) -> Self {
        self.prelude.push(line.into());
        self
    }

    /// Overrides the user name.
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = user.into();
        self
    }

    /// Overrides the host name.
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Overrides the working directory.
    pub fn cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    /// Compiles the transcript into a byte buffer ready for transport ingestion.
    pub fn build(self) -> Vec<u8> {
        let mut lines = self.prelude;
        if let Some(token) = self.probe_token {
            lines.push(token);
        }
        lines.push(INIT_SENTINEL_START.to_string());
        lines.push(self.user);
        lines.push(self.host);
        lines.push(self.cwd);
        if let Some(sh) = self.shell {
            lines.push(sh);
        }
        lines.push(INIT_SENTINEL_END.to_string());
        lines.push(String::new());
        lines.join("\n").into_bytes()
    }
}

/// Scripted test terminal that yields a pre-programmed sequence of crossterm events
/// and records output in an optional buffer.
#[cfg(feature = "remote")]
pub struct ScriptedTerminal {
    events: Vec<Event>,
    output: Option<Arc<Mutex<Vec<u8>>>>,
    size: Option<(u16, u16)>,
    interactive: bool,
}

#[cfg(feature = "remote")]
impl ScriptedTerminal {
    /// Creates a scripted terminal with a fixed list of events to yield.
    pub fn new(events: Vec<Event>) -> Self {
        Self {
            events,
            output: None,
            size: None,
            interactive: true,
        }
    }

    /// Attaches an output capture buffer.
    pub fn with_capture(mut self, capture: Arc<Mutex<Vec<u8>>>) -> Self {
        self.output = Some(capture);
        self
    }

    /// Sets the reported terminal size.
    pub fn with_size(mut self, cols: u16, rows: u16) -> Self {
        self.size = Some((cols, rows));
        self
    }

    /// Sets whether the scripted terminal behaves as interactive.
    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }
}

#[cfg(feature = "remote")]
#[async_trait]
impl LocalTerminal for ScriptedTerminal {
    fn is_interactive(&self) -> bool {
        self.interactive
    }

    fn size(&self) -> Option<(u16, u16)> {
        self.size
    }

    fn enter_raw(&mut self) -> RawModeGuard {
        RawModeGuard::new(false)
    }

    async fn next_event(&mut self) -> Option<Event> {
        if !self.events.is_empty() {
            Some(self.events.remove(0))
        } else {
            futures_util::future::pending().await
        }
    }

    async fn write_output(&mut self, bytes: &[u8]) {
        if let Some(ref capture) = self.output
            && let Ok(mut lock) = capture.lock()
        {
            lock.extend_from_slice(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "remote")]
    #[tokio::test]
    async fn test_scripted_terminal_lifecycle() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let key = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let capture = Arc::new(Mutex::new(Vec::new()));
        let mut term = ScriptedTerminal::new(vec![key.clone()])
            .with_capture(capture.clone())
            .with_size(100, 30)
            .with_interactive(false);

        assert!(!term.is_interactive());
        assert_eq!(term.size(), Some((100, 30)));

        let next = term.next_event().await;
        assert_eq!(next, Some(key));

        term.write_output(b"scripted output").await;
        assert_eq!(*capture.lock().unwrap(), b"scripted output");
    }

    #[cfg(feature = "remote")]
    #[tokio::test]
    async fn test_scripted_transport_canned_and_drain() {
        let mut transport = ScriptedTransport::canned(b"hello world\n");
        let mut buf = [0u8; 5];
        let n = transport.read_output(&mut buf).await.unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b"hello");

        transport.drain_pending_output();
        let mut rest = [0u8; 10];
        let n2 = transport.read_output(&mut rest).await.unwrap();
        assert_eq!(n2, 0);
    }

    #[cfg(feature = "remote")]
    #[tokio::test]
    async fn test_scripted_transport_chunked_reads() {
        let mut transport = ScriptedTransport::canned(b"1234567890").with_chunk_size(3);
        let mut buf = [0u8; 10];
        let n = transport.read_output(&mut buf).await.unwrap();
        assert_eq!(n, 3);
        assert_eq!(&buf[..n], b"123");
    }

    #[tokio::test]
    async fn test_recording_executor_records_and_responds() {
        let exec = RecordingExecutor::new().with_default_output("custom response\n");
        let cap = exec
            .execute_capture("uname -s", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(cap.status, 0);
        assert_eq!(cap.output, "custom response\n");
        assert_eq!(exec.call_count(), 1);
        assert_eq!(exec.last_command().await.as_deref(), Some("uname -s"));
    }

    #[cfg(feature = "remote")]
    #[test]
    fn test_handshake_script_builder() {
        let script = HandshakeScript::posix("zsh")
            .user("alice")
            .host("box")
            .cwd("/tmp")
            .build();
        let s = String::from_utf8(script).unwrap();
        assert!(s.contains("__POSIX_OK__"));
        assert!(s.contains(INIT_SENTINEL_START));
        assert!(s.contains("alice\nbox\n/tmp\nzsh\n"));
        assert!(s.contains(INIT_SENTINEL_END));
    }
}
