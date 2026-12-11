pub(crate) mod args;
pub(crate) mod connect;
pub(crate) mod executor;
pub(crate) mod paths;

use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
pub use connect::{connect_ssh_session, connect_ssh_session_with_terminal, spawn_ssh_session};
pub use executor::SshExecutor;
pub(crate) use executor::is_ssh_noise_line;
pub(crate) use paths::create_secure_session_paths;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;
use tracing::instrument;

use super::{RemoteTransport, TransportExitStatus};
use crate::{
    errors::{AppError, UserFacingError},
    model::SshDestination,
    remote::shell::RemoteShell,
};

/// Helper to construct a `RemoteSessionFailed` user-facing error without boilerplate.
pub(crate) fn session_err(msg: impl Into<String>) -> AppError {
    AppError::UserFacing(UserFacingError::RemoteSessionFailed(msg.into()))
}

/// Transport-level connection parameters decoupled from CLI argument parser structs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshConnectionSpec {
    pub destination: String,
    pub port: Option<u16>,
    pub identity: Option<PathBuf>,
    pub login_name: Option<String>,
    pub extra_args: Vec<String>,
    pub shell: Option<String>,
}

impl SshConnectionSpec {
    /// Validates and normalizes connection parameters into a canonical [`SshDestination`]
    /// and a normalized [`SshConnectionSpec`] suitable for OpenSSH CLI invocation.
    pub fn normalize(&self) -> crate::errors::Result<(SshDestination, Self)> {
        if let Some(ref shell) = self.shell {
            RemoteShell::parse(shell)?;
        }
        args::validate_extra_args(&self.extra_args)?;

        let mut destination = self.destination.parse::<SshDestination>()?;

        if let Some(ref login_name) = self.login_name {
            destination = destination.try_with_user(login_name.clone())?;
        }

        if let Some(port) = self.port {
            destination = destination.try_with_port(port)?;
        }

        let spec_destination = match (self.login_name.as_ref(), destination.user()) {
            (None, Some(user)) => format!("{user}@{}", destination.ssh_cli_host()),
            _ => destination.ssh_cli_host().to_string(),
        };

        let spec = Self {
            destination: spec_destination,
            port: destination.port(),
            identity: self.identity.clone(),
            login_name: self.login_name.clone(),
            extra_args: self.extra_args.clone(),
            shell: self.shell.clone(),
        };

        Ok((destination, spec))
    }
}

#[derive(Debug)]
enum PtyWriteCmd {
    Write(Vec<u8>),
    Flush,
}

/// RAII guard that removes a newly created SSH control directory on drop unless disarmed.
struct ControlDirGuard(Option<PathBuf>);

