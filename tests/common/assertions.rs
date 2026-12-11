#![allow(dead_code, unused_imports)]

use intelli_shell::remote::{Ready, RemoteSession};

/// Asserts that the remote session initialized correctly with non-empty user, host, cwd,
/// and that its identified shell matches one of the expected names.
pub fn assert_session_init(session: &RemoteSession<Ready>, expected_shell_names: &[&str]) {
    assert!(
        session.context().user().is_some_and(|u| !u.is_empty()),
        "User should not be empty"
    );
    assert!(!session.context().host().is_empty(), "Host should not be empty");
    assert!(!session.context().cwd().is_empty(), "Cwd should not be empty");

    let shell_name = session.context().remote_shell().map(|s| s.name()).unwrap_or_default();

    assert!(
        expected_shell_names.contains(&shell_name),
        "Remote shell '{shell_name}' does not match any expected shell in {expected_shell_names:?}"
    );
}

/// Executes a raw echo command and asserts success, presence of expected output,
/// and that no OSC 133 sequences or ghost sentinels leaked into stdout.
pub async fn assert_raw_command_execution(session: &mut RemoteSession<Ready>, label: &str) -> color_eyre::Result<()> {
    let res = session
        .execute(&format!("echo 'hello from {label}'"))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

    assert_eq!(res.status, 0);
    assert!(
        res.output.contains(&format!("hello from {label}")),
        "Expected 'hello from {label}' in output, got: {:?}",
        res.output
    );
    assert!(
        !res.output.contains("\x1b]133;"),
        "Output contains leaked OSC 133 sequence: {:?}",
        res.output
    );
    assert!(
        !res.output.contains("__POSIX_OK__"),
        "Output contains leaked __POSIX_OK__ probe: {:?}",
        res.output
    );
    assert!(
        !res.output.contains("__SENTINEL__"),
        "Output contains leaked __SENTINEL__: {:?}",
        res.output
    );

    Ok(())
}

/// Verifies exit code propagation across success (0), a custom exit code (42),
/// and a non-existent command (non-zero / 127).
pub async fn assert_exit_code_propagation(
    session: &mut RemoteSession<Ready>,
    exit_42_cmd: &str,
) -> color_eyre::Result<()> {
    // 1. Success exit code (0)
    let res_zero = session
        .execute("true")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res_zero.status, 0);

    // 2. Specific non-zero exit code (42)
    let res_custom = session
        .execute(exit_42_cmd)
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res_custom.status, 42);

    // 3. Command failure exit code (non-zero / 127 for command not found)
    let res_not_found = session
        .execute("nonexistent_command_intelli_test")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_ne!(res_not_found.status, 0);

    Ok(())
}

/// Verifies cwd tracking across directory changes (`cd /tmp` and `cd /var`).
pub async fn assert_cwd_tracking(session: &mut RemoteSession<Ready>) -> color_eyre::Result<()> {
    session
        .execute("cd /tmp")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert!(
        session.context().cwd() == "/tmp" || session.context().cwd().contains("tmp"),
        "Expected cwd to be or contain '/tmp', got: {}",
        session.context().cwd()
    );

    session
        .execute("cd /var")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert!(
        session.context().cwd() == "/var" || session.context().cwd().contains("var"),
        "Expected cwd to be or contain '/var', got: {}",
        session.context().cwd()
    );

    Ok(())
}

/// Verifies SIGINT cancellation of a running command and clean recovery for subsequent commands.
pub async fn assert_sigint_cancellation(session: &mut RemoteSession<Ready>, label: &str) -> color_eyre::Result<()> {
    // 1. Command receiving SIGINT reports status 130
    let res_sigint = session
        .execute("sh -c 'kill -INT $$'")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res_sigint.status, 130);

    // 2. Subsequent command executes normally
    let res_after = session
        .execute(&format!("echo 'recovered_after_{label}_sigint'"))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res_after.status, 0);
    assert!(
        res_after.output.contains(&format!("recovered_after_{label}_sigint")),
        "Expected recovery message in output, got: {:?}",
        res_after.output
    );

    Ok(())
}

