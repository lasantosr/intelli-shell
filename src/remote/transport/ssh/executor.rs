use std::{path::PathBuf, time::Duration};

use async_trait::async_trait;
use color_eyre::eyre::Context;
use tokio_util::sync::CancellationToken;

use super::{SshConnectionSpec, args::build_multiplexed_ssh_args, session_err};
use crate::{
    errors::{AppError, Result, UserFacingError},
    remote::session::context::{CommandCapture, RemoteExecutor},
};

/// Executor implementation for background multiplexed commands over SSH.
#[derive(Clone, Debug)]
pub struct SshExecutor {
    pub spec: SshConnectionSpec,
    pub control_socket_path: PathBuf,
    pub timeout: Duration,
}

impl SshExecutor {
    pub fn new(spec: SshConnectionSpec, control_socket_path: PathBuf, timeout: Duration) -> Self {
        Self {
            spec,
            control_socket_path,
            timeout,
        }
    }

    /// Executes an isolated multiplexed command with captured status code and separated stdout/stderr output.
    pub async fn run_with_status(
        &self,
        command: &str,
        cancellation_token: CancellationToken,
    ) -> Result<(i32, String, String)> {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.stdin(std::process::Stdio::null());
        cmd.kill_on_drop(true);
        let args = build_multiplexed_ssh_args(&self.control_socket_path, &self.spec, command);
        cmd.args(&args);

        tokio::select! {
            _ = cancellation_token.cancelled() => {
                Err(session_err("Remote multiplexed command cancelled"))
            }
            res = tokio::time::timeout(self.timeout, cmd.output()) => {
                let output = res
                    .map_err(|_| {
                        session_err(format!(
                            "Remote multiplexed command timed out after {:?}",
                            self.timeout
                        ))
                    })?
                    .wrap_err("Failed to execute remote SSH multiplexed command")?;

                Ok(parse_multiplexed_output(output.status, &output.stdout, &output.stderr))
            }
        }
    }
}

#[async_trait]
impl RemoteExecutor for SshExecutor {
    async fn execute(&self, command: &str) -> Result<String> {
        let (status, stdout, stderr) = self.run_with_status(command, CancellationToken::new()).await?;
        if status == 0 {
            if !stderr.is_empty() {
                tracing::debug!("Remote multiplexed execute stderr on success (exit code 0): {stderr}");
            }
            Ok(stdout)
        } else {
            let output = combine_multiplexed_streams(stdout, stderr);
            Err(AppError::UserFacing(UserFacingError::RemoteSessionFailed(format!(
                "Remote command failed (exit code {status}): {output}"
            ))))
        }
    }

    async fn execute_capture(&self, command: &str, cancellation_token: CancellationToken) -> Result<CommandCapture> {
        let (status, stdout, stderr) = self.run_with_status(command, cancellation_token).await?;
        let output = combine_multiplexed_streams(stdout, stderr);
        Ok(CommandCapture { status, output })
    }
}

/// Returns `true` if a line is transport-specific diagnostic noise (e.g. host key warnings).
pub(crate) fn is_ssh_noise_line(line: &str) -> bool {
    line.starts_with("Warning: Permanently added")
}

/// Merges stdout and stderr streams for multiplexed remote commands cleanly.
pub(crate) fn combine_multiplexed_streams(stdout: String, stderr: String) -> String {
    if stdout.is_empty() {
        stderr
    } else if stderr.is_empty() {
        stdout
    } else {
        format!("{stdout}\n{stderr}")
    }
}

/// Parses raw command execution results into status code, stdout, and filtered stderr.
pub(crate) fn parse_multiplexed_output(
    status: std::process::ExitStatus,
    raw_stdout: &[u8],
    raw_stderr: &[u8],
) -> (i32, String, String) {
    let stdout = String::from_utf8_lossy(raw_stdout).to_string();
    let stderr = String::from_utf8_lossy(raw_stderr);
    let filtered_stderr = stderr
        .lines()
        .filter(|l| !is_ssh_noise_line(l))
        .collect::<Vec<_>>()
        .join("\n");
    let status_code = status.code().unwrap_or(if status.success() { 0 } else { 1 });
    (status_code, stdout, filtered_stderr)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    #[cfg(unix)]
    fn test_parse_multiplexed_output_clean_stdout_on_success() {
        let status = std::process::ExitStatus::from_raw(0);
        let raw_stdout = b"/home/user/project\n";
        let raw_stderr =
            b"Warning: Permanently added '127.0.0.1' (ED25519) to the list of known hosts.\nAuthorized uses only.\n";

        let (code, stdout, filtered_stderr) = parse_multiplexed_output(status, raw_stdout, raw_stderr);

        assert_eq!(code, 0);
        assert_eq!(stdout, "/home/user/project\n");
        assert_eq!(filtered_stderr, "Authorized uses only.");
        assert_eq!(
            combine_multiplexed_streams(stdout, filtered_stderr),
            "/home/user/project\n\nAuthorized uses only."
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_parse_multiplexed_output_failure() {
        let status = std::process::ExitStatus::from_raw(1 << 8);
        let raw_stdout = b"partial output";
        let raw_stderr = b"command not found: foobar\n";

        let (code, stdout, filtered_stderr) = parse_multiplexed_output(status, raw_stdout, raw_stderr);

        assert_eq!(code, 1);
        assert_eq!(stdout, "partial output");
        assert_eq!(filtered_stderr, "command not found: foobar");
    }

    #[test]
    fn test_is_ssh_noise_line() {
        assert!(is_ssh_noise_line(
            "Warning: Permanently added '127.0.0.1' (ED25519) to the list of known hosts."
        ));
        assert!(!is_ssh_noise_line("Permission denied (publickey)."));
        assert!(!is_ssh_noise_line(""));
    }

    #[test]
    fn test_combine_multiplexed_streams() {
        // Empty stderr
        assert_eq!(
            combine_multiplexed_streams("output\n".to_string(), String::new()),
            "output\n"
        );
        // Non-empty stderr merges both streams
        assert_eq!(
            combine_multiplexed_streams("output\n".to_string(), "debug info".to_string()),
            "output\n\ndebug info"
        );
        // Stdout only
        assert_eq!(
            combine_multiplexed_streams("failure output".to_string(), String::new()),
            "failure output"
        );
        // Stderr only
        assert_eq!(
            combine_multiplexed_streams(String::new(), "error msg".to_string()),
            "error msg"
        );
        // Both
        assert_eq!(
            combine_multiplexed_streams("part1".to_string(), "part2".to_string()),
            "part1\npart2"
        );
    }
}