impl ControlDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    /// Disarms the guard and returns the owned control directory path without deleting it.
    fn disarm(mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for ControlDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// RAII guard that kills and reaps a spawned child process on drop unless disarmed.
struct ChildGuard {
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    armed: bool,
}

impl ChildGuard {
    fn new(child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>) -> Self {
        Self { child, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut child) = self.child.lock()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// OpenSSH implementation of [`RemoteTransport`] utilizing a cross-platform pseudo-terminal (`portable-pty`)
/// and `ControlMaster` multiplexing.
///
/// ### Architecture & Concurrency Model
/// - **PTY Pair**: Spawns `ssh` inside a local PTY slave, connecting OpenSSH directly to a virtual terminal device.
/// - **Background Reader Thread**: Reads raw bytes from the master PTY in a dedicated blocking OS thread, forwarding
///   chunks over an asynchronous Tokio [`mpsc::Receiver`] channel to guarantee non-blocking, cancellation-safe I/O in
///   async tasks.
/// - **Multiplexing Control Socket**: Establishes OpenSSH `ControlMaster=auto`, enabling instantaneous one-off commands
///   (e.g., dynamic completions, `pwd`) over the same SSH connection without re-authenticating, tied directly to the
///   session lifetime.
pub struct SshCliTransport {
    spec: SshConnectionSpec,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    input_tx: std::sync::mpsc::Sender<PtyWriteCmd>,
    output_rx: mpsc::Receiver<Vec<u8>>,
    leftover: Vec<u8>,
    output_eof: bool,
    latched_exit_status: Option<TransportExitStatus>,
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    control_dir: PathBuf,
    control_socket_path: PathBuf,
    ready_flag_path: PathBuf,
    auth_ready: bool,
}

fn spawn_pty_writer_thread(
    mut writer: Box<dyn Write + Send>,
) -> crate::errors::Result<std::sync::mpsc::Sender<PtyWriteCmd>> {
    let (input_tx, input_rx) = std::sync::mpsc::channel::<PtyWriteCmd>();
    std::thread::Builder::new()
        .name("pty-writer".into())
        .spawn(move || {
            while let Ok(cmd) = input_rx.recv() {
                match cmd {
                    PtyWriteCmd::Write(data) => {
                        if writer.write_all(&data).is_err() {
                            break;
                        }
                    }
                    PtyWriteCmd::Flush => {
                        if writer.flush().is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|err| session_err(format!("Failed to spawn PTY writer thread: {err}")))?;
    Ok(input_tx)
}

fn spawn_pty_reader_thread(mut reader: Box<dyn Read + Send>) -> crate::errors::Result<mpsc::Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
    std::thread::Builder::new()
        .name("pty-reader".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::debug!("PTY reader thread exited: {err}");
                        break;
                    }
                }
            }
        })
        .map_err(|err| session_err(format!("Failed to spawn PTY reader thread: {err}")))?;
    Ok(rx)
}

impl SshCliTransport {
    /// Spawns an interactive OpenSSH process attached to a pseudo-terminal with multiplexing enabled.
    #[instrument(skip_all)]
    pub async fn spawn(
        spec: &SshConnectionSpec,
        initial_size: (u16, u16),
        exec_command: Option<&str>,
    ) -> crate::errors::Result<Self> {
        let session_paths = create_secure_session_paths().await?;
        let control_dir_guard = ControlDirGuard::new(session_paths.control_dir);
        let control_socket_path = session_paths.control_socket_path;
        let ready_flag_path = session_paths.ready_flag_path;

        let (cols, rows) = initial_size;
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| session_err(format!("Failed to allocate pseudo-terminal: {err}")))?;

        let mut cmd = CommandBuilder::new("ssh");
        let args = args::build_interactive_ssh_args(spec, &control_socket_path, &ready_flag_path, exec_command);
        for arg in args {
            cmd.arg(arg);
        }

        let child = Arc::new(Mutex::new(pair.slave.spawn_command(cmd).map_err(|err| {
            session_err(format!("Failed to execute SSH process in pseudo-terminal: {err}"))
        })?));
        let child_guard = ChildGuard::new(Arc::clone(&child));
        drop(pair.slave);

        let writer = pair
            .master
            .take_writer()
            .map_err(|err| session_err(format!("Failed to take PTY writer: {err}")))?;
        let input_tx = spawn_pty_writer_thread(writer)?;

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| session_err(format!("Failed to clone PTY reader: {err}")))?;
        let output_rx = spawn_pty_reader_thread(reader)?;

        child_guard.disarm();

        Ok(Self {
            spec: spec.clone(),
            master: Arc::new(Mutex::new(pair.master)),
            input_tx,
            output_rx,
            leftover: Vec::new(),
            output_eof: false,
            latched_exit_status: None,
            child,
            control_dir: control_dir_guard.disarm(),
            control_socket_path,
            ready_flag_path,
            auth_ready: false,
        })
    }

    /// Creates an [`SshExecutor`] bound to this transport's active multiplexing socket and parameters.
    pub fn executor(&self) -> SshExecutor {
        SshExecutor::new(
            self.spec.clone(),
            self.control_socket_path.clone(),
            super::REMOTE_COMMAND_TIMEOUT,
        )
    }
}

