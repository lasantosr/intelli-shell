use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::*;

#[test]
fn test_is_intelli_shell_command_detection() {
    assert!(is_intelli_shell_command("intelli-shell"));
    assert!(is_intelli_shell_command("  intelli-shell  "));
    assert!(is_intelli_shell_command("intelli-shell search"));
    assert!(is_intelli_shell_command("intelli-shell changelog"));
    assert!(is_intelli_shell_command("intelli-shell completion list"));
    assert!(is_intelli_shell_command("intelli-shell config -p"));
    assert!(is_intelli_shell_command("intelli-shell\tsearch"));

    assert!(!is_intelli_shell_command("ls"));
    assert!(!is_intelli_shell_command("ls -la"));
    assert!(!is_intelli_shell_command("git status"));
    assert!(!is_intelli_shell_command("cd /var/log"));
    assert!(!is_intelli_shell_command("echo intelli-shell"));
    assert!(!is_intelli_shell_command("intelli-shell-custom"));
}

#[test]
fn test_exit_and_logout_commands_recognized() {
    assert!(is_repl_exit_command("exit"));
    assert!(is_repl_exit_command("quit"));
    assert!(is_repl_exit_command("logout"));
    assert!(is_repl_exit_command("  logout  "));
    assert!(!is_repl_exit_command("login"));
    assert!(!is_repl_exit_command("ls"));
    assert!(!is_repl_exit_command(""));
}

#[tokio::test]
async fn test_read_non_terminal_line_multiline() {
    use std::io::Cursor;
    let data = b"cd /var\nls -la\npwd\r\n";
    let mut reader = tokio::io::BufReader::new(Cursor::new(data));

    let line1 = read_non_terminal_line(&mut reader).await.unwrap();
    assert_eq!(line1.as_deref(), Some("cd /var"));

    let line2 = read_non_terminal_line(&mut reader).await.unwrap();
    assert_eq!(line2.as_deref(), Some("ls -la"));

    let line3 = read_non_terminal_line(&mut reader).await.unwrap();
    assert_eq!(line3.as_deref(), Some("pwd"));

    let line4 = read_non_terminal_line(&mut reader).await.unwrap();
    assert_eq!(line4, None);
}

#[test]
fn test_leading_space_command_preservation() {
    assert_eq!(
        prepare_remote_command(" secret_command --flag"),
        Some(" secret_command --flag")
    );
    assert_eq!(prepare_remote_command("ls -la  "), Some("ls -la"));
    assert_eq!(prepare_remote_command("   "), None);
    assert_eq!(prepare_remote_command(""), None);
}

struct RecordingDispatcher {
    calls: Arc<Mutex<Vec<String>>>,
    outcome: LocalCommandOutcome,
}

#[async_trait]
impl LocalCommandDispatcher for RecordingDispatcher {
    async fn dispatch_subcommand(
        &self,
        trimmed_cmd: &str,
        _remote_ctx: Option<&RemoteContext>,
        _cancellation_token: CancellationToken,
    ) -> color_eyre::Result<LocalCommandOutcome> {
        self.calls.lock().unwrap().push(trimmed_cmd.to_string());
        Ok(self.outcome.clone())
    }

    async fn dispatch_hotkey(
        &self,
        _action: HotkeyAction,
        _user_buf: &str,
        _history: &[String],
        _remote_ctx: Option<&RemoteContext>,
        _cancellation_token: CancellationToken,
    ) -> color_eyre::Result<LocalCommandOutcome> {
        Ok(self.outcome.clone())
    }
}

