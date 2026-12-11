//! Lazy CLI stdin/file input types.
//!
//! Parsing [`LazyMaybeStdin`] and [`LazyFileOrStdin`] never performs I/O. Reading from `stdin`
//! is deferred until resolution, where callers explicitly pass `allow_stdin` so interactive
//! remote REPL sessions never block on `stdin`.

use std::{
    io::{self, Read},
    path::PathBuf,
    str::FromStr,
};

use color_eyre::{Report, eyre::Context};

use crate::errors::{AppError, Result, UserFacingError};

/// A CLI string argument that may be read lazily from standard input when `"-"` is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LazyMaybeStdin {
    /// Read the value from standard input.
    Stdin,
    /// Use the inline value directly.
    Inline(String),
}

impl LazyMaybeStdin {
    /// Returns `true` if this value will be read from standard input.
    pub fn is_stdin(&self) -> bool {
        matches!(self, Self::Stdin)
    }

    /// Resolves the value, reading from standard input if [`Self::Stdin`] and `allow_stdin` is `true`.
    pub async fn resolve(self, allow_stdin: bool) -> Result<String> {
        match self {
            Self::Inline(value) => Ok(value),
            Self::Stdin => {
                if !allow_stdin {
                    return Err(UserFacingError::StdinUnsupported.into());
                }
                let buf = tokio::task::spawn_blocking(|| -> io::Result<String> {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    Ok(buf)
                })
                .await
                .map_err(|err| AppError::Unexpected(Report::from(err)))?
                .map_err(|err| AppError::Unexpected(Report::from(err)))?;
                Ok(buf.trim_end_matches(['\r', '\n']).to_string())
            }
        }
    }
}

impl FromStr for LazyMaybeStdin {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s == "-" {
            Ok(Self::Stdin)
        } else {
            Ok(Self::Inline(s.to_owned()))
        }
    }
}

/// A CLI argument representing either a file path or standard input when `"-"` is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LazyFileOrStdin {
    /// Read from standard input.
    Stdin,
    /// Read from the file at the given path.
    File(PathBuf),
}

impl LazyFileOrStdin {
    /// Returns `true` if this source reads from standard input.
    pub fn is_stdin(&self) -> bool {
        matches!(self, Self::Stdin)
    }

    /// Reads the entire file or standard input into a string (when `allow_stdin` is `true`).
    pub async fn contents(self, allow_stdin: bool) -> Result<String> {
        match self {
            Self::Stdin => {
                if !allow_stdin {
                    return Err(UserFacingError::StdinUnsupported.into());
                }
                tokio::task::spawn_blocking(|| -> io::Result<String> {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    Ok(buf)
                })
                .await
                .map_err(|err| AppError::Unexpected(Report::from(err)))?
                .map_err(|err| AppError::Unexpected(Report::from(err)))
            }
            Self::File(path) => tokio::fs::read_to_string(&path)
                .await
                .wrap_err_with(|| format!("Failed to open file: {}", path.display()))
                .map_err(AppError::Unexpected),
        }
    }
}

impl FromStr for LazyFileOrStdin {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s == "-" {
            Ok(Self::Stdin)
        } else {
            Ok(Self::File(PathBuf::from(s)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_lazy_maybe_stdin_inline_and_stdin_parsing() {
        assert_eq!("-".parse::<LazyMaybeStdin>().unwrap(), LazyMaybeStdin::Stdin);
        assert!(LazyMaybeStdin::Stdin.is_stdin());

        let inline = "echo {{msg}}".parse::<LazyMaybeStdin>().unwrap();
        assert_eq!(inline, LazyMaybeStdin::Inline("echo {{msg}}".to_string()));
        assert!(!inline.is_stdin());
        assert_eq!(inline.resolve(true).await.unwrap(), "echo {{msg}}");
    }

    #[tokio::test]
    async fn test_lazy_file_or_stdin_parsing_and_file_read() {
        assert_eq!("-".parse::<LazyFileOrStdin>().unwrap(), LazyFileOrStdin::Stdin);
        assert!(LazyFileOrStdin::Stdin.is_stdin());

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "git\ndocker\n").unwrap();
        let parsed: LazyFileOrStdin = tmp.path().to_str().unwrap().parse().unwrap();
        assert!(!parsed.is_stdin());
        assert_eq!(parsed.contents(false).await.unwrap(), "git\ndocker\n");
    }

    #[tokio::test]
    async fn test_missing_file_error_includes_path() {
        let missing = LazyFileOrStdin::File(PathBuf::from("/nonexistent/intelli-shell/missing_file.sql"));
        let err = missing.contents(false).await.unwrap_err();
        let msg = match err {
            AppError::Unexpected(report) => format!("{report:?}"),
            AppError::UserFacing(e) => e.to_string(),
        };
        assert!(
            msg.contains("missing_file.sql"),
            "Expected missing file path in error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_disallowing_stdin_rejects_both_types() {
        assert!(matches!(
            LazyMaybeStdin::Stdin.resolve(false).await,
            Err(AppError::UserFacing(UserFacingError::StdinUnsupported))
        ));
        assert!(matches!(
            LazyFileOrStdin::Stdin.contents(false).await,
            Err(AppError::UserFacing(UserFacingError::StdinUnsupported))
        ));
        assert_eq!(LazyMaybeStdin::Inline("ok".into()).resolve(false).await.unwrap(), "ok");
    }
}
