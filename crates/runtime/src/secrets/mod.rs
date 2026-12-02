//! Host-owned secret references.
//!
//! A secret reference is a complete string value that names a secret instead
//! of containing it. The host classifies references, resolves them through a
//! provider, and keeps the resolved value in memory only. Providers never see
//! or rewrite arbitrary configuration, and nothing in this module logs a value
//! or a reference: errors carry a category and, at most, the name of the
//! setting that held the reference.
//!
//! Supported references:
//!
//! - `secret://os/<name>`: an application-local secret in the operating
//!   system credential store, managed with `clipboard-transformer secrets`.
//! - `op://vault/item/field`: a 1Password secret reference. It is recognized
//!   so it is never passed through as a literal, but the 1Password provider is
//!   not available yet.
//!
//! See `.agents/plans/onepassword-integration.md` for the accepted design.

mod store;

use std::fmt;

use zeroize::Zeroizing;

pub use store::{LocalSecretStore, SecretBackend, StoredSecret};

/// Scheme prefix of the provider-neutral reference envelope.
const SECRET_SCHEME: &str = "secret://";
/// 1Password's native reference scheme.
const ONEPASSWORD_SCHEME: &str = "op://";
/// Longest accepted local secret name.
pub const MAX_SECRET_NAME_LEN: usize = 128;

/// A resolved secret. Its `Debug` output is redacted and its memory is
/// cleared on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(Zeroizing<String>);

impl SecretValue {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Returns the secret text. Callers must not log or persist it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

/// A classified secret reference.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretReference {
    /// `secret://os/<name>`.
    Local(String),
    /// `op://…`, kept byte-for-byte for the 1Password provider.
    OnePassword(String),
}

impl fmt::Debug for SecretReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // References are configuration metadata, but they still reveal vault
        // and item names, so diagnostics only name the provider.
        match self {
            Self::Local(_) => f.write_str("SecretReference::Local(<redacted>)"),
            Self::OnePassword(_) => f.write_str("SecretReference::OnePassword(<redacted>)"),
        }
    }
}

impl SecretReference {
    /// Classifies a complete string value.
    ///
    /// Returns `None` when the value is not a secret reference at all, so it
    /// stays a literal. A value that starts with a reference scheme but is
    /// malformed or names an unknown provider is an error rather than a
    /// literal, so a typo never passes a reference through as plain text.
    pub fn parse(value: &str) -> Option<Result<Self, SecretError>> {
        if value.starts_with(ONEPASSWORD_SCHEME) {
            return Some(Ok(Self::OnePassword(value.to_owned())));
        }
        let rest = value.strip_prefix(SECRET_SCHEME)?;
        let Some((provider, name)) = rest.split_once('/') else {
            return Some(Err(SecretError::new(SecretErrorKind::InvalidReference)));
        };
        Some(match provider {
            "os" => validate_secret_name(name).map(|()| Self::Local(name.to_owned())),
            _ => Err(SecretError::new(SecretErrorKind::UnknownProvider)),
        })
    }
}

/// Validates an application-local secret name.
///
/// Names are ASCII letters, digits, `.`, `_`, and `-`, so they are safe in
/// every credential store and in a URL path without escaping.
pub fn validate_secret_name(name: &str) -> Result<(), SecretError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_SECRET_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(SecretError::new(SecretErrorKind::InvalidName))
    }
}

/// Why a secret could not be resolved or stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretErrorKind {
    /// The value starts with a reference scheme but is malformed.
    InvalidReference,
    /// A local secret name is empty, too long, or has unsupported characters.
    InvalidName,
    /// `secret://<provider>/` names a provider this build does not know.
    UnknownProvider,
    /// The provider is recognized but not available in this build.
    ProviderUnavailable,
    /// The store has no secret with that name.
    NotFound,
    /// The credential store could not be reached or refused access.
    StoreUnavailable,
    /// The credential store failed while reading or writing.
    StoreFailure,
}

