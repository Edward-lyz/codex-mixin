//! Which credential file backs a provider instance, and which account that
//! instance is bound to.
//!
//! The binding is stored on the provider so the credential source never has to
//! be guessed from the instance ID. Reads are strict: a binding only looks at
//! the file its source names, so a vanished main credential can never silently
//! fall back to an external Codex login (or the other way around).

use std::path::{Path, PathBuf};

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
        self.state_at(&self.path(provider_id))
    }

    /// The gateway pins a path at startup. Do not resolve it again from HOME.
    pub(crate) fn state_at(&self, path: &Path) -> OAuthBindingState {
        let issue = match super::auth::official::binding_login_at(path) {
            Err(error) => OAuthBindingIssue::Unreadable {
                path: path.to_owned(),
                message: format!("{error:#}"),
            },
            Ok(None) => OAuthBindingIssue::CredentialMissing {
                path: path.to_owned(),
            },
            // A workspace without an ID must stay anonymous. A switched-away
            // account must not inherit the new account's expiry or recovery.
            Ok(Some(login)) if login.account_id != self.account_id => match &self.account_id {
                Some(expected) => OAuthBindingIssue::AccountChanged {
                    expected: expected.clone(),
                    found: login.account_id,
                },
                None => OAuthBindingIssue::AccountUnverified {
                    path: path.to_owned(),
                },
            },
            Ok(Some(login))
                if login.expired && (self.source.is_external() || !login.has_refresh_token) =>
            {
                OAuthBindingIssue::AccessTokenExpired
            }
            Ok(Some(login)) => {
                return OAuthBindingState::Ready {
                    account_id: login.account_id,
                };
            }
        };
        OAuthBindingState::ReauthRequired(issue)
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
    /// The access token is past its expiry and Mixin cannot renew this login.
    AccessTokenExpired,
    /// The file exists but cannot be parsed.
    Unreadable { path: PathBuf, message: String },
    /// A previously account-less login now names an unverified account.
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
            Self::AccessTokenExpired => "access_token_expired",
            Self::Unreadable { .. } => "unreadable",
            Self::AccountUnverified { .. } => "account_unverified",
            Self::AccountChanged { .. } => "account_changed",
        }
    }
}
