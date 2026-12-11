mod common;

use common::{
    StandardShellConfig, TestSshServer, assert_posix_history_and_ps1_resilience, require_shell_or_skip,
    run_standard_shell_suite, with_timeout,
};

#[tokio::test]
async fn test_ash_suite() -> color_eyre::Result<()> {
    with_timeout(async {
        let Some(shell_path) = require_shell_or_skip("ash") else {
            return Ok(());
        };
        let server = TestSshServer::start().await?;
        let config = StandardShellConfig::new("ash");
        run_standard_shell_suite(&server, &shell_path, &config).await?;

        // 2. History purity & PS1 override resilience
        assert_posix_history_and_ps1_resilience(&server, &shell_path, "ash").await
    })
    .await
}
