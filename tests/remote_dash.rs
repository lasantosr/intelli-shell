mod common;

use common::{StandardShellConfig, TestSshServer, require_shell_or_skip, run_standard_shell_suite, with_timeout};

#[tokio::test]
async fn test_dash_suite() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("dash") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let config = StandardShellConfig::new("dash");
        run_standard_shell_suite(&server, &shell_path, &config).await?;

        // 2. History purity
        let mut session = server.connect_session(Some(&shell_path)).await?;
        let res1 = session
            .execute("echo 'dash_cmd_alpha'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res1.status, 0);
        assert!(res1.output.contains("dash_cmd_alpha"));
        assert!(!res1.output.contains("__POSIX_OK__"));
        assert!(!res1.output.contains("133;D"));

        let res2 = session
            .execute("echo 'dash_cmd_beta'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res2.status, 0);
        assert!(res2.output.contains("dash_cmd_beta"));
        assert!(!res2.output.contains("__POSIX_OK__"));
        assert!(!res2.output.contains("133;D"));

        // 3. PS1 override resilience
        let nonce = session.nonce().to_string();
        let res_override = session
            .execute(&format!(
                "PS1='dash_custom> $(__e=$?; stty -echo 2>/dev/null; printf \
                 \"\\033]1337;CurrentDir=%s\\007\\033]1337;IntelliShellDone={nonce};%d\\007\\033]133;D;%d\\007\" \
                 \"$PWD\" \"$__e\" \"$__e\")'",
            ))
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(res_override.status, 0);

        let result = session
            .execute("echo 'after_dash_ps1_override'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("after_dash_ps1_override"));

        Ok(())
    })
    .await
}
