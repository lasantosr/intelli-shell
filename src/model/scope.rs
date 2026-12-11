use std::{fmt, str::FromStr};

use color_eyre::eyre::eyre;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::errors::{AppError, Result, UserFacingError};

/// The execution environment context for command execution, suggestions, and variable value isolation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum TargetScope {
    /// Host machine shell environment
    #[default]
    Local,
    /// Remote SSH session scoped to `[user@]host[:port]`
    Ssh(SshDestination),
}

impl TargetScope {
    /// Constructs a [`TargetScope::Ssh`] target from a destination string.
    pub fn ssh(destination: impl AsRef<str>) -> Result<Self, UserFacingError> {
        Ok(Self::Ssh(destination.as_ref().parse()?))
    }

    /// Returns the SSH destination if this scope is a remote SSH session.
    pub fn ssh_destination(&self) -> Option<&SshDestination> {
        match self {
            Self::Local => None,
            Self::Ssh(dest) => Some(dest),
        }
    }

    /// Returns the remote username associated with this scope, if any.
    pub fn user(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Ssh(dest) => dest.user(),
        }
    }

    /// Splits a recognized remote URI scheme prefix from `s`, returning `(canonical_scheme_prefix, rest)`.
    pub fn split_remote_scheme(s: &str) -> Option<(&'static str, &str)> {
        if s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("ssh://")) {
            Some(("ssh://", &s[6..]))
        } else {
            None
        }
    }

    /// Returns `true` if `s` starts with a recognized remote scope URI scheme.
    pub fn has_remote_scheme(s: &str) -> bool {
        Self::split_remote_scheme(s).is_some()
    }

    /// Parses a remote authority string under the given recognized `scheme_prefix` into a [`TargetScope`].
    pub fn parse_remote_authority(scheme_prefix: &str, authority: &str) -> Result<Self> {
        if scheme_prefix.eq_ignore_ascii_case("ssh://") {
            if Self::has_remote_scheme(authority) {
                return Err(invalid_ssh_destination("duplicate URI scheme").into());
            }
            let dest: SshDestination = authority.parse()?;
            Ok(Self::Ssh(dest))
        } else {
            Err(AppError::Unexpected(eyre!(
                "Unrecognized remote scope scheme: '{scheme_prefix}'"
            )))
        }
    }

    /// Returns `true` if the target is the local host.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Returns `true` if the target is a remote session.
    pub fn is_remote(&self) -> bool {
        !self.is_local()
    }

    /// Converts the scope into its canonical storage key representation.
    ///
    /// - [`TargetScope::Local`] maps to `"local"`.
    /// - [`TargetScope::Ssh`] maps to `"ssh://[user@]host[:port]"`.
    pub fn as_storage_key(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Ssh(destination) => format!("ssh://{destination}"),
        }
    }

    /// Parses a canonical storage key representation into a [`TargetScope`].
    ///
    /// - `None`, `Some("")`, or `Some("local")` maps to `Ok(TargetScope::Local)`.
    /// - `Some("ssh://<destination>")` maps to `Ok(TargetScope::Ssh(<destination>))`.
    /// - Any unrecognized prefix or malformed key returns an unexpected [`AppError`].
    pub fn from_storage_key(key: Option<&str>) -> Result<Self> {
        match key {
            None => Ok(Self::Local),
            Some(k) if k.is_empty() || k.eq_ignore_ascii_case("local") => Ok(Self::Local),
            Some(k) => {
                if let Some(destination) = k.strip_prefix("ssh://") {
                    if destination.is_empty() {
                        return Err(AppError::Unexpected(eyre!(
                            "Invalid target scope storage key: empty SSH destination in '{k}'"
                        )));
                    }
                    if destination.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("ssh://")) {
                        return Err(AppError::Unexpected(eyre!(
                            "Invalid target scope storage key: duplicate 'ssh://' prefix in '{k}'"
                        )));
                    }
                    let dest = destination
                        .parse::<SshDestination>()
                        .map_err(|e| AppError::Unexpected(eyre!("Invalid target scope storage key '{k}': {e}")))?;
                    Ok(Self::Ssh(dest))
                } else {
                    Err(AppError::Unexpected(eyre!(
                        "Unrecognized target scope storage key: '{k}'"
                    )))
                }
            }
        }
    }
}

