use std::{
    env,
    path::{Path, PathBuf},
};

use super::session_err;

// OpenSSH muxserver_listen() first binds "<ControlPath>.<16 chars>" (+17 bytes) before renaming.
// Combined with "/is-<16 hex>/s.sock" (27 bytes) + NUL, a 55-byte base dir stays <= 99 chars (fits macOS 104-byte
// and Linux 108-byte sun_path limits).
#[cfg(unix)]
const MAX_SAFE_SOCKET_BASE_DIR_LEN: usize = 55;

pub(crate) fn determine_control_socket_dir_unix(temp_dir: &Path) -> PathBuf {
    #[cfg(unix)]
    let max_len = MAX_SAFE_SOCKET_BASE_DIR_LEN;
    #[cfg(not(unix))]
    let max_len = 55;

    if temp_dir.as_os_str().len() > max_len {
        let fallback = Path::new("/tmp");
        if fallback.is_dir() {
            return fallback.to_path_buf();
        }
    }
    temp_dir.to_path_buf()
}

pub(crate) struct SshSessionPaths {
    pub control_dir: PathBuf,
    pub control_socket_path: PathBuf,
    pub ready_flag_path: PathBuf,
}

#[cfg(unix)]
async fn is_dir_async(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir())
}

pub(crate) async fn create_secure_session_paths() -> crate::errors::Result<SshSessionPaths> {
    let rand_id = uuid::Uuid::new_v4().simple().to_string();
    let dir_name = format!("is-{}", &rand_id[..16]);

    #[cfg(unix)]
    let base_dir = {
        if let Some(xdg) = env::var_os("XDG_RUNTIME_DIR") {
            let xdg_path = PathBuf::from(xdg);
            if is_dir_async(&xdg_path).await && xdg_path.as_os_str().len() <= MAX_SAFE_SOCKET_BASE_DIR_LEN {
                xdg_path
            } else {
                determine_control_socket_dir_unix(&env::temp_dir())
            }
        } else {
            determine_control_socket_dir_unix(&env::temp_dir())
        }
    };

    #[cfg(not(unix))]
    let base_dir = env::temp_dir();

    let control_dir = base_dir.join(dir_name);

    #[cfg(unix)]
    {
        let mut builder = tokio::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&control_dir).await.map_err(|e| {
            session_err(format!(
                "Failed to create secure SSH control directory {}: {e}",
                control_dir.display()
            ))
        })?;
    }

    #[cfg(not(unix))]
    {
        tokio::fs::create_dir_all(&control_dir).await.map_err(|e| {
            session_err(format!(
                "Failed to create SSH control directory {}: {e}",
                control_dir.display()
            ))
        })?;
    }

    let control_socket_path = control_dir.join("s.sock");
    let ready_flag_path = control_dir.join("ready.flag");

    Ok(SshSessionPaths {
        control_dir,
        control_socket_path,
        ready_flag_path,
    })
}

pub(crate) fn format_local_command_barrier(ready_flag_path: &Path) -> String {
    #[cfg(windows)]
    {
        format_local_command_barrier_windows(ready_flag_path)
    }
    #[cfg(not(windows))]
    {
        format_local_command_barrier_unix(ready_flag_path)
    }
}