#[tokio::test]
async fn test_repl_executes_remote_commands_and_exits_on_logout() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let executed_commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let executed_clone = executed_commands.clone();

    let transport = ScriptedTransport::responder(move |input| {
        let input_str = String::from_utf8_lossy(input).to_string();
        if let Ok(mut lock) = executed_clone.lock() {
            lock.push(input_str.clone());
        }

        if input_str.contains("cd /var/log") {
            b"\x1b]1337;CurrentDir=testnonce;/var/log\x07\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec()
        } else if input_str.contains("ls -la") {
            b"total 0\ndrwxr-xr-x 2 root root 4096 Oct 24 10:00 .\n\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec()
        } else {
            b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec()
        }
    });

    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_cwd("/home/testuser".to_string());
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let config = Config::default();

    let (output, stdout_buf, _stderr_buf) = ReplOutput::new_captured();
    let mut repl = RemoteRepl::new(session, config, true).with_output(output);

    let input_script = b"cd /var/log\nls -la\nlogout\n";
    let reader = tokio::io::BufReader::new(Cursor::new(input_script));
    let cancel = CancellationToken::new();

    let res = repl.run_with_reader(reader, cancel).await;
    assert!(res.is_ok());

    let executed = executed_commands.lock().unwrap();
    assert!(executed.iter().any(|cmd| cmd.contains("cd /var/log")));
    assert!(executed.iter().any(|cmd| cmd.contains("ls -la")));
    assert_eq!(repl.context().map(|c| c.cwd()), Some("/var/log"));

    let captured_stdout = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(captured_stdout.contains("total 0"));
}

#[tokio::test]
async fn test_repl_intercepts_local_subcommand_via_dispatcher() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let executed_commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let executed_clone = executed_commands.clone();

    let transport = ScriptedTransport::responder(move |input| {
        let input_str = String::from_utf8_lossy(input).to_string();
        if let Ok(mut lock) = executed_clone.lock() {
            lock.push(input_str.clone());
        }
        b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec()
    });

    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_cwd("/home/testuser".to_string());
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let config = Config::default();

    let dispatched = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = Arc::new(RecordingDispatcher {
        calls: dispatched.clone(),
        outcome: LocalCommandOutcome::Output {
            failed: false,
            stdout: Some("dispatched output".to_string()),
            stderr: None,
            fileout: None,
        },
    });

    let (output, stdout_buf, _stderr_buf) = ReplOutput::new_captured();
    let mut repl = RemoteRepl::new(session, config, true)
        .with_dispatcher(dispatcher)
        .with_output(output);

    let input_script = b"intelli-shell config -p\nexit\n";
    let reader = tokio::io::BufReader::new(Cursor::new(input_script));
    let cancel = CancellationToken::new();

    let res = repl.run_with_reader(reader, cancel).await;
    assert!(res.is_ok());

    let executed = executed_commands.lock().unwrap();
    assert!(!executed.iter().any(|cmd| cmd.contains("intelli-shell config -p")));

    let calls = dispatched.lock().unwrap();
    assert_eq!(calls.as_slice(), &["intelli-shell config -p"]);

    let captured_stdout = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(captured_stdout.contains("dispatched output"));
}

#[test]
fn test_loop_control_helpers() {
    assert!(!LoopControl::Continue.is_exit());
    assert!(LoopControl::Exit.is_exit());
}

#[tokio::test]
async fn test_repl_eof_captures_exit_to_output() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::canned(Vec::new());
    let mut context = RemoteContext::mock("user@host:22");
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context);
    let config = Config::default();

    let (output, stdout_buf, _stderr_buf) = ReplOutput::new_captured();
    let mut repl = RemoteRepl::new(session, config, true).with_output(output);

    let reader = tokio::io::BufReader::new(Cursor::new(b""));
    let cancel = CancellationToken::new();

    let res = repl.run_with_reader(reader, cancel).await;
    assert!(res.is_ok());

    let captured_stdout = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured_stdout.contains("exit\r\n"),
        "Expected exit\\r\\n captured on EOF, got: {captured_stdout:?}"
    );
}

#[tokio::test]
async fn test_repl_handles_transport_eof_during_execution() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport, transport::TransportExitStatus};

    let transport = ScriptedTransport::responder(|_input| Vec::new());
    let shared_exit = transport.exit_status.clone();
    let notify = transport.notify.clone();

    let mut context = RemoteContext::mock("user@host:22");
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testeofrepl");
    let config = Config::default();

    let (output, stdout_buf, stderr_buf) = ReplOutput::new_captured();
    let mut repl = RemoteRepl::new(session, config, true).with_output(output);

    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        if let Ok(mut lock) = shared_exit.lock() {
            *lock = Some(TransportExitStatus::new(1));
        }
        notify.notify_waiters();
    });

    let reader = tokio::io::BufReader::new(Cursor::new(b"crash_command\n"));
    let cancel = CancellationToken::new();

    let res = repl.run_with_reader(reader, cancel).await;
    assert!(res.is_ok());

    let captured_err = String::from_utf8(stderr_buf.lock().unwrap().clone()).unwrap();
    let captured_out = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured_err.contains("disconnected")
            || captured_out.contains("disconnected")
            || captured_err.contains("failed")
            || captured_err.contains("Error"),
        "Expected failure or disconnect message, got err: {captured_err:?}, out: {captured_out:?}"
    );
}