/// Verifies multiline multi-statement commands execute atomically without desynchronizing subsequent commands.
pub async fn assert_multiline_execution(session: &mut RemoteSession<Ready>) -> color_eyre::Result<()> {
    let res = session
        .execute("echo LINE_1\necho LINE_2")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res.status, 0);
    assert!(res.output.contains("LINE_1"), "Missing LINE_1 in {:?}", res.output);
    assert!(res.output.contains("LINE_2"), "Missing LINE_2 in {:?}", res.output);

    let after = session
        .execute("echo AFTER_MULTI")
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(after.status, 0);
    assert!(
        after.output.contains("AFTER_MULTI"),
        "Missing AFTER_MULTI in {:?}",
        after.output
    );
    assert!(
        !after.output.contains("LINE_2"),
        "LINE_2 leaked into subsequent command output: {:?}",
        after.output
    );

    Ok(())
}

/// Configuration for the parameterized standard shell test suite.
#[derive(Clone, Debug)]
pub struct StandardShellConfig<'a> {
    pub shell_name: &'a str,
    pub expected_shell_names: &'a [&'a str],
    pub exit_42_cmd: &'a str,
    pub test_sigint: bool,
}

impl<'a> StandardShellConfig<'a> {
    pub fn new(shell_name: &'a str) -> Self {
        let (expected_shell_names, exit_42_cmd, test_sigint): (&'static [&'static str], &'static str, bool) =
            match shell_name {
                "bash" => (&["bash"], "sh -c 'exit 42'", true),
                "zsh" => (&["zsh"], "sh -c 'exit 42'", true),
                "fish" => (&["fish"], "fish -c 'exit 42'", true),
                "dash" => (&["dash", "sh"], "sh -c 'exit 42'", true),
                "ash" => (&["ash", "sh", "busybox"], "sh -c 'exit 42'", true),
                "pwsh" => (&["pwsh", "powershell"], "pwsh -Command 'exit 42'", false),
                other => panic!("Unknown shell: {other}"),
            };
        Self {
            shell_name,
            expected_shell_names,
            exit_42_cmd,
            test_sigint,
        }
    }
}

/// Executes the full parameterized suite of standard shell integration tests against a shared server instance.
pub async fn run_standard_shell_suite(
    server: &super::sshd::TestSshServer,
    shell_path: &str,
    config: &StandardShellConfig<'_>,
) -> color_eyre::Result<()> {
    let mut session = server.connect_session(Some(shell_path)).await?;
    assert_session_init(&session, config.expected_shell_names);
    assert_raw_command_execution(&mut session, config.shell_name).await?;
    assert_exit_code_propagation(&mut session, config.exit_42_cmd).await?;
    assert_cwd_tracking(&mut session).await?;
    assert_multiline_execution(&mut session).await?;
    if config.test_sigint {
        assert_sigint_cancellation(&mut session, config.shell_name).await?;
    }
    Ok(())
}

/// Verifies history purity and PS1 override resilience for minimal POSIX shells (e.g. `ash`, `dash`).
pub async fn assert_posix_history_and_ps1_resilience(
    server: &super::sshd::TestSshServer,
    shell_path: &str,
    shell_name: &str,
) -> color_eyre::Result<()> {
    let mut session = server.connect_session(Some(shell_path)).await?;
    let res1 = session
        .execute(&format!("echo '{shell_name}_cmd_alpha'"))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res1.status, 0);
    assert!(res1.output.contains(&format!("{shell_name}_cmd_alpha")));
    assert!(!res1.output.contains("__POSIX_OK__"));
    assert!(!res1.output.contains("133;D"));

    let res2 = session
        .execute(&format!("echo '{shell_name}_cmd_beta'"))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res2.status, 0);
    assert!(res2.output.contains(&format!("{shell_name}_cmd_beta")));
    assert!(!res2.output.contains("__POSIX_OK__"));
    assert!(!res2.output.contains("133;D"));

    let nonce = session.nonce().to_string();
    let res_override = session
        .execute(&format!(
            "PS1='{shell_name}_custom> $(__e=$?; stty -echo 2>/dev/null; printf \
             \"\\033]1337;CurrentDir=%s\\007\\033]1337;IntelliShellDone={nonce};%d\\007\\033]133;D;%d\\007\" \"$PWD\" \
             \"$__e\" \"$__e\")'",
        ))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res_override.status, 0);

    let res = session
        .execute(&format!("echo 'after_{shell_name}_ps1_override'"))
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
    assert_eq!(res.status, 0);
    assert!(res.output.contains(&format!("after_{shell_name}_ps1_override")));

    Ok(())
}
