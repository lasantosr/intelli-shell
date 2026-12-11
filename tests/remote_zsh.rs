mod common;

use common::{StandardShellConfig, TestSshServer, require_shell_or_skip, run_standard_shell_suite, with_timeout};

#[tokio::test]
async fn test_zsh_suite() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("zsh") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let config = StandardShellConfig::new("zsh");

        // 1. Parameterized standard shell suite
        run_standard_shell_suite(&server, &shell_path, &config).await?;

        // 2. History purity
        let mut session = server.connect_session(Some(&shell_path)).await?;
        session
            .execute("echo 'cmd_zsh_alpha'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        session
            .execute("echo 'cmd_zsh_beta'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        let result = session
            .execute("fc -l -10")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);

        assert!(result.output.contains("echo 'cmd_zsh_alpha'"));
        assert!(result.output.contains("echo 'cmd_zsh_beta'"));
        assert!(!result.output.contains("__POSIX_OK__"));
        assert!(!result.output.contains("133;D"));
        assert!(!result.output.contains("1337;CurrentDir"));
        assert!(!result.output.contains("INIT_SENTINEL"));

        // 3. Prompt override resilience
        let res_override = session
            .execute("PROMPT='custom_zsh_prompt> '")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_override.status, 0);

        let result = session
            .execute("echo 'still_working_after_zsh_prompt_override'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("still_working_after_zsh_prompt_override"));

        // 4. Prior history preservation
        let hist_file = server.dir.path().join("test_history");
        std::fs::write(&hist_file, ": 1000000000:0;echo 'zsh_prior_login_command'\n")?;

        let mut session = server.connect_session(Some(&shell_path)).await?;
        session
            .execute("echo 'zsh_new_session_command'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        let result = session
            .execute("fc -l -10")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);

        assert!(result.output.contains("zsh_prior_login_command"));
        assert!(result.output.contains("zsh_new_session_command"));
        assert!(!result.output.contains("__POSIX_OK__"));
        assert!(!result.output.contains("INIT_SENTINEL"));
        assert!(!result.output.contains("133;D"));

        // 5. Zsh with `setopt NO_UNSET` (`set -u`) and unset `precmd_functions`
        std::fs::write(
            server.dir.path().join(".zshrc"),
            "setopt NO_UNSET\nunset precmd_functions\n",
        )?;
        let mut nounset_session = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.connect_session(Some(&shell_path)),
        )
        .await
        .map_err(|_| color_eyre::eyre::eyre!("connect_session timed out under setopt NO_UNSET"))??;
        let nounset_res = nounset_session
            .execute("echo 'zsh_nounset_ok'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(nounset_res.status, 0);
        assert!(nounset_res.output.contains("zsh_nounset_ok"));

        Ok(())
    })
    .await
}
