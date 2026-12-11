//! Passphrase-authenticated SSH session integration test.
//!
//! NOTE: This test is placed in its own dedicated integration test binary (`tests/ssh_passphrase.rs`)
//! because it mutates process-global environment variables (`SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE`, `DISPLAY`)
//! to drive OpenSSH's passphrase callback mechanism. Running this in a separate OS process guarantees
//! zero environment pollution or race conditions with other concurrent test suites.

#![cfg(unix)]

mod common;

use std::process::Command;

use common::{TestSshServer, with_timeout};

#[tokio::test]
async fn test_ssh_session_passphrase_auth() -> color_eyre::Result<()> {
    with_timeout(async {
        let server = TestSshServer::start().await?;
        let passphrase_key = server.dir.path().join("id_passphrase");

        // 1. Generate passphrase-protected key
        let status = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-f"])
            .arg(&passphrase_key)
            .args(["-N", "secretpass123"])
            .status()?;
        assert!(status.success());

        // 2. Append public key to authorized_keys
        let pub_key = std::fs::read_to_string(server.dir.path().join("id_passphrase.pub"))?;
        let authorized_keys = server.dir.path().join("authorized_keys");
        let mut f = std::fs::OpenOptions::new().append(true).open(&authorized_keys)?;
        use std::io::Write;
        f.write_all(pub_key.as_bytes())?;
        drop(f);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&passphrase_key, std::fs::Permissions::from_mode(0o600))?;
        }

        let mut spec = server.build_ssh_spec(None)?;
        spec.identity = Some(passphrase_key);
        if let Some(pos) = spec.extra_args.iter().position(|a| a == "BatchMode=yes") {
            spec.extra_args.remove(pos);
            if pos > 0 && spec.extra_args[pos - 1] == "-o" {
                spec.extra_args.remove(pos - 1);
            }
        }

        let askpass_path = server.dir.path().join("askpass.sh");
        std::fs::write(&askpass_path, "#!/bin/sh\necho secretpass123\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&askpass_path, std::fs::Permissions::from_mode(0o755))?;
        }
        unsafe {
            std::env::set_var("SSH_ASKPASS", &askpass_path);
            std::env::set_var("SSH_ASKPASS_REQUIRE", "force");
            std::env::set_var("DISPLAY", "dummy:0");
        }

        // 3. Spawn session
        let session =
            intelli_shell::remote::spawn_ssh_session(&spec, Box::new(intelli_shell::remote::HeadlessTerminal::new()))
                .await
                .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        // 4. Handshake completes and transitions to Ready
        let mut ready_session = session
            .handshake()
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        unsafe {
            std::env::remove_var("SSH_ASKPASS");
            std::env::remove_var("SSH_ASKPASS_REQUIRE");
            std::env::remove_var("DISPLAY");
        }
        ready_session
            .setup(&intelli_shell::config::Config::default())
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;

        // 5. Commands execute normally
        let result = ready_session
            .execute("echo 'auth_success'")
            .await
            .map_err(|err| color_eyre::eyre::eyre!("{err:?}"))?;
        assert_eq!(result.status, 0);
        assert!(result.output.contains("auth_success"));

        Ok(())
    })
    .await
}