#[tokio::test]
async fn test_repl_resize_forwarding() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::canned(Vec::new());
    let last_resize = transport.last_resize.clone();

    let mut context = RemoteContext::mock("user@host:22");
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context);
    let config = Config::default();

    let mut repl = RemoteRepl::new(session, config, true);
    repl.session.as_mut().unwrap().resize(140, 50).unwrap();

    assert_eq!(*last_resize.lock().unwrap(), Some((140, 50)));
}

#[tokio::test]
async fn test_repl_exits_on_eof_without_explicit_exit_status() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::canned(b"closing\n".to_vec());
    let input_written = transport.input_written.clone();

    let mut context = RemoteContext::mock("user@host:22");
    context.set_remote_shell(Some(RemoteShell::Bash));

    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testeofnoexit");
    let config = Config::default();

    let (output, stdout_buf, stderr_buf) = ReplOutput::new_captured();
    let mut repl = RemoteRepl::new(session, config, true).with_output(output);

    let reader = tokio::io::BufReader::new(Cursor::new(b"kill -9 $$\nshould_not_run\n"));
    let cancel = CancellationToken::new();

    let res = repl.run_with_reader(reader, cancel).await;
    assert!(res.is_ok());
    assert!(!repl.session_alive());

    let written = String::from_utf8_lossy(&input_written.lock().unwrap()).to_string();
    assert!(written.contains("kill -9 $$"));
    assert!(
        !written.contains("should_not_run"),
        "REPL should exit after EOF disconnect without executing subsequent commands, got: {written:?}"
    );

    let captured_err = String::from_utf8(stderr_buf.lock().unwrap().clone()).unwrap();
    let captured_out = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured_err.contains("disconnected") || captured_out.contains("disconnected"),
        "Expected disconnect message, got err: {captured_err:?}, out: {captured_out:?}"
    );
}

struct CancellingDispatcher;

#[async_trait]
impl LocalCommandDispatcher for CancellingDispatcher {
    fn is_interactive_subcommand(&self, _trimmed_cmd: &str) -> bool {
        true
    }

    async fn dispatch_subcommand(
        &self,
        _trimmed_cmd: &str,
        _remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> color_eyre::Result<LocalCommandOutcome> {
        cancellation_token.cancel();
        Ok(LocalCommandOutcome::Output {
            failed: false,
            stdout: None,
            stderr: None,
            fileout: None,
        })
    }

    async fn dispatch_hotkey(
        &self,
        _action: HotkeyAction,
        _user_buf: &str,
        _history: &[String],
        _remote_ctx: Option<&RemoteContext>,
        cancellation_token: CancellationToken,
    ) -> color_eyre::Result<LocalCommandOutcome> {
        cancellation_token.cancel();
        Ok(LocalCommandOutcome::Output {
            failed: false,
            stdout: None,
            stderr: None,
            fileout: None,
        })
    }
}

#[tokio::test]
async fn test_repl_child_cancellation_does_not_exit_session() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let executed_commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let executed_clone = executed_commands.clone();
    let transport = ScriptedTransport::responder(move |input| {
        let input_str = String::from_utf8_lossy(input).to_string();
        if let Ok(mut lock) = executed_clone.lock() {
            lock.push(input_str);
        }
        b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec()
    });

    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let config = Config::default();

    let mut repl = RemoteRepl::new(session, config, true)
        .with_dispatcher(Arc::new(CancellingDispatcher))
        .with_output(ReplOutput::new_captured().0);

    let cancel = CancellationToken::new();

    // Simulate hotkey TUI cancellation via child token
    let ctrl = repl.handle_hotkey_action("search", "ls", "$ ", &cancel).await.unwrap();
    assert!(!ctrl.is_exit());
    assert!(
        !cancel.is_cancelled(),
        "Root REPL token must not be cancelled when hotkey child token is cancelled"
    );

