#![allow(dead_code, unused_imports)]

use std::{net::TcpListener, path::PathBuf, process::Command, time::Duration};

use intelli_shell::remote::{Ready, RemoteSession};
use tempfile::TempDir;

/// Global cross-process and cross-thread lock for integration test SSH servers.
///
/// Running SSH integration tests concurrently across multiple test binaries and threads creates
/// significant resource contention:
/// - Multiple ephemeral `sshd` instances attempt to bind to loopback ports simultaneously, leading to port conflicts
///   and race conditions.
/// - Concurrently spawned shells, OpenSSH client/server processes, and PTY allocations compete for file descriptors,
///   subshell processes, and CPU time, resulting in latency spikes that delay SSH handshakes and prompt probes.
///
/// Holding an exclusive cross-process advisory lock (combined with an in-process mutex) ensures
/// that test SSH servers are initialized and executed serially across all threads and processes,
/// eliminating concurrency flakiness and port collisions.
static IN_PROCESS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(unix)]
struct CrossProcessLock {
    file: std::fs::File,
}

#[cfg(unix)]
impl CrossProcessLock {
    async fn acquire() -> color_eyre::Result<Self> {
        use std::os::unix::io::AsRawFd;

        let lock_path = std::env::temp_dir().join("intelli_shell_test_sshd.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let fd = file.as_raw_fd();
        loop {
            let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if ret == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            } else {
                color_eyre::eyre::bail!("Failed to acquire test sshd flock: {err}");
            }
        }
    }
}

#[cfg(unix)]
impl Drop for CrossProcessLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        let fd = self.file.as_raw_fd();
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
    }
}

/// A self-contained, temporary SSH server running on a dynamic unprivileged port.
/// Kills the `sshd` process and cleans up all temporary keys/configs on `Drop`.
pub struct TestSshServer {
    #[allow(dead_code)]
    pub dir: TempDir,
    #[allow(dead_code)]
    pub port: u16,
    #[allow(dead_code)]
    pub key_path: String,
    child: std::process::Child,
    #[allow(dead_code)]
    _thread_lock: tokio::sync::MutexGuard<'static, ()>,
    #[cfg(unix)]
    #[allow(dead_code)]
    _file_lock: CrossProcessLock,
}

static PORT_COUNTER: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

fn get_next_candidate_port() -> u16 {
    let pid = std::process::id();
    let start_salt = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0);
    // Allocate 1000 ports per process partition across unprivileged port range 20000..60000
    let process_partition = ((pid ^ start_salt) % 40) as u16;
    let base = 20000 + (process_partition * 1000);
    let offset = PORT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    base + (offset % 1000)
}

fn find_next_available_port() -> color_eyre::Result<u16> {
    // Single-use candidate draw: within a process, each candidate is drawn only once
    let candidate = get_next_candidate_port();
    if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)) {
        drop(listener);
        return Ok(candidate);
    }
    // Fallback: request dynamic ephemeral port from OS kernel
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn ensure_pty_fix_so() -> Option<PathBuf> {
    static PTY_FIX_INIT: std::sync::Once = std::sync::Once::new();
    let pid = std::process::id();
    let bin_dir = std::env::temp_dir().join("intelli_shell_test_bins");
    let pty_fix_so = bin_dir.join(format!("pty_fix_{pid}.so"));

    PTY_FIX_INIT.call_once(|| {
        let _ = std::fs::create_dir_all(&bin_dir);
        let pty_fix_c = bin_dir.join(format!("pty_fix_{pid}.c"));
        let pty_fix_so_tmp = bin_dir.join(format!("pty_fix_{pid}.so.tmp"));
        let c_code = "#define _GNU_SOURCE\n#include <unistd.h>\n#include <sys/types.h>\nint chown(const char *p, \
                      uid_t o, gid_t g) { return 0; }\nint fchown(int f, uid_t o, gid_t g) { return 0; }\nint \
                      fchownat(int d, const char *p, uid_t o, gid_t g, int fl) { return 0; }\n";
        let _ = std::fs::write(&pty_fix_c, c_code);
        let status = Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&pty_fix_so_tmp)
            .arg(&pty_fix_c)
            .status();
        if status.map(|s| s.success()).unwrap_or(false) {
            let _ = std::fs::rename(&pty_fix_so_tmp, &pty_fix_so);
        }
    });

    if pty_fix_so.exists() { Some(pty_fix_so) } else { None }
}

struct CachedKeys {
    host_key: PathBuf,
    client_key: PathBuf,
    authorized_keys: PathBuf,
}