pub(crate) fn format_local_command_barrier_unix(ready_flag_path: &Path) -> String {
    let path_str = ready_flag_path.to_string_lossy();
    let escaped = path_str.replace('%', "%%").replace('\'', r"'\''");
    format!("LocalCommand=touch '{escaped}'")
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn format_local_command_barrier_windows(ready_flag_path: &Path) -> String {
    let path_str = ready_flag_path.to_string_lossy();
    let escaped = path_str.replace('%', "%%");
    format!(r#"LocalCommand=cmd.exe /c type nul >> "{}""#, escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_secure_session_paths() {
        let paths = create_secure_session_paths().await.expect("Must create secure paths");
        assert!(paths.control_dir.is_dir());
        assert!(paths.control_socket_path.starts_with(&paths.control_dir));
        assert!(paths.ready_flag_path.starts_with(&paths.control_dir));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(&paths.control_dir).expect("Metadata exists");
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o700,
                "Control directory must have 0700 permissions"
            );
            assert!(
                paths.control_socket_path.as_os_str().len() < 104,
                "Socket path must fit in sun_path limit, got: {}",
                paths.control_socket_path.display()
            );
        }

        let _ = std::fs::remove_dir_all(&paths.control_dir);
    }

    #[test]
    fn test_determine_control_socket_dir_unix_short_path() {
        let short_dir = Path::new("/tmp/test-short");
        let resolved = determine_control_socket_dir_unix(short_dir);
        assert_eq!(resolved, short_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_determine_control_socket_dir_unix_long_path_fallback() {
        let deeply_nested = Path::new(
            "/var/folders/xx/long_user_hash_directory_name_that_exceeds_seventy_five_bytes_easily_for_testing/temp",
        );
        assert!(deeply_nested.as_os_str().len() > 65);
        let resolved = determine_control_socket_dir_unix(deeply_nested);
        assert_eq!(resolved, Path::new("/tmp"));
    }

    #[cfg(unix)]
    #[test]
    fn test_determine_control_socket_dir_unix_accounts_for_openssh_temp_suffix() {
        // OpenSSH muxserver_listen() binds "<ControlPath>.<16 chars>" (+17 bytes) before rename().
        // "/is-0123456789abcdef/s.sock" is 27 bytes, so total bind path is base + 44 bytes (+ NUL).
        // On Linux (sun_path = 108, max 107 chars), a 64-byte base_dir produces 64 + 44 = 108 >= 108.
        let border_64 = "/tmp/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(border_64.len(), 64);
        let resolved = determine_control_socket_dir_unix(Path::new(border_64));
        let max_bind_len = resolved.as_os_str().len() + 27 + 17;
        assert!(
            max_bind_len < 104,
            "Expected fallback to /tmp so ControlPath + 17-byte OpenSSH temp suffix fits in sun_path, got bind len \
             {max_bind_len} for {}",
            resolved.display()
        );
    }

    #[test]
    fn test_format_local_command_barrier_unix() {
        let path = Path::new("/tmp/is-ready-123.flag");
        assert_eq!(
            format_local_command_barrier_unix(path),
            "LocalCommand=touch '/tmp/is-ready-123.flag'"
        );

        let space_path = Path::new("/tmp/build runner/is-ready.flag");
        assert_eq!(
            format_local_command_barrier_unix(space_path),
            "LocalCommand=touch '/tmp/build runner/is-ready.flag'"
        );

        let quote_path = Path::new("/tmp/john's runner/is-ready.flag");
        assert_eq!(
            format_local_command_barrier_unix(quote_path),
            r#"LocalCommand=touch '/tmp/john'\''s runner/is-ready.flag'"#
        );

        let percent_path = Path::new("/tmp/100%_ready/is-ready.flag");
        assert_eq!(
            format_local_command_barrier_unix(percent_path),
            "LocalCommand=touch '/tmp/100%%_ready/is-ready.flag'"
        );

        let percent_and_quote_path = Path::new("/tmp/user%20's dir/is-ready.flag");
        assert_eq!(
            format_local_command_barrier_unix(percent_and_quote_path),
            r#"LocalCommand=touch '/tmp/user%%20'\''s dir/is-ready.flag'"#
        );
    }

    #[test]
    fn test_format_local_command_barrier_windows() {
        let path = Path::new(r"C:\Temp\is-ready-123.flag");
        assert_eq!(
            format_local_command_barrier_windows(path),
            r#"LocalCommand=cmd.exe /c type nul >> "C:\Temp\is-ready-123.flag""#
        );

        let space_path = Path::new(r"C:\Users\John Doe\AppData\Local\Temp\is-ready.flag");
        assert_eq!(
            format_local_command_barrier_windows(space_path),
            r#"LocalCommand=cmd.exe /c type nul >> "C:\Users\John Doe\AppData\Local\Temp\is-ready.flag""#
        );

        let percent_path = Path::new(r"C:\Users\%USERNAME%\AppData\Local\Temp\is-ready.flag");
        assert_eq!(
            format_local_command_barrier_windows(percent_path),
            r#"LocalCommand=cmd.exe /c type nul >> "C:\Users\%%USERNAME%%\AppData\Local\Temp\is-ready.flag""#
        );
    }
}