    // Simulate subcommand cancellation followed by a normal remote command
    let input = b"intelli-shell search -i\necho still_alive\nexit\n";
    let reader = tokio::io::BufReader::new(Cursor::new(input));
    repl.run_with_reader(reader, cancel.clone()).await.unwrap();

    assert!(
        !cancel.is_cancelled(),
        "Root REPL token must not be cancelled when subcommand child token is cancelled"
    );
    let executed = executed_commands.lock().unwrap().join("");
    assert!(
        executed.contains("echo still_alive"),
        "REPL should continue executing commands after child cancellation, got: {executed:?}"
    );
}

#[tokio::test]
async fn test_repl_non_interactive_subcommand_does_not_stuff_fileout_into_buffer() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let (output, _stdout_buf, stderr_buf) = ReplOutput::new_captured();

    let mut repl = RemoteRepl::new(session, Config::default(), true).with_output(output);
    repl.line_editor = Some(Reedline::create());

    let cancel = CancellationToken::new();
    let outcome = LocalCommandOutcome::Output {
        failed: false,
        stdout: None,
        stderr: Some("Bookmark saved".to_string()),
        fileout: Some("echo hello".to_string()),
    };

    repl.apply_local_outcome(
        Ok(outcome.clone()),
        CommandOrigin::LocalSubcommand,
        false,
        "$ ",
        "",
        &cancel,
    )
    .await
    .unwrap();

    assert_eq!(
        repl.line_editor.as_ref().unwrap().current_buffer_contents(),
        "",
        "Non-interactive subcommand must not stuff fileout into Reedline buffer"
    );
    let captured_err = String::from_utf8(stderr_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured_err.contains("Bookmark saved"),
        "Expected confirmation message on stderr, got: {captured_err:?}"
    );

    // Interactive subcommand with fileout SHOULD populate the Reedline buffer
    repl.apply_local_outcome(Ok(outcome), CommandOrigin::LocalSubcommand, true, "$ ", "", &cancel)
        .await
        .unwrap();
    assert_eq!(
        repl.line_editor.as_ref().unwrap().current_buffer_contents(),
        "echo hello"
    );
}

#[tokio::test]
async fn test_repl_non_interactive_replace_prints_stdout_even_with_fileout() {
    use std::io::Cursor;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let (output, stdout_buf, _stderr_buf) = ReplOutput::new_captured();

    let dispatcher = RecordingDispatcher {
        calls: Arc::new(Mutex::new(Vec::new())),
        outcome: LocalCommandOutcome::Output {
            failed: false,
            stdout: Some("echo world".to_string()),
            stderr: None,
            fileout: Some("echo world".to_string()),
        },
    };

    let mut repl = RemoteRepl::new(session, Config::default(), true)
        .with_dispatcher(Arc::new(dispatcher))
        .with_output(output);

    let input = b"intelli-shell replace \"echo {{v}}\" -e v=world\nexit\n";
    let reader = tokio::io::BufReader::new(Cursor::new(input));
    repl.run_with_reader(reader, CancellationToken::new()).await.unwrap();

    let captured_out = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured_out.contains("echo world"),
        "Expected stdout output 'echo world' in non-TTY mode, got: {captured_out:?}"
    );
}