async fn get_or_create_cached_keys() -> color_eyre::Result<CachedKeys> {
    let key_dir = std::env::temp_dir().join("intelli_shell_test_keys");
    tokio::fs::create_dir_all(&key_dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&key_dir, std::fs::Permissions::from_mode(0o700)).await;
    }

    let host_key = key_dir.join("ssh_host_ed25519_key");
    let client_key = key_dir.join("id_ed25519");
    let auth_keys = key_dir.join("authorized_keys");

    if !host_key.exists() || !client_key.exists() || !auth_keys.exists() {
        let status = tokio::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&host_key)
            .status()
            .await?;
        if !status.success() {
            color_eyre::eyre::bail!("Failed to generate cached host SSH key");
        }

        let status = tokio::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&client_key)
            .status()
            .await?;
        if !status.success() {
            color_eyre::eyre::bail!("Failed to generate cached client SSH key");
        }

        let pub_key_content = tokio::fs::read_to_string(key_dir.join("id_ed25519.pub")).await?;
        tokio::fs::write(&auth_keys, pub_key_content).await?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&host_key, std::fs::Permissions::from_mode(0o600)).await?;
            tokio::fs::set_permissions(&client_key, std::fs::Permissions::from_mode(0o600)).await?;
            tokio::fs::set_permissions(&auth_keys, std::fs::Permissions::from_mode(0o600)).await?;
        }
    }

    Ok(CachedKeys {
        host_key,
        client_key,
        authorized_keys: auth_keys,
    })
}

impl TestSshServer {
    pub async fn start() -> color_eyre::Result<Self> {
        Self::start_internal(false, None).await
    }

    #[allow(dead_code)]
    pub async fn start_with_motd(motd: &str) -> color_eyre::Result<Self> {
        Self::start_internal(true, Some(motd)).await
    }

    #[allow(dead_code)]
    pub async fn start_internal(print_motd: bool, motd_content: Option<&str>) -> color_eyre::Result<Self> {
        // Acquire in-process and cross-process locks first so that only one SSH server
        // lifecycle is initialized and executing at any given time.
        let thread_lock = IN_PROCESS_LOCK.lock().await;
        #[cfg(unix)]
        let file_lock = CrossProcessLock::acquire().await?;

        let dir = TempDir::new()?;
        let dir_path = dir.path();

        let host_key_path = dir_path.join("ssh_host_ed25519_key");
        let client_key_path = dir_path.join("id_ed25519");
        let authorized_keys_path = dir_path.join("authorized_keys");
        let config_path = dir_path.join("sshd_config");

        // 1. Copy pre-generated / cached host & client keys into isolated dir
        let cached = get_or_create_cached_keys().await?;
        tokio::fs::copy(&cached.host_key, &host_key_path).await?;
        tokio::fs::copy(&cached.client_key, &client_key_path).await?;
        tokio::fs::copy(&cached.authorized_keys, &authorized_keys_path).await?;

        if let Some(motd) = motd_content {
            let motd_file = dir_path.join("motd");
            tokio::fs::write(&motd_file, motd).await?;
            let cat_cmd = format!("cat {}\n", motd_file.display());
            let _ = tokio::fs::write(dir_path.join(".bashrc"), &cat_cmd).await;
            let _ = tokio::fs::write(dir_path.join(".profile"), &cat_cmd).await;
            let _ = tokio::fs::write(dir_path.join(".bash_profile"), &cat_cmd).await;
            let _ = tokio::fs::write(dir_path.join(".zshrc"), &cat_cmd).await;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&host_key_path, std::fs::Permissions::from_mode(0o600)).await?;
            tokio::fs::set_permissions(&client_key_path, std::fs::Permissions::from_mode(0o600)).await?;
            tokio::fs::set_permissions(&authorized_keys_path, std::fs::Permissions::from_mode(0o600)).await?;
        }

        // 2. If running unprivileged, build a process-unique LD_PRELOAD wrapper to avoid chown(/dev/pts) failure
        let pty_fix_so = ensure_pty_fix_so();

        let sshd_bin = resolve_sshd_binary()?;

        // 3. Retry loop for port allocation and sshd spawning
        let max_attempts = 5;
        let mut last_err = None;

        let test_hist_path = dir_path.join("test_history");
        tokio::fs::write(&test_hist_path, "").await?;
        if motd_content.is_none() {
            let _ = tokio::fs::write(dir_path.join(".zshrc"), "").await;
        }

        let xdg_data_path = dir_path.join("xdg_data");
        tokio::fs::create_dir_all(&xdg_data_path).await?;

        let xdg_config_path = dir_path.join("xdg_config");
        tokio::fs::create_dir_all(&xdg_config_path).await?;

