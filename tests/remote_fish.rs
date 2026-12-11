mod common;

common::define_standard_shell_test!(fish);

#[tokio::test]
async fn fish_resize_prompt_repaint_does_not_break_next_execute() -> color_eyre::Result<()> {
    common::with_timeout(async {
        let Some(shell_path) = common::require_shell_or_skip("fish") else {
            return Ok(());
        };
        let server = common::TestSshServer::start().await?;
        let mut session = server.connect_session(Some(&shell_path)).await?;

        // Trigger a SIGWINCH / prompt repaint while idle at the prompt.
        session.resize(100, 30).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let res = session.execute("echo after_\"\"resize").await.unwrap();
        assert_eq!(res.status, 0);
        assert!(
            res.output.contains("after_resize"),
            "expected 'after_resize' in output, got: {:?}",
            res.output
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn fish_command_echo_and_post_done_padding_are_stripped() -> color_eyre::Result<()> {
    common::with_timeout(async {
        let Some(shell_path) = common::require_shell_or_skip("fish") else {
            return Ok(());
        };
        let server = common::TestSshServer::start().await?;
        let mut session = server.connect_session(Some(&shell_path)).await?;

        let res = session.execute("echo \"hey\"").await.unwrap();
        assert_eq!(res.status, 0);
        assert!(res.trailing_newline, "expected trailing_newline, got: {:?}", res.output);
        assert!(
            !res.output.contains("echo") && !res.output.contains('\u{23ce}') && !res.output.contains("\x1b[?2004"),
            "expected command echo and post-done padding stripped, got: {:?}",
            res.output
        );
        assert!(
            res.output.contains("hey"),
            "expected 'hey' in output, got: {:?}",
            res.output
        );

        let multi = session.execute("echo first_line\necho second_line").await.unwrap();
        assert_eq!(multi.status, 0);
        assert!(
            multi.trailing_newline,
            "expected trailing_newline for multiline, got: {:?}",
            multi.output
        );
        assert!(
            !multi.output.contains("begin") && !multi.output.contains("echo"),
            "expected multiline command echo stripped, got: {:?}",
            multi.output
        );
        assert!(multi.output.contains("first_line") && multi.output.contains("second_line"));

        Ok(())
    })
    .await
}
