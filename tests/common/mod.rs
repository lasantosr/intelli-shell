#![allow(dead_code, unused_imports)]

pub mod assertions;
pub mod sshd;

use std::{process::Command, time::Duration};

pub use assertions::*;
pub use sshd::*;

/// Defines a standard shell integration test suite targeting the given shell name.
#[macro_export]
macro_rules! define_standard_shell_test {
    ($shell:ident) => {
        #[tokio::test]
        async fn test_standard_shell_suite() -> color_eyre::Result<()> {
            $crate::common::with_timeout(async {
                let Some(shell_path) = $crate::common::require_shell_or_skip(stringify!($shell)) else {
                    return Ok(());
                };
                let server = $crate::common::TestSshServer::start().await?;
                let config = $crate::common::StandardShellConfig::new(stringify!($shell));
                $crate::common::run_standard_shell_suite(&server, &shell_path, &config).await
            })
            .await
        }
    };
}

pub use define_standard_shell_test;

/// Default safety timeout for individual integration test futures.
/// Generous duration ensures that tests waiting in line during serialized SSH daemon
/// setup do not time out under heavy system load.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(600);

/// Wraps a test future with a safety timeout to prevent hanging tests
pub async fn with_timeout<F, T>(fut: F) -> color_eyre::Result<T>
where
    F: std::future::Future<Output = color_eyre::Result<T>>,
{
    tokio::time::timeout(TEST_TIMEOUT, fut)
        .await
        .map_err(|_| color_eyre::eyre::eyre!("Test assertion timed out after {:?}", TEST_TIMEOUT))?
}

/// Discovers the path to the specified shell or skips the test if not installed.
///
/// If missing:
/// - When `INTELLI_REQUIRE_ALL_SHELLS=1`, panics (enforced in CI).
/// - Otherwise prints a skip notice to `eprintln!` and returns `None`.
pub fn require_shell_or_skip(shell: &str) -> Option<String> {
    // 1. Check ~/.cargo/bin and ~/.local/bin
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if let Some(ref home_path) = home {
        for candidate in [shell, if shell == "pwsh" { "powershell" } else { shell }] {
            let cargo_bin = home_path.join(".cargo").join("bin").join(candidate);
            if cargo_bin.exists() {
                return Some(cargo_bin.to_string_lossy().to_string());
            }
            let local_bin = home_path.join(".local").join("bin").join(candidate);
            if local_bin.exists() {
                return Some(local_bin.to_string_lossy().to_string());
            }
        }
    }

    // 2. Special handling for ash: BusyBox applet support
    if shell == "ash" {
        if let Ok(out) = Command::new("which").arg("ash").output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }

        if let Ok(out) = Command::new("which").arg("busybox").output()
            && out.status.success()
        {
            let busybox_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let bin_dir = std::env::temp_dir().join("intelli_shell_test_bins");
            let _ = std::fs::create_dir_all(&bin_dir);
            let ash_symlink = bin_dir.join("ash");
            if ash_symlink.exists() {
                return Some(ash_symlink.to_string_lossy().to_string());
            }
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&busybox_path, &ash_symlink);
            if ash_symlink.exists() {
                return Some(ash_symlink.to_string_lossy().to_string());
            }
        }
    }

    // 3. General PATH check
    for binary in [shell, if shell == "pwsh" { "powershell" } else { shell }] {
        let installed = Command::new("which")
            .arg(binary)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if installed {
            return Some(binary.to_string());
        }
    }

    if std::env::var("INTELLI_REQUIRE_ALL_SHELLS").as_deref() == Ok("1") {
        panic!(
            "Required shell '{shell}' is not installed! Integration tests require all supported shells to be \
             installed.\nInstall it with your package manager (e.g. `apt-get install {shell}`) or `cargo binstall nu`."
        );
    }

    eprintln!("SKIPPING TEST: shell '{shell}' is not installed (set INTELLI_REQUIRE_ALL_SHELLS=1 to enforce).");
    None
}

/// Asserts that the specified shell is installed and returns its executable path.
/// Panics if missing.
pub fn assert_shell_installed(shell: &str) -> String {
    require_shell_or_skip(shell).unwrap_or_else(|| {
        panic!(
            "Required shell '{shell}' is not installed! Integration tests require all supported shells to be \
             installed.\nInstall it with your package manager (e.g. `apt-get install {shell}`) or `cargo binstall nu`."
        )
    })
}