#[tokio::test]
async fn test_repl_local_subcommand_prints_stderr_before_stdout() {
    use std::io::Write;

    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    struct TaggedWriter {
        tag: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Write for TaggedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let text = String::from_utf8_lossy(buf).to_string();
            if !text.is_empty() {
                self.log.lock().unwrap().push(format!("{}:{text}", self.tag));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");

    let log = Arc::new(Mutex::new(Vec::new()));
    let output = ReplOutput::from_writers(
        Box::new(TaggedWriter {
            tag: "stdout",
            log: log.clone(),
        }),
        Box::new(TaggedWriter {
            tag: "stderr",
            log: log.clone(),
        }),
    );

    let mut repl = RemoteRepl::new(session, Config::default(), true).with_output(output);
    let cancel = CancellationToken::new();

    let outcome = LocalCommandOutcome::Output {
        failed: false,
        stdout: Some("git commit".to_string()),
        stderr: Some("🧠 IntelliShell Diagnosis\nSuggested Command 👉".to_string()),
        fileout: Some("git commit".to_string()),
    };

    repl.apply_local_outcome(Ok(outcome), CommandOrigin::LocalSubcommand, false, "$ ", "", &cancel)
        .await
        .unwrap();

    let combined = log.lock().unwrap().join("");
    let stderr_pos = combined
        .find("stderr:🧠 IntelliShell Diagnosis")
        .expect("Expected stderr diagnosis in output");
    let stdout_pos = combined
        .find("stdout:git commit")
        .expect("Expected stdout suggested command in output");
    assert!(
        stderr_pos < stdout_pos,
        "Expected stderr to be printed before stdout, got: {combined:?}"
    );
}

#[tokio::test]
async fn test_repl_fix_hotkey_terminal_lifecycle_avoids_ghost_prompt_and_post_clear() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    struct FixedOutcomeDispatcher {
        outcome: Result<LocalCommandOutcome, &'static str>,
    }

    #[async_trait]
    impl LocalCommandDispatcher for FixedOutcomeDispatcher {
        async fn dispatch_subcommand(
            &self,
            _trimmed_cmd: &str,
            _remote_ctx: Option<&RemoteContext>,
            _cancellation_token: CancellationToken,
        ) -> color_eyre::Result<LocalCommandOutcome> {
            unreachable!()
        }

        async fn dispatch_hotkey(
            &self,
            _action: HotkeyAction,
            _user_buf: &str,
            _history: &[String],
            _remote_ctx: Option<&RemoteContext>,
            _cancellation_token: CancellationToken,
        ) -> color_eyre::Result<LocalCommandOutcome> {
            match &self.outcome {
                Ok(out) => Ok(out.clone()),
                Err(msg) => Err(color_eyre::eyre::eyre!(*msg)),
            }
        }
    }

    struct FixCase {
        label: &'static str,
        outcome: Result<LocalCommandOutcome, &'static str>,
        expected_buf: &'static str,
        expected_err: Option<&'static str>,
    }

    let prompts = ["user@host:~$ ", "[bash] user@host:~\n> "];
    let cases = [
        FixCase {
            label: "diagnosis with fix",
            outcome: Ok(LocalCommandOutcome::Output {
                failed: false,
                stdout: Some("git commit".to_string()),
                stderr: Some("Diagnosis\nSuggested Command 👉".to_string()),
                fileout: Some("git commit".to_string()),
            }),
            expected_buf: "git commit",
            expected_err: Some("Suggested Command 👉"),
        },
        FixCase {
            label: "early error",
            outcome: Ok(LocalCommandOutcome::Output {
                failed: true,
                stdout: None,
                stderr: Some("[Error] AI is disabled".to_string()),
                fileout: None,
            }),
            expected_buf: "git comit",
            expected_err: Some("[Error] AI is disabled"),
        },
        FixCase {
            label: "command succeeded nothing to fix",
            outcome: Ok(LocalCommandOutcome::Output {
                failed: false,
                stdout: None,
                stderr: None,
                fileout: None,
            }),
            expected_buf: "git comit",
            expected_err: None,
        },
        FixCase {
            label: "unexpected error",
            outcome: Err("boom"),
            expected_buf: "git comit",
            expected_err: Some("boom"),
        },
    ];

    for prompt in prompts {
        let mut expected_clear = Vec::new();
        editor::clear_prompt_area(&mut expected_clear, prompt);

        for FixCase {
            label,
            outcome,
            expected_buf,
            expected_err,
        } in &cases
        {
            let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
            let mut context = RemoteContext::mock("testuser@testhost:22");
            context.set_remote_shell(Some(RemoteShell::Bash));
            let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
            let (output, stdout_buf, stderr_buf) = ReplOutput::new_captured();

            let mut repl = RemoteRepl::new(session, Config::default(), true)
                .with_dispatcher(Arc::new(FixedOutcomeDispatcher {
                    outcome: outcome.clone(),
                }))
                .with_output(output);
            repl.line_editor = Some(Reedline::create());

            let ctrl = repl
                .handle_hotkey_action("fix", "git comit", prompt, &CancellationToken::new())
                .await
                .unwrap();
            assert!(!ctrl.is_exit());

            let stdout_bytes = stdout_buf.lock().unwrap().clone();
            assert_eq!(
                stdout_bytes, expected_clear,
                "Fix hotkey ({label}, prompt={prompt:?}) should only clear prompt area once before dispatch without \
                 printing a ghost prompt or clearing after dispatch"
            );

            assert_eq!(
                repl.line_editor.as_ref().unwrap().current_buffer_contents(),
                *expected_buf,
                "Unexpected buffer contents for fix hotkey ({label})"
            );

            let err_str = String::from_utf8(stderr_buf.lock().unwrap().clone()).unwrap();
            match expected_err {
                Some(substr) => assert!(
                    err_str.contains(substr),
                    "Expected {substr:?} in stderr for fix hotkey ({label}), got: {err_str:?}"
                ),
                None => assert!(
                    err_str.is_empty(),
                    "Expected empty stderr for fix hotkey ({label}), got: {err_str:?}"
                ),
            }
        }
    }
}

#[tokio::test]
async fn test_repl_interactive_hotkey_prints_prompt_before_and_clears_after() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let (output, stdout_buf, _stderr_buf) = ReplOutput::new_captured();

    let mut repl = RemoteRepl::new(session, Config::default(), true)
        .with_dispatcher(Arc::new(RecordingDispatcher {
            calls: Arc::new(Mutex::new(Vec::new())),
            outcome: LocalCommandOutcome::Output {
                failed: false,
                stdout: Some("ls -la".to_string()),
                stderr: None,
                fileout: Some("ls -la".to_string()),
            },
        }))
        .with_output(output);
    repl.line_editor = Some(Reedline::create());

    let prompt = "[bash] user@host:~\n> ";
    repl.handle_hotkey_action("search", "", prompt, &CancellationToken::new())
        .await
        .unwrap();

    let mut expected = Vec::new();
    editor::print_prompt_and_command(&mut expected, prompt, None);
    editor::clear_prompt_area(&mut expected, prompt);

    assert_eq!(stdout_buf.lock().unwrap().as_slice(), expected.as_slice());
    assert_eq!(repl.line_editor.as_ref().unwrap().current_buffer_contents(), "ls -la");
}