#[async_trait]
impl RemoteTransport for SshCliTransport {
    async fn write_input(&mut self, data: &[u8]) -> crate::errors::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.input_tx
            .send(PtyWriteCmd::Write(data.to_vec()))
            .map_err(|_| session_err("PTY writer disconnected"))
    }

    async fn flush_input(&mut self) -> crate::errors::Result<()> {
        self.input_tx
            .send(PtyWriteCmd::Flush)
            .map_err(|_| session_err("PTY writer disconnected"))
    }

    async fn read_output(&mut self, buf: &mut [u8]) -> crate::errors::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.leftover.is_empty() {
            let to_copy = std::cmp::min(buf.len(), self.leftover.len());
            buf[..to_copy].copy_from_slice(&self.leftover[..to_copy]);
            self.leftover.drain(..to_copy);
            return Ok(to_copy);
        }
        if self.output_eof {
            return Ok(0);
        }
        match self.output_rx.recv().await {
            Some(chunk) => {
                let to_copy = std::cmp::min(buf.len(), chunk.len());
                buf[..to_copy].copy_from_slice(&chunk[..to_copy]);
                if chunk.len() > to_copy {
                    self.leftover.extend_from_slice(&chunk[to_copy..]);
                }
                Ok(to_copy)
            }
            None => {
                self.output_eof = true;
                Ok(0)
            }
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> crate::errors::Result<()> {
        let master = self
            .master
            .lock()
            .map_err(|e| session_err(format!("PTY master mutex error: {e}")))?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| session_err(format!("Failed to resize pseudo-terminal: {err}")))
    }

    fn try_wait(&mut self) -> Option<TransportExitStatus> {
        if let Some(status) = self.latched_exit_status {
            return Some(status);
        }

        if let Ok(mut child) = self.child.lock()
            && let Ok(Some(status)) = child.try_wait()
        {
            let exit = TransportExitStatus::new(status.exit_code());
            self.latched_exit_status = Some(exit);
            return Some(exit);
        }

        None
    }

    fn drain_pending_output(&mut self) {
        self.leftover.clear();
        loop {
            match self.output_rx.try_recv() {
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.output_eof = true;
                    break;
                }
            }
        }
    }

    async fn poll_auth_ready(&mut self) -> bool {
        if self.auth_ready {
            return true;
        }
        if tokio::fs::try_exists(&self.ready_flag_path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&self.ready_flag_path).await;
            self.auth_ready = true;
            true
        } else {
            false
        }
    }

    async fn is_connection_established(&self) -> bool {
        self.auth_ready
            || tokio::fs::try_exists(&self.control_socket_path).await.unwrap_or(false)
            || tokio::fs::try_exists(&self.ready_flag_path).await.unwrap_or(false)
    }

    fn is_diagnostic_noise(&self, line: &str) -> bool {
        is_ssh_noise_line(line)
    }

    fn interactive_confirmation_required(&self, transcript: &[u8]) -> Option<&'static str> {
        let tail_start = transcript.len().saturating_sub(512);
        if String::from_utf8_lossy(&transcript[tail_start..])
            .contains("Are you sure you want to continue connecting (yes/no")
        {
            Some("Host key verification requires interactive confirmation")
        } else {
            None
        }
    }
}