impl fmt::Display for TargetScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_storage_key())
    }
}

/// An SSH destination representing `[user@]host[:port]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SshDestination {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

impl SshDestination {
    /// Constructs a validated `SshDestination`, returning an error if `user`, `host`, or `port` violate SSH invariants.
    pub fn new(user: Option<String>, host: impl Into<String>, port: Option<u16>) -> Result<Self, UserFacingError> {
        let host = host.into();
        if let Some(ref u) = user {
            validate_ssh_username(u)?;
        }
        validate_ssh_host(&host)?;
        if let Some(p) = port {
            validate_ssh_port(p)?;
        }
        let host = canonicalize_ssh_host(host, port);
        Ok(Self { user, host, port })
    }

    /// Returns the username if explicitly specified.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// Returns the host.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns the port if explicitly specified.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Overrides the username after validating SSH login name invariants.
    pub fn try_with_user(mut self, user: impl Into<String>) -> Result<Self, UserFacingError> {
        let user = user.into();
        validate_ssh_username(&user)?;
        self.user = Some(user);
        Ok(self)
    }

    /// Overrides the port after validating that it is non-zero.
    pub fn try_with_port(mut self, port: u16) -> Result<Self, UserFacingError> {
        validate_ssh_port(port)?;
        self.port = Some(port);
        self.host = canonicalize_ssh_host(self.host, self.port);
        Ok(self)
    }

    /// Returns the unbracketed host suitable for OpenSSH CLI destination argument.
    ///
    /// If the host was bracketed IPv6 (e.g. `[2001:db8::1]`), brackets are stripped (`2001:db8::1`),
    /// as OpenSSH CLI positional host arguments do not accept brackets.
    pub fn ssh_cli_host(&self) -> &str {
        if self.host.starts_with('[') && self.host.ends_with(']') && self.host.len() >= 2 {
            &self.host[1..self.host.len() - 1]
        } else {
            &self.host
        }
    }
}

impl fmt::Display for SshDestination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref user) = self.user {
            write!(f, "{user}@")?;
        }
        if self.port.is_some() && self.host.contains(':') && !(self.host.starts_with('[') && self.host.ends_with(']'))
        {
            write!(f, "[{}]", self.host)?;
        } else {
            write!(f, "{}", self.host)?;
        }
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        Ok(())
    }
}

impl FromStr for SshDestination {
    type Err = UserFacingError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(invalid_ssh_destination("cannot be empty"));
        }
        if s.starts_with('-') {
            return Err(invalid_ssh_destination("cannot start with '-'"));
        }
        if s.chars().any(|c| c.is_whitespace() || c.is_ascii_control()) {
            return Err(invalid_ssh_destination(
                "cannot contain whitespace or control characters",
            ));
        }

        let s = if s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("ssh://")) {
            let without_scheme = &s[6..];
            let trimmed = without_scheme.strip_suffix('/').unwrap_or(without_scheme);
            if trimmed.contains('/') {
                return Err(invalid_ssh_destination("cannot contain a URI path"));
            }
            if trimmed.is_empty() {
                return Err(invalid_ssh_destination("host cannot be empty"));
            }
            trimmed
        } else {
            s
        };

        let (user, remainder) = match s.rsplit_once('@') {
            Some((u, rest)) => (Some(u.to_string()), rest),
            None => (None, s),
        };

        if remainder.is_empty() {
            return Err(invalid_ssh_destination("host cannot be empty"));
        }
        if remainder.starts_with('-') {
            return Err(invalid_ssh_destination("host cannot start with '-'"));
        }

        let (host, port) = if remainder.starts_with('[') {
            if let Some(close_bracket) = remainder.find(']') {
                let host_part = &remainder[..=close_bracket];
                let rest = &remainder[close_bracket + 1..];
                if rest.is_empty() {
                    (host_part.to_string(), None)
                } else if let Some(port_str) = rest.strip_prefix(':') {
                    let p: u16 = port_str
                        .parse()
                        .map_err(|_| invalid_ssh_destination(format!("invalid port '{port_str}'")))?;
                    (host_part.to_string(), Some(p))
                } else {
                    return Err(invalid_ssh_destination(format!(
                        "malformed bracketed host in '{remainder}'"
                    )));
                }
            } else {
                return Err(invalid_ssh_destination(format!("unclosed bracket in '{remainder}'")));
            }
        } else {
            let colon_count = remainder.matches(':').count();
            if colon_count > 1 {
                // Multiple colons without brackets indicates an unbracketed IPv6 address (e.g. 2001:db8::1).
                // Under standard networking notation, IPv6 addresses with explicit ports must be enclosed in brackets
                // (e.g. [2001:db8::1]:22). Thus an unbracketed string with multiple colons is treated
                // entirely as the host without an explicit port.
                (remainder.to_string(), None)
            } else if colon_count == 1 {
                let (host_part, port_str) = remainder.split_once(':').unwrap_or((remainder, ""));
                if host_part.is_empty() {
                    return Err(invalid_ssh_destination("host cannot be empty"));
                }
                let p: u16 = port_str
                    .parse()
                    .map_err(|_| invalid_ssh_destination(format!("invalid port '{port_str}'")))?;
                (host_part.to_string(), Some(p))
            } else {
                (remainder.to_string(), None)
            }
        };

        Self::new(user, host, port)
    }
}

