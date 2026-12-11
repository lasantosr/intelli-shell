mod common;

use common::{StandardShellConfig, TestSshServer, require_shell_or_skip, run_standard_shell_suite, with_timeout};

#[tokio::test]
async fn test_pwsh_suite() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("pwsh") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let config = StandardShellConfig::new("pwsh");
        run_standard_shell_suite(&server, &shell_path, &config).await?;

        let mut session = server.connect_session(Some(&shell_path)).await?;
        let result = session
            .execute("Write-Output 'hello from pwsh cmdlet'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(
            result.output.contains("hello from pwsh cmdlet"),
            "Expected 'hello from pwsh cmdlet' in output, got: {:?}",
            result.output
        );

        session
            .execute("Set-Location /tmp")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert!(session.context().cwd().contains("tmp"));

        // Bug 6: stale $LASTEXITCODE must not bleed into subsequent failing cmdlets
        let native_fail = session
            .execute("sh -c 'exit 42'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(native_fail.status, 42);

        let cmdlet_fail = session
            .execute("Get-Item /nonexistent_intelli_shell_path")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(
            cmdlet_fail.status, 1,
            "Cmdlet failure after native exit 42 should report exit code 1, not stale 42"
        );

        let ok_res = session
            .execute("Write-Output ok")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(ok_res.status, 0);

        let native_fail_again = session
            .execute("sh -c 'exit 42'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(native_fail_again.status, 42);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn pwsh_command_echo_is_stripped() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("pwsh") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let mut session = server.connect_session(Some(&shell_path)).await?;

        let res = session
            .execute("Write-Output \"hey\"")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res.status, 0);
        assert!(res.trailing_newline, "expected trailing_newline, got: {:?}", res.output);
        assert!(
            !res.output.contains("Write-Output"),
            "expected command echo stripped, got: {:?}",
            res.output
        );
        assert!(
            res.output.contains("hey"),
            "expected 'hey' in output, got: {:?}",
            res.output
        );

        let multi = session
            .execute("Write-Output first_line\nWrite-Output second_line")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(multi.status, 0);
        assert!(
            !multi.output.contains("FromBase64String") && !multi.output.contains("Write-Output"),
            "expected multiline command echo stripped, got: {:?}",
            multi.output
        );
        assert!(multi.output.contains("first_line") && multi.output.contains("second_line"));

        Ok(())
    })
    .await
}
