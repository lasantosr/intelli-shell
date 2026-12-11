mod common;

use std::process::Command;

use common::{TestSshServer, require_shell_or_skip, with_timeout};

#[tokio::test]
async fn test_ssh_session_default_integration() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let mut session = server.connect_session(None).await?;

        assert!(session.context().user().is_some_and(|u| !u.is_empty()));
        assert!(!session.context().host().is_empty());

        let result = session
            .execute("echo 'hello_ssh_integration'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("hello_ssh_integration"));

        let res_err = session
            .execute("ls /nonexistent_directory_intelli_shell_test")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_ne!(res_err.status, 0);

        session
            .execute("cd /tmp")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(session.context().cwd(), "/tmp");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_cli_command_binary() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        let bin_path = env!("CARGO_BIN_EXE_intelli-shell");
        let mut child = tokio::process::Command::new(bin_path)
            .env("XDG_DATA_HOME", server.dir.path())
            .env("XDG_CONFIG_HOME", server.dir.path())
            .args([
                "ssh",
                &destination,
                "-p",
                &server.port.to_string(),
                "-i",
                &server.key_path,
                "--",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "LogLevel=ERROR",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(b"echo 'hello_from_cli_binary'\nexit\n").await;
        }

        let output = child.wait_with_output().await?;
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success());
        assert!(stdout_str.contains("hello_from_cli_binary"));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_connection_failure() -> color_eyre::Result<()> {
    with_timeout(async {
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        let spec = intelli_shell::remote::SshConnectionSpec {
            destination,
            port: Some(1),
            identity: None,
            login_name: None,
            shell: None,
            extra_args: vec![
                "-o".to_string(),
                "StrictHostKeyChecking=no".to_string(),
                "-o".to_string(),
                "UserKnownHostsFile=/dev/null".to_string(),
                "-o".to_string(),
                "ConnectTimeout=1".to_string(),
                "-o".to_string(),
                "BatchMode=yes".to_string(),
                "-o".to_string(),
                "LogLevel=ERROR".to_string(),
            ],
        };

        let err =
            match intelli_shell::remote::connect_ssh_session(&spec, &intelli_shell::config::Config::default()).await {
                Ok(_) => panic!("Expected SSH connection failure"),
                Err(err) => err,
            };
        let err_string = match err {
            intelli_shell::errors::AppError::UserFacing(err) => err.to_string(),
            intelli_shell::errors::AppError::Unexpected(err) => format!("{err:?}"),
        };
        assert!(
            err_string.contains("Failed to connect") || err_string.contains("Connection refused"),
            "Unexpected error message: {err_string}"
        );
        assert!(
            !err_string.contains("remote shell is not POSIX-compatible"),
            "Connection failure should not report POSIX compatibility error: {err_string}"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_multiplexed_remote_command() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let mut session = server.connect_session(None).await?;

        // 1. Verify execute_command works via the ControlMaster socket
        let output = session
            .context()
            .execute_command("echo 'hello_multiplexed'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(output.trim(), "hello_multiplexed");

        // 2. Verify cwd tracking is respected in multiplexed command execution
        session
            .execute("cd /tmp")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        let pwd_output = session
            .context()
            .execute_command("pwd")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(pwd_output.trim(), "/tmp");

        // 3. Verify command failure produces an error
        let err_res = session
            .context()
            .execute_command("ls /nonexistent_path_intelli_shell_test")
            .await;
        assert!(err_res.is_err(), "Expected multiplexed command error for invalid path");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_rejects_unsupported_non_posix_shell() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let result = server.connect_session(Some("tcsh")).await;

        match result {
            Ok(_) => panic!("Expected connection with shell 'tcsh' to be rejected"),
            Err(err) => {
                let err_msg = format!("{err:?}");
                assert!(
                    err_msg.contains("Unsupported remote shell 'tcsh'"),
                    "Expected unsupported shell error message, got: {err_msg}"
                );
            }
        }

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_handshake_probe_fallback_rejects_non_posix() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;

        // Create an unlisted non-responsive shell script to bypass the static name blacklist
        // (e.g. "custom_disguised_shell") and exercise the runtime probe fallback.
        // Supported shells like fish are auto-detected by the runtime probe, so an unresponsive
        // dummy shell is used to simulate an unsupported shell such as tcsh/nu/elvish.
        let disguised_shell_path = server.dir.path().join("custom_disguised_shell");
        std::fs::write(&disguised_shell_path, "#!/bin/sh\nwhile read line; do :; done\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&disguised_shell_path, std::fs::Permissions::from_mode(0o755))?;
        }

        // 1. Static check passes because "custom_disguised_shell" is not recognized as fish by name
        assert!(intelli_shell::remote::is_posix_compatible_shell(
            "custom_disguised_shell"
        ));

        // 2. But spawn must fail during handshake when the unresponsive shell fails the POSIX probe
        let spec = server.build_ssh_spec(Some(&disguised_shell_path.to_string_lossy()))?;

        let res = intelli_shell::remote::connect_ssh_session(&spec, &intelli_shell::config::Config::default()).await;
        match res {
            Ok(_) => panic!("Expected handshake probe fallback to reject non-POSIX shell"),
            Err(err) => {
                let err_string = match err {
                    intelli_shell::errors::AppError::UserFacing(err) => err.to_string(),
                    intelli_shell::errors::AppError::Unexpected(err) => format!("{err:?}"),
                };
                assert!(
                    err_string.contains("POSIX initialization commands")
                        || err_string.contains("POSIX shell probe failed")
                        || err_string.contains("handshake timed out"),
                    "Expected probe fallback failure error, got: {err_string}"
                );
            }
        }

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_session_interactive_and_inline_commands() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let mut session = server.connect_session(Some("bash")).await?;

        // 1. Full-screen interactive application: vim
        let res_vim = session
            .execute("vim -n -c ':q'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_vim.status, 0);

        // 2. Regular non-interactive command
        let res_echo = session
            .execute("echo 'plain output'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_echo.status, 0);
        assert!(res_echo.output.contains("plain output"));

        // 3. Command exercising terminfo alternate screen: tput smcup / rmcup
        let res_tput = session
            .execute("TERM=xterm-256color sh -c 'tput smcup && echo \"inside_real_alternate_screen\" && tput rmcup'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_tput.status, 0);
        assert!(res_tput.output.contains("inside_real_alternate_screen"));

        // 4. Inline command with prompt without trailing newline (e.g. read / inline interactive prompt)
        let res_inline = session
            .execute("printf 'login: ' && echo 'admin'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_inline.status, 0);
        assert!(res_inline.output.contains("login: admin"));

        // 5. Exit status propagation on non-zero exit
        let res_fail = session
            .execute("sh -c 'exit 42'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_fail.status, 42);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_session_complex_commands_and_multiline() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("bash") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let mut session = server.connect_session(Some(&shell_path)).await?;

        // 1. Quoting and shell operators in echo
        let res1 = session
            .execute("echo 'single' && echo \"double; with & metacharacters\"")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res1.status, 0);
        assert!(res1.output.contains("single"));
        assert!(res1.output.contains("double; with & metacharacters"));

        // 2. Multiline output preservation
        let res2 = session
            .execute("printf 'line_one\\nline_two\\nline_three\\n'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res2.status, 0);
        let lines: Vec<&str> = res2.output.lines().collect();
        assert!(lines.iter().any(|l| l.contains("line_one")));
        assert!(lines.iter().any(|l| l.contains("line_two")));
        assert!(lines.iter().any(|l| l.contains("line_three")));

        // 3. Command with environment variables
        let res3 = session
            .execute("MY_FOO=xyz123 && echo \"val=$MY_FOO\"")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res3.status, 0);
        assert!(res3.output.contains("val=xyz123"));

        // 4. Empty output command
        let res4 = session
            .execute("true")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res4.status, 0);
        assert!(
            res4.output.trim().is_empty(),
            "Expected empty output for 'true', but got: {:?}",
            res4.output
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_motd_and_prompt_suppression() -> color_eyre::Result<()> {
    with_timeout(async {
        let motd_banner = "UNIQUE_TEST_MOTD_BANNER_12345";
        let server = TestSshServer::start_with_motd(motd_banner).await?;

        let spec = server.build_ssh_spec(None)?;

        let captured_output = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let terminal = Box::new(intelli_shell::remote::HeadlessTerminal::with_capture(
            captured_output.clone(),
        ));
        let session = intelli_shell::remote::spawn_ssh_session(&spec, terminal)
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        let mut ready_session = session
            .handshake()
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        ready_session
            .setup(&intelli_shell::config::Config::default())
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        // Verify MOTD was NOT written to the user-facing output stream
        let user_output = String::from_utf8_lossy(&captured_output.lock().await).to_string();
        assert!(
            !user_output.contains(motd_banner),
            "Expected MOTD to be suppressed, but found in output: {user_output:?}"
        );
        assert!(
            !user_output.contains("@127.0.0.1"),
            "Expected default remote shell prompt to be suppressed, but found: {user_output:?}"
        );

        // Verify session can execute commands cleanly
        let result = ready_session
            .execute("echo 'motd_suppressed_clean_repl'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("motd_suppressed_clean_repl"));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_auth_failure_clean_exit() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let invalid_key = server.dir.path().join("id_invalid");

        // Generate invalid key not in authorized_keys
        let status = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-f"])
            .arg(&invalid_key)
            .args(["-N", ""])
            .status()?;
        assert!(status.success());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&invalid_key, std::fs::Permissions::from_mode(0o600))?;
        }

        let mut spec = server.build_ssh_spec(None)?;
        spec.identity = Some(invalid_key);

        let start = std::time::Instant::now();
        let res = intelli_shell::remote::connect_ssh_session(&spec, &intelli_shell::config::Config::default()).await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "Authentication failure took {elapsed:?}, expected < 5s"
        );

        match res {
            Err(intelli_shell::errors::AppError::UserFacing(err)) => {
                let err_msg = err.to_string();
                assert!(
                    err_msg.to_lowercase().contains("permission denied")
                        || err_msg.to_lowercase().contains("failed to connect")
                        || err_msg.contains("status 255")
                        || err_msg.contains("exited"),
                    "Expected clean auth failure error, got: {err_msg}"
                );
            }
            other => panic!("Expected UserFacing error, got: {other:?}"),
        }

        Ok(())
    })
    .await
}

#[tokio::test]
#[cfg(unix)]
async fn test_ssh_control_socket_64_byte_tmpdir_multiplexing() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        // Build a 64-byte TMPDIR: 64 + 27 (/is-<16>/s.sock) + 17 (OpenSSH mux temp suffix) = 108 >= 108 (Linux
        // sun_path).
        let base_len = server.dir.path().as_os_str().len();
        let pad_len = 64usize.saturating_sub(base_len + 1);
        let tmp_64 = server.dir.path().join("t".repeat(pad_len));
        std::fs::create_dir_all(&tmp_64)?;
        assert_eq!(tmp_64.as_os_str().len(), 64);

        let bin_path = env!("CARGO_BIN_EXE_intelli-shell");
        let mut child = tokio::process::Command::new(bin_path)
            .env("XDG_DATA_HOME", server.dir.path())
            .env("XDG_CONFIG_HOME", server.dir.path())
            .env("TMPDIR", &tmp_64)
            .env_remove("XDG_RUNTIME_DIR")
            .args([
                "ssh",
                &destination,
                "-p",
                &server.port.to_string(),
                "-i",
                &server.key_path,
                "--",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "LogLevel=ERROR",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            // Trigger workspace discovery via `intelli-shell search -i`? No, `intelli-shell query` or `search` won't
            // run without TTY, wait: ssh itself prints `too long for Unix domain socket` on stderr!
            let _ = stdin.write_all(b"echo 'mux_ok'\nexit\n").await;
        }

        let output = child.wait_with_output().await?;
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr_str.contains("too long for Unix domain socket"),
            "OpenSSH ControlMaster socket failed due to sun_path length: {stderr_str}"
        );
        assert!(output.status.success());

        Ok(())
    })
    .await
}

#[tokio::test]
#[cfg(unix)]
async fn test_ssh_repl_hotkey_error_not_overwritten_by_next_prompt() -> color_eyre::Result<()> {
    use std::io::{Read, Write};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    with_timeout(async {
        let server = TestSshServer::start().await?;
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_intelli-shell"));
        cmd.env("XDG_DATA_HOME", server.dir.path());
        cmd.env("XDG_CONFIG_HOME", server.dir.path());
        cmd.env("TERM", "xterm-256color");
        cmd.args([
            "ssh",
            &destination,
            "-p",
            &server.port.to_string(),
            "-i",
            &server.key_path,
            "--",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "LogLevel=ERROR",
        ]);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        let mut writer = pair.master.take_writer().map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        // Drive PTY on a blocking thread: answer DSR (\x1b[6n) queries, trigger Ctrl+X (default fix hotkey) after
        // prompt 1, then exit.
        let pty_fut = tokio::task::spawn_blocking(move || -> color_eyre::Result<Vec<u8>> {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            let mut dsr_count = 0usize;
            let mut sent_hotkey = false;
            let mut sent_exit = false;

            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let prev_len = all.len();
                all.extend_from_slice(&buf[..n]);

                let saw_error = all.windows(7).any(|w| w == b"[Error]");
                // Check newly arrived bytes (with 3-byte overlap) for DSR queries (\x1b[6n)
                let search_start = prev_len.saturating_sub(3);
                let new_dsrs = all[search_start..].windows(4).filter(|w| *w == b"\x1b[6n").count();
                for _ in 0..new_dsrs {
                    dsr_count += 1;
                    // Before [Error] is printed (initial prompt + state_before_suspension), cursor is on row 1.
                    // After [Error] is printed on 1 line, cursor moved to row 2.
                    let cpr = if saw_error { b"\x1b[2;1R" } else { b"\x1b[1;1R" };
                    writer.write_all(cpr)?;
                    writer.flush()?;
                }

                // Wait for first prompt indicator ('$ ') before pressing Ctrl+X (\x18)
                if !sent_hotkey && dsr_count >= 1 && all.windows(2).any(|w| w == b"$ ") {
                    sent_hotkey = true;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    writer.write_all(b"\x18")?;
                    writer.flush()?;
                } else if sent_hotkey
                    && saw_error
                    && !sent_exit
                    && all[prev_len.saturating_sub(1)..].windows(2).any(|w| w == b"$ ")
                {
                    sent_exit = true;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    writer.write_all(b"exit\r")?;
                    writer.flush()?;
                }
            }
            Ok(all)
        });

        let pty_output = tokio::time::timeout(std::time::Duration::from_secs(15), pty_fut)
            .await
            .map_err(|_| {
                let _ = child.kill();
                color_eyre::eyre::eyre!("PTY test timed out after 15s")
            })???;

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || child.wait()),
        )
        .await
        .map_err(|_| color_eyre::eyre::eyre!("Waiting for child timed out"))???;
        assert!(status.success(), "intelli-shell ssh exited with {status:?}");

        let output_str = String::from_utf8_lossy(&pty_output);
        let err_pos = output_str
            .find("[Error]")
            .unwrap_or_else(|| panic!("Expected [Error] message after Alt+F, got:\n{output_str:?}"));
        let after_err = &output_str[err_pos..];
        assert!(
            !after_err.contains("\x1b[1;1H"),
            "Next prompt jumped back up to row 1 (\x1b[1;1H) and overwrote the [Error] line:\n{after_err:?}"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_host_key_verification_interactive_accept_and_reject() -> color_eyre::Result<()> {
    use std::io::{Read, Write};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    with_timeout(async {
        let server = TestSshServer::start().await?;
        let current_user = whoami::username()?;
        let destination = format!("{current_user}@127.0.0.1");

        // Case A: User answers "yes" to the OpenSSH host-key verification prompt -> key saved, session works
        let known_hosts_accept = server.dir.path().join("known_hosts_accept");
        std::fs::write(&known_hosts_accept, "")?;
        let known_hosts_accept_str = known_hosts_accept.to_string_lossy().into_owned();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_intelli-shell"));
        cmd.env("XDG_DATA_HOME", server.dir.path());
        cmd.env("XDG_CONFIG_HOME", server.dir.path());
        cmd.env("TERM", "xterm-256color");
        cmd.args([
            "ssh",
            &destination,
            "-p",
            &server.port.to_string(),
            "-i",
            &server.key_path,
            "--",
            "-o",
            &format!("UserKnownHostsFile={known_hosts_accept_str}"),
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
        ]);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        let mut writer = pair.master.take_writer().map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        let pty_fut = tokio::task::spawn_blocking(move || -> color_eyre::Result<Vec<u8>> {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            let mut answered_host_key = false;
            let mut sent_cmd = false;
            let mut sent_exit = false;

            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let prev_len = all.len();
                all.extend_from_slice(&buf[..n]);

                if !answered_host_key
                    && String::from_utf8_lossy(&all).contains("Are you sure you want to continue connecting")
                {
                    answered_host_key = true;
                    writer.write_all(b"yes\r")?;
                    writer.flush()?;
                }

                let search_start = prev_len.saturating_sub(3);
                let new_dsrs = all[search_start..].windows(4).filter(|w| *w == b"\x1b[6n").count();
                for _ in 0..new_dsrs {
                    writer.write_all(b"\x1b[1;1R")?;
                    writer.flush()?;
                }

                if answered_host_key && !sent_cmd && all.windows(2).any(|w| w == b"$ ") {
                    sent_cmd = true;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    writer.write_all(b"echo hostkey_verified_ok\r")?;
                    writer.flush()?;
                } else if sent_cmd
                    && !sent_exit
                    && String::from_utf8_lossy(&all).contains("hostkey_verified_ok")
                    && all[prev_len.saturating_sub(1)..].windows(2).any(|w| w == b"$ ")
                {
                    sent_exit = true;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    writer.write_all(b"exit\r")?;
                    writer.flush()?;
                }
            }
            Ok(all)
        });

        let pty_output = tokio::time::timeout(std::time::Duration::from_secs(15), pty_fut)
            .await
            .map_err(|_| {
                let _ = child.kill();
                color_eyre::eyre::eyre!("PTY host-key accept test timed out after 15s")
            })???;

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || child.wait()),
        )
        .await
        .map_err(|_| color_eyre::eyre::eyre!("Waiting for child timed out"))???;
        assert!(status.success(), "intelli-shell ssh exited with {status:?}");
        assert!(
            String::from_utf8_lossy(&pty_output).contains("hostkey_verified_ok"),
            "Expected command output after accepting host key"
        );
        let saved_hosts = std::fs::read_to_string(&known_hosts_accept)?;
        assert!(
            !saved_hosts.trim().is_empty(),
            "Expected accepted host key to be persisted to UserKnownHostsFile"
        );

        // Case B: User answers "no" -> connection fails cleanly with host key verification error
        let known_hosts_reject = server.dir.path().join("known_hosts_reject");
        std::fs::write(&known_hosts_reject, "")?;
        let known_hosts_reject_str = known_hosts_reject.to_string_lossy().into_owned();

        let pair_reject = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        let mut cmd_reject = CommandBuilder::new(env!("CARGO_BIN_EXE_intelli-shell"));
        cmd_reject.env("XDG_DATA_HOME", server.dir.path());
        cmd_reject.env("XDG_CONFIG_HOME", server.dir.path());
        cmd_reject.env("TERM", "xterm-256color");
        cmd_reject.args([
            "ssh",
            &destination,
            "-p",
            &server.port.to_string(),
            "-i",
            &server.key_path,
            "--",
            "-o",
            &format!("UserKnownHostsFile={known_hosts_reject_str}"),
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
        ]);

        let mut child_reject = pair_reject
            .slave
            .spawn_command(cmd_reject)
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        drop(pair_reject.slave);

        let mut reader_reject = pair_reject
            .master
            .try_clone_reader()
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;
        let mut writer_reject = pair_reject
            .master
            .take_writer()
            .map_err(|e| color_eyre::eyre::eyre!("{e}"))?;

        let pty_reject_fut = tokio::task::spawn_blocking(move || -> color_eyre::Result<Vec<u8>> {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            let mut answered = false;
            loop {
                let n = reader_reject.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
                if !answered && String::from_utf8_lossy(&all).contains("Are you sure you want to continue connecting") {
                    answered = true;
                    writer_reject.write_all(b"no\r")?;
                    writer_reject.flush()?;
                }
            }
            Ok(all)
        });

        let reject_output = tokio::time::timeout(std::time::Duration::from_secs(10), pty_reject_fut)
            .await
            .map_err(|_| {
                let _ = child_reject.kill();
                color_eyre::eyre::eyre!("PTY host-key reject test timed out after 10s")
            })???;

        let reject_status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || child_reject.wait()),
        )
        .await
        .map_err(|_| color_eyre::eyre::eyre!("Waiting for rejected child timed out"))???;
        assert!(
            !reject_status.success(),
            "Expected non-zero exit when rejecting host key"
        );
        assert!(
            String::from_utf8_lossy(&reject_output).contains("Host key verification failed"),
            "Expected host key verification failure message, got:\n{}",
            String::from_utf8_lossy(&reject_output)
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ssh_host_key_verification_headless_fails_fast() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let known_hosts = server.dir.path().join("known_hosts_headless");
        std::fs::write(&known_hosts, "")?;

        let mut spec = server.build_ssh_spec(None)?;
        spec.extra_args = vec![
            "-o".to_string(),
            format!("UserKnownHostsFile={}", known_hosts.display()),
            "-o".to_string(),
            "GlobalKnownHostsFile=/dev/null".to_string(),
            "-o".to_string(),
            "ConnectTimeout=5".to_string(),
        ];

        let started = std::time::Instant::now();
        let res = intelli_shell::remote::connect_ssh_session_with_terminal(
            &spec,
            &intelli_shell::config::Config::default(),
            Box::new(intelli_shell::remote::HeadlessTerminal::new()),
        )
        .await;

        let elapsed = started.elapsed();
        let err = res.expect_err("Headless session must fail when host key is unknown");
        let err_str = format!("{err:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "Expected fail-fast (<5s) instead of waiting for 30s timeout, took {elapsed:?}"
        );
        assert!(
            err_str.contains("Are you sure you want to continue connecting")
                || err_str.contains("Host key verification"),
            "Expected host key verification details in error, got: {err_str}"
        );

        Ok(())
    })
    .await
}