impl Drop for SshCliTransport {
    fn drop(&mut self) {
        let needs_reap = {
            let mut child = match self.child.lock() {
                Ok(child) => child,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = child.kill();
            matches!(child.try_wait(), Ok(None))
        };

        if needs_reap {
            let child_arc = Arc::clone(&self.child);
            let control_dir = self.control_dir.clone();
            if std::thread::Builder::new()
                .name("ssh-reaper".into())
                .spawn(move || {
                    let mut child = match child_arc.lock() {
                        Ok(child) => child,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let _ = child.wait();
                    let _ = std::fs::remove_dir_all(&control_dir);
                })
                .is_err()
            {
                let _ = std::fs::remove_dir_all(&self.control_dir);
            }
        } else {
            let _ = std::fs::remove_dir_all(&self.control_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    #[tokio::test]
    async fn test_poll_auth_ready_lifecycle() {
        let temp_file = env::temp_dir().join(format!("test-poll-{}.flag", uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_file(&temp_file);

        let (tx, _rx) = std::sync::mpsc::channel::<PtyWriteCmd>();
        let (_out_tx, out_rx) = mpsc::channel(1);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let cmd = CommandBuilder::new("true");
        let child = pair.slave.spawn_command(cmd).unwrap();

        let mut transport = SshCliTransport {
            spec: SshConnectionSpec {
                destination: "localhost".to_string(),
                port: None,
                identity: None,
                login_name: None,
                extra_args: Vec::new(),
                shell: None,
            },
            master: Arc::new(Mutex::new(pair.master)),
            input_tx: tx,
            output_rx: out_rx,
            leftover: Vec::new(),
            output_eof: false,
            latched_exit_status: None,
            child: Arc::new(Mutex::new(child)),
            control_dir: env::temp_dir().join(format!("is-test-{}", uuid::Uuid::new_v4().simple())),
            control_socket_path: PathBuf::from("/tmp/nonexistent.sock"),
            ready_flag_path: temp_file.clone(),
            auth_ready: false,
        };

        // Initially flag doesn't exist -> false
        assert!(!transport.poll_auth_ready().await);

        // Create flag file
        std::fs::write(&temp_file, b"ready").unwrap();
        assert!(temp_file.exists());

        // First poll -> detects flag, cleans it up, sets auth_ready = true, returns true
        assert!(transport.poll_auth_ready().await);
        assert!(!temp_file.exists());
        assert!(transport.auth_ready);

        // Subsequent poll -> returns true from cached state
        assert!(transport.poll_auth_ready().await);
    }

    #[tokio::test]
    async fn test_is_connection_established() {
        let temp_file = env::temp_dir().join(format!("test-est-{}.flag", uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_file(&temp_file);

        let (tx, _rx) = std::sync::mpsc::channel::<PtyWriteCmd>();
        let (_out_tx, out_rx) = mpsc::channel(1);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let cmd = CommandBuilder::new("true");
        let child = pair.slave.spawn_command(cmd).unwrap();

        let mut transport = SshCliTransport {
            spec: SshConnectionSpec {
                destination: "localhost".to_string(),
                port: None,
                identity: None,
                login_name: None,
                extra_args: Vec::new(),
                shell: None,
            },
            master: Arc::new(Mutex::new(pair.master)),
            input_tx: tx,
            output_rx: out_rx,
            leftover: Vec::new(),
            output_eof: false,
            latched_exit_status: None,
            child: Arc::new(Mutex::new(child)),
            control_dir: env::temp_dir().join(format!("is-test-{}", uuid::Uuid::new_v4().simple())),
            control_socket_path: PathBuf::from("/tmp/nonexistent_socket_test.sock"),
            ready_flag_path: temp_file.clone(),
            auth_ready: false,
        };

        // Freshly constructed: neither control socket nor flag file exists, auth_ready is false
        assert!(!transport.is_connection_established().await);

        // Create flag file: connection is now established
        std::fs::write(&temp_file, b"ready").unwrap();
        assert!(transport.is_connection_established().await);

        // Polling auth ready cleans up flag file and caches auth_ready = true
        assert!(transport.poll_auth_ready().await);
        assert!(!temp_file.exists());
        assert!(transport.is_connection_established().await);
    }

    #[tokio::test]
    async fn test_try_wait_returns_none_on_output_eof_while_child_running() {
        let (tx, _rx) = std::sync::mpsc::channel::<PtyWriteCmd>();
        let (out_tx, out_rx) = mpsc::channel(1);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        // Spawn a child that stays alive briefly so child.try_wait() returns Ok(None)
        let mut cmd = CommandBuilder::new("sleep");
        cmd.arg("5");
        let child = pair.slave.spawn_command(cmd).unwrap();

        let mut transport = SshCliTransport {
            spec: SshConnectionSpec {
                destination: "localhost".to_string(),
                port: None,
                identity: None,
                login_name: None,
                extra_args: Vec::new(),
                shell: None,
            },
            master: Arc::new(Mutex::new(pair.master)),
            input_tx: tx,
            output_rx: out_rx,
            leftover: Vec::new(),
            output_eof: false,
            latched_exit_status: None,
            child: Arc::new(Mutex::new(child)),
            control_dir: env::temp_dir().join(format!("is-test-{}", uuid::Uuid::new_v4().simple())),
            control_socket_path: PathBuf::from("/tmp/nonexistent_eof_test.sock"),
            ready_flag_path: PathBuf::from("/tmp/nonexistent_eof_test.flag"),
            auth_ready: false,
        };

        assert!(transport.try_wait().is_none());

        // Simulate PTY reader reaching EOF before child process is reaped
        drop(out_tx);
        let mut buf = [0u8; 64];
        let n = transport.read_output(&mut buf).await.unwrap();
        assert_eq!(n, 0);
        assert!(transport.output_eof);

        // Must NOT fabricate exit code 0 while child has not exited
        assert!(transport.try_wait().is_none());
    }

    #[test]
    fn test_control_dir_guard_drop_and_disarm() {
        let dropped_dir = env::temp_dir().join(format!("is-guard-drop-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dropped_dir).unwrap();
        std::fs::write(dropped_dir.join("marker"), b"tmp").unwrap();

        let guard = ControlDirGuard::new(dropped_dir.clone());
        assert!(dropped_dir.exists());
        drop(guard);
        assert!(!dropped_dir.exists());

        let disarmed_dir = env::temp_dir().join(format!("is-guard-disarm-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&disarmed_dir).unwrap();

        let guard = ControlDirGuard::new(disarmed_dir.clone());
        let owned_path = guard.disarm();
        assert_eq!(owned_path, disarmed_dir);
        assert!(disarmed_dir.exists());

        std::fs::remove_dir_all(&disarmed_dir).unwrap();
    }

    #[test]
    fn test_ssh_connection_spec_normalize_ssh_uri() {
        let spec = SshConnectionSpec {
            destination: "ssh://user@host.example.com:2222".to_string(),
            port: None,
            identity: None,
            login_name: None,
            extra_args: Vec::new(),
            shell: None,
        };
        let (dest, normalized) = spec.normalize().unwrap();
        assert_eq!(dest.user(), Some("user"));
        assert_eq!(dest.host(), "host.example.com");
        assert_eq!(dest.port(), Some(2222));
        assert_eq!(normalized.destination, "user@host.example.com");
        assert_eq!(normalized.port, Some(2222));
    }
}