#[tokio::test]
async fn test_repl_hotkey_execute_user_facing_error_clears_stale_buffer() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    // Transport stays alive and returns nothing so cancelled execute_with returns UserFacing error
    let transport = ScriptedTransport::responder(|_| Vec::new());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");
    let (output, _stdout_buf, stderr_buf) = ReplOutput::new_captured();

    let mut repl = RemoteRepl::new(session, Config::default(), true).with_output(output);
    let mut editor = Reedline::create();
    editor.run_edit_commands(&[EditCommand::InsertString("draft text".to_string())]);
    repl.line_editor = Some(editor);

    let cancel = CancellationToken::new();
    cancel.cancel();

    let ctrl = repl
        .execute_remote_and_record("sleep 60", CommandOrigin::HotkeyTui, &cancel)
        .await
        .unwrap();
    assert!(!ctrl.is_exit());
    assert!(
        String::from_utf8_lossy(&stderr_buf.lock().unwrap()).contains("cancelled"),
        "Expected cancellation error in stderr"
    );
    assert_eq!(
        repl.line_editor.as_ref().unwrap().current_buffer_contents(),
        "",
        "Stale draft buffer must be cleared even when HotkeyTui command fails with UserFacing error"
    );
}

#[tokio::test]
async fn test_repl_non_terminal_reader_exits_on_cancellation_token() {
    use crate::remote::{RemoteShell, testing::ScriptedTransport};

    let transport = ScriptedTransport::responder(|_| b"\x1b]1337;IntelliShellDone=testnonce;0\x07".to_vec());
    let mut context = RemoteContext::mock("testuser@testhost:22");
    context.set_remote_shell(Some(RemoteShell::Bash));
    let session = RemoteSession::ready_from_transport(Box::new(transport), context).with_nonce("testnonce");

    let mut repl = RemoteRepl::new(session, Config::default(), true).with_output(ReplOutput::new_captured().0);
    let (_writer, reader) = tokio::io::duplex(64);
    let buf_reader = tokio::io::BufReader::new(reader);

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let res = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        repl.run_with_reader(buf_reader, cancel),
    )
    .await
    .expect("Non-terminal REPL loop should exit promptly when cancellation_token is cancelled");
    res.unwrap();
}