impl TryFrom<&str> for SshDestination {
    type Error = UserFacingError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<String> for SshDestination {
    type Error = UserFacingError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.as_str().parse()
    }
}

impl Serialize for SshDestination {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for SshDestination {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

fn validate_ssh_username(user: &str) -> Result<(), UserFacingError> {
    if user.is_empty() {
        return Err(invalid_ssh_destination(
            "username cannot be empty in [user@]host[:port]",
        ));
    }
    if user.starts_with('-') {
        return Err(invalid_ssh_destination("username cannot start with '-'"));
    }
    if user.chars().any(|c| c.is_whitespace() || c.is_ascii_control()) {
        return Err(invalid_ssh_destination(
            "username cannot contain whitespace or control characters",
        ));
    }
    Ok(())
}

fn validate_ssh_host(host: &str) -> Result<(), UserFacingError> {
    if host.is_empty() {
        return Err(invalid_ssh_destination("host cannot be empty"));
    }
    if host.starts_with('-') {
        return Err(invalid_ssh_destination("host cannot start with '-'"));
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_ascii_control()) {
        return Err(invalid_ssh_destination(
            "host cannot contain whitespace or control characters",
        ));
    }
    Ok(())
}

fn validate_ssh_port(port: u16) -> Result<(), UserFacingError> {
    if port == 0 {
        return Err(invalid_ssh_destination("port cannot be 0"));
    }
    Ok(())
}

/// Canonicalizes IPv6 literals by enclosing them in brackets whenever an explicit port is present.
fn canonicalize_ssh_host(host: String, port: Option<u16>) -> String {
    if port.is_some() && host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]")
    } else {
        host
    }
}