        for _ in 1..=max_attempts {
            let port = find_next_available_port()?;

            // Write isolated sshd_config with fail-fast options:
            // Disable password and keyboard-interactive auth to prevent interactive PTY stalls
            let motd_setting = if print_motd { "yes" } else { "no" };
            let config_content = format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nUsePAM \
                 no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nLogLevel \
                 ERROR\nPrintMotd {motd_setting}\nPrintLastLog no\nX11Forwarding no\nPidFile {}\nSetEnv HOME={} \
                 HISTFILE={} XDG_DATA_HOME={} XDG_CONFIG_HOME={} ZDOTDIR={} POWERSHELL_TELEMETRY_OPTOUT=1 \
                 DOTNET_CLI_TELEMETRY_OPTOUT=1\n",
                host_key_path.display(),
                authorized_keys_path.display(),
                dir_path.join("sshd.pid").display(),
                dir_path.display(),
                test_hist_path.display(),
                xdg_data_path.display(),
                xdg_config_path.display(),
                dir_path.display()
            );
            tokio::fs::write(&config_path, config_content).await?;

            // Spawn sshd in background
            let mut cmd = std::process::Command::new(&sshd_bin);
            cmd.args(["-D", "-e", "-f"]).arg(&config_path);
            if let Some(ref so_path) = pty_fix_so {
                cmd.env("LD_PRELOAD", so_path);
            }
            let mut child = cmd.spawn()?;

            let pid_file = dir_path.join("sshd.pid");
            let expected_pid = child.id().to_string();

            // Wait up to 5 seconds for sshd port to accept connections, verifying child is still running and pid file
            // is written
            let mut ready = false;
            for _ in 0..250 {
                if let Ok(Some(status)) = child.try_wait() {
                    last_err = Some(format!("sshd exited prematurely with {status} on port {port}"));
                    break;
                }
                let pid_written = tokio::fs::read_to_string(&pid_file)
                    .await
                    .map(|p| p.trim() == expected_pid)
                    .unwrap_or(false);
                if pid_written
                    && tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok()
                    && matches!(child.try_wait(), Ok(None))
                {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            if ready {
                return Ok(Self {
                    dir,
                    port,
                    key_path: client_key_path.display().to_string(),
                    child,
                    _thread_lock: thread_lock,
                    #[cfg(unix)]
                    _file_lock: file_lock,
                });
            }

            // Cleanup failed child before next attempt
            let _ = child.kill();
            let _ = child.wait();
        }

        color_eyre::eyre::bail!(
            "Failed to start sshd after {max_attempts} attempts. Last error: {:?}",
            last_err
        );
    }

    /// Builds a customizable `SshConnectionSpec` targeting this test SSH server with standard test flags
    /// and optional shell override.
    pub fn build_ssh_spec(
        &self,
        shell_override: Option<&str>,
    ) -> color_eyre::Result<intelli_shell::remote::SshConnectionSpec> {
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        let extra_args = vec![
            "-o".to_string(),
            "StrictHostKeyChecking=no".to_string(),
            "-o".to_string(),
            "UserKnownHostsFile=/dev/null".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ConnectTimeout=5".to_string(),
            "-o".to_string(),
            "LogLevel=ERROR".to_string(),
        ];

        Ok(intelli_shell::remote::SshConnectionSpec {
            destination,
            port: Some(self.port),
            identity: Some(PathBuf::from(&self.key_path)),
            login_name: None,
            shell: shell_override.map(String::from),
            extra_args,
        })
    }

    /// Spawns a `RemoteSession` connected to this test SSH server with optional shell override
    pub async fn connect_session(&self, shell_override: Option<&str>) -> color_eyre::Result<RemoteSession<Ready>> {
        let spec = self.build_ssh_spec(shell_override)?;

        let session = intelli_shell::remote::connect_ssh_session_with_terminal(
            &spec,
            &intelli_shell::config::Config::default(),
            Box::new(intelli_shell::remote::HeadlessTerminal::new()),
        )
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        Ok(session)
    }
}

impl Drop for TestSshServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Discovers the path to the OpenSSH `sshd` server binary.
/// Checks standard system directories, Homebrew, and PATH before returning a helpful diagnostic error.
pub fn resolve_sshd_binary() -> color_eyre::Result<String> {
    let candidate_paths = [
        "/usr/sbin/sshd",
        "/sbin/sshd",
        "/usr/bin/sshd",
        "/usr/local/sbin/sshd",
        "/opt/homebrew/sbin/sshd",
    ];

    for candidate in candidate_paths {
        if std::path::Path::new(candidate).exists() {
            return Ok(candidate.to_string());
        }
    }

    if let Ok(out) = Command::new("which").arg("sshd").output()
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() && std::path::Path::new(&p).exists() {
            return Ok(p);
        }
    }

    color_eyre::eyre::bail!(
        "OpenSSH server ('sshd') binary not found! Integration tests require 'sshd' to be installed.\nInstall it with \
         your package manager:\n  - Debian/Ubuntu: sudo apt-get install openssh-server\n  - Fedora/RHEL:   sudo dnf \
         install openssh-server\n  - Arch Linux:    sudo pacman -S openssh\n  - macOS:         brew install openssh \
         (or verify built-in /usr/sbin/sshd)"
    )
}
