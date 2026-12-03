//! Which credential file backs a provider instance, and which account that
//! instance is bound to.
//!
//! The binding is stored on the provider so the credential source never has to
//! be guessed from the instance ID. Reads are strict: a binding only looks at
//! the file its source names, so a vanished main credential can never silently
//! fall back to an external Codex login (or the other way around).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::platform::oauth;

/// Credential file an OAuth-backed provider instance reads.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthCredentialSource {
    /// Mixin's own login for the default account (`oauth/official.json`).
    Main,
    /// The Codex CLI login (`CODEX_HOME/auth.json`, or its Keychain entry).
    ExternalCodex,
    /// An additional account Mixin signed in itself
    /// (`oauth/accounts/<provider-id>.json`).
    Account,
}

impl OAuthCredentialSource {
    pub fn path(self, provider_id: &str) -> PathBuf {
        match self {
            Self::Main => oauth::oauth_path("official"),
            Self::ExternalCodex => oauth::codex_auth_path(),
            Self::Account => oauth::account_oauth_path(provider_id),
        }
    }

    /// Mixin must not refresh, rewrite, or delete an external Codex login.
    pub fn is_external(self) -> bool {
        matches!(self, Self::ExternalCodex)
    }

    /// Only files Mixin wrote itself may be removed with the instance.
    pub fn is_mixin_owned(self) -> bool {
        matches!(self, Self::Account)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::ExternalCodex => "external_codex",
            Self::Account => "account",
        }
    }
}

/// Credential file and account identity a provider instance is bound to.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProviderOAuthBinding {
    pub source: OAuthCredentialSource,
    /// Account ID observed when the binding was made. A bound instance is only
    /// ready while the source still holds exactly this account; `None` means
    /// the login named no ChatGPT account and stays ready while the source
    /// continues to name none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl ProviderOAuthBinding {
    pub fn new(source: OAuthCredentialSource, account_id: Option<String>) -> Self {
        Self { source, account_id }
    }

    pub fn path(&self, provider_id: &str) -> PathBuf {
        self.source.path(provider_id)
    }

    /// Whether this binding backs the migrated default account rather than an
    /// additional account added by the user.
    pub fn is_default_account(&self) -> bool {
        matches!(
            self.source,
            OAuthCredentialSource::Main | OAuthCredentialSource::ExternalCodex
        )
    }

    /// Whether the source currently holds `account_id`.
    pub fn account_matches(&self, account_id: &str) -> bool {
        self.account_id.as_deref() == Some(account_id)
    }

    /// Read the bound credential without refreshing, rewriting, or falling back
    /// to another source. Control-plane use only: the inference path reads
    /// headers through the 30-second auth cache.
    pub fn state(&self, provider_id: &str) -> OAuthBindingState {
        let path = self.path(provider_id);
        let Some(expected) = self.account_id.as_deref() else {
            // A workspace login can legitimately name no ChatGPT account. It is
            // ready only while the credential still names none; a login that
            // now names an account may belong to someone else.
            return match (
                super::auth::official::available_at(&path),
                super::auth::official::account_id_at(&path),
            ) {
                (Ok(true), Ok(None)) => OAuthBindingState::Ready { account_id: None },
                (Ok(true), Ok(Some(_))) => {
                    OAuthBindingState::ReauthRequired(OAuthBindingIssue::AccountUnverified { path })
                }
                (Err(error), _) | (_, Err(error)) => {
                    OAuthBindingState::ReauthRequired(OAuthBindingIssue::Unreadable {
                        path,
                        message: format!("{error:#}"),
                    })
                }
                (Ok(false), _) => {
                    OAuthBindingState::ReauthRequired(OAuthBindingIssue::CredentialMissing { path })
                }
            };
        };
        match super::auth::official::account_id_at(&path) {
            Ok(Some(found)) if found == expected => OAuthBindingState::Ready {
                account_id: Some(found),
            },
            Ok(found) => OAuthBindingState::ReauthRequired(OAuthBindingIssue::AccountChanged {
                expected: expected.to_owned(),
                found,
            }),
            Err(error) => OAuthBindingState::ReauthRequired(OAuthBindingIssue::Unreadable {
                path,
                message: format!("{error:#}"),
            }),
        }
    }
}

/// Result of reading a bound credential file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OAuthBindingState {
    Ready { account_id: Option<String> },
    ReauthRequired(OAuthBindingIssue),
}

impl OAuthBindingState {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Why a bound credential cannot be used as-is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OAuthBindingIssue {
    /// The source holds no login at all (signed out, or never signed in).
    CredentialMissing { path: PathBuf },
    /// The file exists but cannot be parsed.
    Unreadable { path: PathBuf, message: String },
    /// The login does not name an account, so it cannot match the binding.
    AccountUnverified { path: PathBuf },
    /// The source now holds a different account than the instance is bound to.
    AccountChanged {
        expected: String,
        found: Option<String>,
    },
}

impl OAuthBindingIssue {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CredentialMissing { .. } => "credential_missing",
            Self::Unreadable { .. } => "unreadable",
            Self::AccountUnverified { .. } => "account_unverified",
            Self::AccountChanged { .. } => "account_changed",
        }
    }
}
