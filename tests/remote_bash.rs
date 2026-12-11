mod common;

use common::{StandardShellConfig, TestSshServer, require_shell_or_skip, run_standard_shell_suite, with_timeout};

#[tokio::test]
async fn test_bash_suite() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("bash") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let config = StandardShellConfig::new("bash");

        // 1. Parameterized standard shell suite
        run_standard_shell_suite(&server, &shell_path, &config).await?;

        // 2. Ctrl+C cancellation and recovery on a running command
        let mut session = server.connect_session(Some(&shell_path)).await?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            cancel_trigger.cancel();
        });
        let cancel_res = session
            .execute_with(
                "sleep 30",
                intelli_shell::remote::ExecOptions::new().with_cancellation(cancel),
            )
            .await;
        assert!(
            matches!(
                cancel_res,
                Err(intelli_shell::errors::AppError::UserFacing(
                    intelli_shell::errors::UserFacingError::RemoteSessionFailed(ref msg)
                )) if msg.contains("cancelled")
            ),
            "Expected sleep 30 to fail with Remote command cancelled, got: {cancel_res:?}"
        );

        let result = session
            .execute("echo 'recovered_after_ctrl_c'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("recovered_after_ctrl_c"));

        // 3. History purity
        session
            .execute("set -o history")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        session
            .execute("echo 'cmd_alpha'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        session
            .execute("echo 'cmd_beta'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        let result = session
            .execute("history")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("echo 'cmd_alpha'"));
        assert!(result.output.contains("echo 'cmd_beta'"));
        assert!(!result.output.contains("__POSIX_OK__"));
        assert!(!result.output.contains("133;D"));
        assert!(!result.output.contains("1337;CurrentDir"));
        assert!(!result.output.contains("INIT_SENTINEL"));

        // 4. PS1 override resilience
        let res_override = session
            .execute("export PS1='custom_bash_prompt> '")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_override.status, 0);

        let result = session
            .execute("echo 'still_working_after_ps1_override'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("still_working_after_ps1_override"));

        // 5. Prior entries preservation
        let hist_file = server.dir.path().join("test_history");
        std::fs::write(&hist_file, "echo 'prior_login_command'\n")?;

        let mut session = server.connect_session(Some(&shell_path)).await?;
        session
            .execute("set -o history")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        session
            .execute("echo 'new_session_command'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        let result = session
            .execute("history")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("prior_login_command"));
        assert!(result.output.contains("new_session_command"));
        assert!(!result.output.contains("__POSIX_OK__"));
        assert!(!result.output.contains("INIT_SENTINEL"));
        assert!(!result.output.contains("133;D"));

        // 6. Exit status preservation when a user PROMPT_COMMAND hook runs and exits 0
        session
            .execute("PROMPT_COMMAND=$'__intelli_shell_pre_prompt\\ntrue\\n__intelli_shell_prompt'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        let res_exit = session
            .execute("(exit 42)")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_exit.status, 42);

        Ok(())
    })
    .await
}