impl SecretErrorKind {
    fn describe(self) -> &'static str {
        match self {
            Self::InvalidReference => "malformed secret reference",
            Self::InvalidName => {
                "invalid secret name (use 1-128 ASCII letters, digits, '.', '_', or '-')"
            }
            Self::UnknownProvider => "unknown secret provider (supported: secret://os/<name>)",
            Self::ProviderUnavailable => "1Password secret references are not supported yet",
            Self::NotFound => "secret not found; add it with `clipboard-transformer secrets set`",
            Self::StoreUnavailable => "the credential store is unavailable or denied access",
            Self::StoreFailure => "the credential store failed",
        }
    }
}

/// A redacted secret error: a category plus non-secret context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretError {
    pub kind: SecretErrorKind,
    /// Non-secret context such as the store name. Never a value or reference.
    pub context: Option<String>,
}

impl SecretError {
    pub fn new(kind: SecretErrorKind) -> Self {
        Self {
            kind,
            context: None,
        }
    }

    pub fn with_context(kind: SecretErrorKind, context: impl Into<String>) -> Self {
        Self {
            kind,
            context: Some(context.into()),
        }
    }
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind.describe())?;
        if let Some(context) = &self.context {
            write!(f, " ({context})")?;
        }
        Ok(())
    }
}

impl std::error::Error for SecretError {}

/// Resolves references with the host's providers.
pub struct SecretResolver {
    local: LocalSecretStore,
}

impl SecretResolver {
    pub fn new(local: LocalSecretStore) -> Self {
        Self { local }
    }

    pub fn resolve(&self, reference: &SecretReference) -> Result<SecretValue, SecretError> {
        match reference {
            SecretReference::Local(name) => self
                .local
                .get(name)?
                .ok_or_else(|| SecretError::new(SecretErrorKind::NotFound)),
            SecretReference::OnePassword(_) => {
                Err(SecretError::new(SecretErrorKind::ProviderUnavailable))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_values_are_not_references() {
        for value in [
            "",
            "token",
            "https://example.com",
            "secret:/os/x",
            " op://a/b/c",
        ] {
            assert!(SecretReference::parse(value).is_none(), "{value}");
        }
    }

    #[test]
    fn local_references_keep_their_name() {
        let reference = SecretReference::parse("secret://os/github.token-1")
            .unwrap()
            .unwrap();
        assert_eq!(reference, SecretReference::Local("github.token-1".into()));
    }

    #[test]
    fn onepassword_references_are_kept_byte_for_byte() {
        let value = "op://Private/GitHub token/credential";
        let reference = SecretReference::parse(value).unwrap().unwrap();
        assert_eq!(reference, SecretReference::OnePassword(value.into()));
    }

    #[test]
    fn malformed_references_are_errors_not_literals() {
        let kind = |value: &str| SecretReference::parse(value).unwrap().unwrap_err().kind;
        assert_eq!(kind("secret://os"), SecretErrorKind::InvalidReference);
        assert_eq!(kind("secret://os/"), SecretErrorKind::InvalidName);
        assert_eq!(kind("secret://os/a/b"), SecretErrorKind::InvalidName);
        assert_eq!(kind("secret://os/has space"), SecretErrorKind::InvalidName);
        assert_eq!(kind("secret://vault/x"), SecretErrorKind::UnknownProvider);
        let long = format!("secret://os/{}", "a".repeat(MAX_SECRET_NAME_LEN + 1));
        assert_eq!(kind(&long), SecretErrorKind::InvalidName);
    }

    #[test]
    fn debug_output_never_contains_secrets_or_references() {
        let value = SecretValue::new("hunter2".into());
        assert!(!format!("{value:?}").contains("hunter2"));
        let reference = SecretReference::OnePassword("op://Private/item/field".into());
        assert!(!format!("{reference:?}").contains("Private"));
        let local = SecretReference::Local("name".into());
        assert!(!format!("{local:?}").contains("name"));
    }
}