fn invalid_ssh_destination(reason: impl Into<String>) -> UserFacingError {
    UserFacingError::InvalidSshDestination(reason.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_scope_local_storage_key() {
        let scope = TargetScope::Local;
        assert!(scope.is_local());
        assert!(!scope.is_remote());
        assert_eq!(scope.as_storage_key(), "local");

        let parsed_none = TargetScope::from_storage_key(None).unwrap();
        assert_eq!(parsed_none, TargetScope::Local);

        let parsed_empty = TargetScope::from_storage_key(Some("")).unwrap();
        assert_eq!(parsed_empty, TargetScope::Local);

        let parsed_local = TargetScope::from_storage_key(Some("local")).unwrap();
        assert_eq!(parsed_local, TargetScope::Local);

        let parsed_local_upper = TargetScope::from_storage_key(Some("LOCAL")).unwrap();
        assert_eq!(parsed_local_upper, TargetScope::Local);
    }

    #[test]
    fn test_target_scope_ssh_storage_key() {
        let scope = TargetScope::ssh("ubuntu@10.0.0.1:2222").unwrap();
        assert!(!scope.is_local());
        assert!(scope.is_remote());
        assert_eq!(scope.as_storage_key(), "ssh://ubuntu@10.0.0.1:2222");

        let parsed = TargetScope::from_storage_key(Some("ssh://ubuntu@10.0.0.1:2222")).unwrap();
        assert_eq!(parsed, scope);
    }

    #[test]
    fn test_target_scope_unrecognized_key_fails() {
        let err = TargetScope::from_storage_key(Some("bare_destination_string")).unwrap_err();
        assert!(
            err.into_report()
                .to_string()
                .contains("Unrecognized target scope storage key")
        );

        let empty_ssh_err = TargetScope::from_storage_key(Some("ssh://")).unwrap_err();
        assert!(
            empty_ssh_err
                .into_report()
                .to_string()
                .contains("empty SSH destination")
        );

        assert!(TargetScope::ssh("@invalid").is_err());
    }

    #[test]
    fn test_target_scope_display() {
        assert_eq!(TargetScope::Local.to_string(), "local");
        for (user, host, port, expected) in [
            (Some("user"), "host", Some(22), "ssh://user@host:22"),
            (Some("user"), "host", None, "ssh://user@host"),
            (None, "host", Some(2222), "ssh://host:2222"),
            (None, "host", None, "ssh://host"),
        ] {
            let dest = ssh_dest(user, host, port);
            let scope = TargetScope::Ssh(dest);
            assert_eq!(scope.to_string(), expected);
            assert_eq!(TargetScope::from_storage_key(Some(&scope.to_string())).unwrap(), scope);
        }
        assert_eq!(
            TargetScope::from_storage_key(Some(&TargetScope::Local.to_string())).unwrap(),
            TargetScope::Local
        );
    }

    #[test]
    fn test_ssh_destination_parsing() {
        let dest = SshDestination::from_str("ubuntu@10.0.0.1:2222").unwrap();
        assert_eq!(dest.user(), Some("ubuntu"));
        assert_eq!(dest.host(), "10.0.0.1");
        assert_eq!(dest.port(), Some(2222));
        assert_eq!(dest.to_string(), "ubuntu@10.0.0.1:2222");

        let dest_no_port = SshDestination::from_str("ubuntu@my-server").unwrap();
        assert_eq!(dest_no_port.user(), Some("ubuntu"));
        assert_eq!(dest_no_port.host(), "my-server");
        assert_eq!(dest_no_port.port(), None);
        assert_eq!(dest_no_port.to_string(), "ubuntu@my-server");

        let dest_ipv6 = SshDestination::from_str("admin@[::1]:8022").unwrap();
        assert_eq!(dest_ipv6.user(), Some("admin"));
        assert_eq!(dest_ipv6.host(), "[::1]");
        assert_eq!(dest_ipv6.port(), Some(8022));
        assert_eq!(dest_ipv6.to_string(), "admin@[::1]:8022");

        // Host-only destination (no user, no port)
        let dest_host_only = SshDestination::from_str("my-server").unwrap();
        assert_eq!(dest_host_only.user(), None);
        assert_eq!(dest_host_only.host(), "my-server");
        assert_eq!(dest_host_only.port(), None);
        assert_eq!(dest_host_only.to_string(), "my-server");

        // Host with custom port and no user
        let dest_host_port = SshDestination::from_str("my-server:2222").unwrap();
        assert_eq!(dest_host_port.user(), None);
        assert_eq!(dest_host_port.host(), "my-server");
        assert_eq!(dest_host_port.port(), Some(2222));
        assert_eq!(dest_host_port.to_string(), "my-server:2222");

        // Unbracketed IPv6 with user
        let dest_unbracketed_ipv6 = SshDestination::from_str("ubuntu@2001:db8::1").unwrap();
        assert_eq!(dest_unbracketed_ipv6.user(), Some("ubuntu"));
        assert_eq!(dest_unbracketed_ipv6.host(), "2001:db8::1");
        assert_eq!(dest_unbracketed_ipv6.port(), None);
        assert_eq!(dest_unbracketed_ipv6.to_string(), "ubuntu@2001:db8::1");

        // Unbracketed IPv6 without user
        let dest_unbracketed_ipv6_no_user = SshDestination::from_str("2001:db8::1").unwrap();
        assert_eq!(dest_unbracketed_ipv6_no_user.user(), None);
        assert_eq!(dest_unbracketed_ipv6_no_user.host(), "2001:db8::1");
        assert_eq!(dest_unbracketed_ipv6_no_user.port(), None);
        assert_eq!(dest_unbracketed_ipv6_no_user.to_string(), "2001:db8::1");

        assert_eq!(dest_ipv6.ssh_cli_host(), "::1");
        assert_eq!(dest.ssh_cli_host(), "10.0.0.1");
        assert_eq!(dest_no_port.ssh_cli_host(), "my-server");
    }

    #[test]
    fn test_ssh_destination_invalid() {
        assert_invalid_ssh_dest(SshDestination::from_str(""), "cannot be empty");
        assert_invalid_ssh_dest(SshDestination::from_str("@host"), "username cannot be empty");
        assert_invalid_ssh_dest(SshDestination::from_str("user@"), "host cannot be empty");
        assert_invalid_ssh_dest(SshDestination::from_str("user@:22"), "host cannot be empty");
        assert_invalid_ssh_dest(SshDestination::from_str(":22"), "host cannot be empty");
        assert_invalid_ssh_dest(SshDestination::from_str("user@host:0"), "port cannot be 0");
        assert_invalid_ssh_dest(SshDestination::from_str("user@host:invalid"), "invalid port 'invalid'");
        assert_invalid_ssh_dest(SshDestination::from_str("user@[::1"), "unclosed bracket in '[::1'");
        assert_invalid_ssh_dest(
            SshDestination::from_str("user@[::1]extra"),
            "malformed bracketed host in '[::1]extra'",
        );
        assert_invalid_ssh_dest(SshDestination::from_str("user@[::1]:0"), "port cannot be 0");
        assert_invalid_ssh_dest(SshDestination::from_str("-oProxyCommand=calc"), "cannot start with '-'");
        assert_invalid_ssh_dest(SshDestination::from_str("-host"), "cannot start with '-'");
        assert_invalid_ssh_dest(SshDestination::from_str("-user@host"), "cannot start with '-'");
        assert_invalid_ssh_dest(SshDestination::from_str("user@-host"), "host cannot start with '-'");

        // Whitespace and control character rejection
        for input in [
            "user name@host",
            "user\thost",
            "user@host name",
            "user@host\n",
            "user\n@host",
            "user@host\0",
            "user\0@host",
        ] {
            assert_invalid_ssh_dest(
                SshDestination::from_str(input),
                "cannot contain whitespace or control characters",
            );
        }

        // SshDestination::new enforces user, host, and port invariants directly
        assert_invalid_ssh_dest(
            SshDestination::new(Some(String::new()), "host", Some(22)),
            "username cannot be empty",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("-user".to_string()), "host", Some(22)),
            "username cannot start with '-'",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("user name".to_string()), "host", Some(22)),
            "username cannot contain whitespace or control characters",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("user".to_string()), "", Some(22)),
            "host cannot be empty",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("user".to_string()), "-host", Some(22)),
            "host cannot start with '-'",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("user".to_string()), "host name", Some(22)),
            "host cannot contain whitespace or control characters",
        );
        assert_invalid_ssh_dest(
            SshDestination::new(Some("user".to_string()), "host", Some(0)),
            "port cannot be 0",
        );
    }

    #[test]
    fn test_ssh_destination_ipv6_port_canonicalization_and_scope_round_trip() {
        let from_new = SshDestination::new(Some("user".into()), "2001:db8::1", Some(2222)).unwrap();
        assert_eq!(from_new.host(), "[2001:db8::1]");
        assert_eq!(from_new.ssh_cli_host(), "2001:db8::1");
        assert_eq!(from_new.port(), Some(2222));
        assert_eq!(from_new.to_string(), "user@[2001:db8::1]:2222");
        assert_eq!(SshDestination::from_str(&from_new.to_string()).unwrap(), from_new);

        let from_with_port = SshDestination::from_str("user@2001:db8::1")
            .unwrap()
            .try_with_port(2222)
            .unwrap();
        assert_eq!(from_with_port, from_new);
        assert_eq!(from_with_port.host(), "[2001:db8::1]");
        assert_eq!(from_with_port.ssh_cli_host(), "2001:db8::1");
        assert_eq!(from_with_port.to_string(), "user@[2001:db8::1]:2222");

        // TargetScope round-trip for IPv6 with port and without port
        let scope_with_port = TargetScope::Ssh(from_new);
        assert_eq!(scope_with_port.as_storage_key(), "ssh://user@[2001:db8::1]:2222");
        assert_eq!(
            TargetScope::from_storage_key(Some(&scope_with_port.as_storage_key())).unwrap(),
            scope_with_port
        );

        let ipv6_no_port = SshDestination::from_str("ubuntu@2001:db8::1").unwrap();
        assert_eq!(ipv6_no_port.host(), "2001:db8::1");
        assert_eq!(ipv6_no_port.to_string(), "ubuntu@2001:db8::1");
        let scope_no_port = TargetScope::Ssh(ipv6_no_port);
        assert_eq!(scope_no_port.as_storage_key(), "ssh://ubuntu@2001:db8::1");
        assert_eq!(
            TargetScope::from_storage_key(Some(&scope_no_port.as_storage_key())).unwrap(),
            scope_no_port
        );
    }

    fn assert_invalid_ssh_dest(res: Result<SshDestination, UserFacingError>, expected: &str) {
        match res {
            Err(UserFacingError::InvalidSshDestination(msg)) => {
                assert!(msg.contains(expected), "expected '{expected}' in '{msg}'");
            }
            other => panic!("expected InvalidSshDestination containing '{expected}', got {other:?}"),
        }
    }

    fn ssh_dest(user: Option<&str>, host: &str, port: Option<u16>) -> SshDestination {
        SshDestination::new(user.map(str::to_string), host, port).expect("valid test SshDestination")
    }

    #[test]
    fn test_ssh_destination_parses_ssh_uri_scheme() {
        let d1 = SshDestination::from_str("ssh://example.com").unwrap();
        assert_eq!(d1, ssh_dest(None, "example.com", None));

        let d2 = SshDestination::from_str("ssh://user@example.com:2222").unwrap();
        assert_eq!(d2, ssh_dest(Some("user"), "example.com", Some(2222)));
        assert_eq!(TargetScope::Ssh(d2).as_storage_key(), "ssh://user@example.com:2222");

        let d3 = SshDestination::from_str("ssh://host:2222").unwrap();
        assert_eq!(d3, ssh_dest(None, "host", Some(2222)));

        let d4 = SshDestination::from_str("ssh://[::1]:2222").unwrap();
        assert_eq!(d4, ssh_dest(None, "[::1]", Some(2222)));
        assert_eq!(d4.ssh_cli_host(), "::1");

        let d5 = SshDestination::from_str("SSH://alice@example.com/").unwrap();
        assert_eq!(d5, ssh_dest(Some("alice"), "example.com", None));
    }

    #[test]
    fn test_target_scope_user_and_remote_scheme_helpers() {
        assert_eq!(TargetScope::Local.user(), None);
        assert_eq!(TargetScope::ssh("prod").unwrap().user(), None);
        assert_eq!(TargetScope::ssh("alice@prod:22").unwrap().user(), Some("alice"));

        assert_eq!(
            TargetScope::split_remote_scheme("ssh://alice@prod/opt"),
            Some(("ssh://", "alice@prod/opt"))
        );
        assert_eq!(
            TargetScope::split_remote_scheme("SSH://alice@prod/opt"),
            Some(("ssh://", "alice@prod/opt"))
        );
        assert!(TargetScope::has_remote_scheme("ssh://prod"));
        assert!(TargetScope::has_remote_scheme("SSH://prod"));
        assert!(!TargetScope::has_remote_scheme("/local/path"));
        assert!(!TargetScope::has_remote_scheme("éé"));
        assert!(!TargetScope::has_remote_scheme("éééééé/path"));
        assert_eq!(TargetScope::split_remote_scheme("éé"), None);
        assert_eq!(TargetScope::split_remote_scheme("éééééé/path"), None);

        let parsed = TargetScope::parse_remote_authority("ssh://", "alice@prod:2222").unwrap();
        assert_eq!(parsed.as_storage_key(), "ssh://alice@prod:2222");
        assert_eq!(parsed.user(), Some("alice"));

        assert!(TargetScope::parse_remote_authority("ssh://", "ssh://host").is_err());
        assert!(TargetScope::parse_remote_authority("ssh://", "").is_err());
        assert!(TargetScope::parse_remote_authority("unknown://", "host").is_err());
    }
}
