//! Lazy CLI stdin/file input types.
//!
//! Parsing [`LazyMaybeStdin`] and [`LazyFileOrStdin`] never performs I/O. Reading from `stdin`
//! is deferred until resolution, where callers explicitly pass `allow_stdin` so interactive
//! remote REPL sessions never block on `stdin`.

use std::{
    fs::File,
    io::{self, Read},
    path::PathBuf,
    str::FromStr,
};

use color_eyre::Report;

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
    pub fn resolve(self, allow_stdin: bool) -> Result<String> {
        match self {
            Self::Inline(value) => Ok(value),
            Self::Stdin => {
                if !allow_stdin {
                    return Err(UserFacingError::StdinUnsupported.into());
                }
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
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

    /// Opens a reader for the file or standard input (when `allow_stdin` is `true`).
    pub fn into_reader(self, allow_stdin: bool) -> Result<Box<dyn Read>> {
        match self {
            Self::Stdin => {
                if !allow_stdin {
                    return Err(UserFacingError::StdinUnsupported.into());
                }
                Ok(Box::new(io::stdin()))
            }
            Self::File(path) => {
                let file = File::open(&path).map_err(|err| AppError::Unexpected(Report::from(err)))?;
                Ok(Box::new(file))
            }
        }
    }

    /// Reads the entire file or standard input into a string (when `allow_stdin` is `true`).
    pub fn contents(self, allow_stdin: bool) -> Result<String> {
        let mut reader = self.into_reader(allow_stdin)?;
        let mut buf = String::new();
        reader
            .read_to_string(&mut buf)
            .map_err(|err| AppError::Unexpected(Report::from(err)))?;
        Ok(buf)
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

    #[test]
    fn test_lazy_maybe_stdin_inline_and_stdin_parsing() {
        assert_eq!("-".parse::<LazyMaybeStdin>().unwrap(), LazyMaybeStdin::Stdin);
        assert!(LazyMaybeStdin::Stdin.is_stdin());

        let inline = "echo {{msg}}".parse::<LazyMaybeStdin>().unwrap();
        assert_eq!(inline, LazyMaybeStdin::Inline("echo {{msg}}".to_string()));
        assert!(!inline.is_stdin());
        assert_eq!(inline.resolve(true).unwrap(), "echo {{msg}}");
    }

    #[test]
    fn test_lazy_file_or_stdin_parsing_and_file_read() {
        assert_eq!("-".parse::<LazyFileOrStdin>().unwrap(), LazyFileOrStdin::Stdin);
        assert!(LazyFileOrStdin::Stdin.is_stdin());

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "git\ndocker\n").unwrap();
        let parsed: LazyFileOrStdin = tmp.path().to_str().unwrap().parse().unwrap();
        assert!(!parsed.is_stdin());
        assert_eq!(parsed.contents(false).unwrap(), "git\ndocker\n");
    }

    #[test]
    fn test_disallowing_stdin_rejects_both_types() {
        assert!(matches!(
            LazyMaybeStdin::Stdin.resolve(false),
            Err(AppError::UserFacing(UserFacingError::StdinUnsupported))
        ));
        assert!(matches!(
            LazyFileOrStdin::Stdin.contents(false),
            Err(AppError::UserFacing(UserFacingError::StdinUnsupported))
        ));
        assert_eq!(LazyMaybeStdin::Inline("ok".into()).resolve(false).unwrap(), "ok");
    }
}
