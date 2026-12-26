//! Read-only discovery of supported local AI-coding logins (AGY, Kiro,
//! Claude Code).
//!
//! Discovery never touches the network and never writes the external
//! credential files. A discovered account becomes an ordinary provider built
//! from its preset, tagged with `discovered_credential`.
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde_json::Value;

use super::spec::ProviderPreset;
use super::types::ProviderDefinition;

const MAX_CREDENTIAL_BYTES: u64 = 1024 * 1024;
/// Claude Code's global state file also stores per-project history.
const MAX_CLAUDE_STATE_BYTES: u64 = 16 * 1024 * 1024;
const IGNORE_FILE: &str = "discovery-ignored";
pub(crate) const PENDING_REFRESH: &str = "model directory pending refresh";
const TOKEN_MARGIN_SECONDS: i64 = 180;

/// Presets whose local login Mixin adopts automatically.
const AUTO_PRESETS: [ProviderPreset; 5] = [
    ProviderPreset::Agy,
    ProviderPreset::Kiro,
    ProviderPreset::ClaudeCode,
    ProviderPreset::GeminiCli,
    ProviderPreset::Copilot,
];

/// Whether `preset` participates in automatic local OAuth discovery.
pub fn is_auto_preset(preset: ProviderPreset) -> bool {
    AUTO_PRESETS.contains(&preset)
}

/// Where the supported logins and the ignore list live; injectable for tests.
#[derive(Clone, Debug)]
pub(crate) struct Locations {
    agy: Option<PathBuf>,
    kiro: PathBuf,
    kiro_cli: Option<PathBuf>,
    claude_cli: Option<PathBuf>,
    claude_login: [PathBuf; 2],
    /// Read on first use: the probe may start the user's login shell.
    claude_token: std::cell::OnceCell<Option<String>>,
    gemini_cli: PathBuf,
    copilot: std::cell::OnceCell<Option<(PathBuf, String)>>,
    ignore: PathBuf,
}

impl Locations {
    pub(crate) fn current() -> Self {
        Self {
            agy: crate::platform::oauth::agy_auth_path(),
            kiro: crate::platform::oauth::kiro_auth_path(),
            kiro_cli: crate::platform::oauth::kiro_cli_auth_path(),
            claude_cli: crate::platform::agent_cli::find_command("claude"),
            claude_login: crate::platform::oauth::claude_code_login_paths(),
            claude_token: std::cell::OnceCell::new(),
            gemini_cli: crate::platform::oauth::gemini_cli_oauth_path(),
            copilot: std::cell::OnceCell::new(),
            ignore: crate::platform::oauth::oauth_path(IGNORE_FILE),
        }
    }

    fn claude_token(&self) -> Option<&str> {
        self.claude_token
            .get_or_init(crate::platform::oauth::claude_code_setup_token)
            .as_deref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LocalCredential {
    /// Stable identity of the signed-in account, never the secret itself.
    pub(crate) fingerprint: String,
}

/// Returns the account behind a usable local login, or `None` when the login
/// is absent, malformed or can neither be used nor refreshed.
pub(crate) fn inspect(preset: ProviderPreset, at: &Locations) -> Option<LocalCredential> {
    match preset {
        ProviderPreset::Agy => inspect_agy(at.agy.as_deref()?),
        ProviderPreset::Kiro => at
            .kiro_cli
            .as_deref()
            .and_then(|path| {
                let document = super::auth::kiro::cli_credentials(path).ok()??;
                inspect_kiro_document(&document)
            })
            .or_else(|| inspect_kiro(&at.kiro)),
        ProviderPreset::ClaudeCode => inspect_claude_code(at),
        ProviderPreset::GeminiCli => inspect_gemini_cli(&at.gemini_cli),
        ProviderPreset::Copilot => {
            let (_, token) = at
                .copilot
                .get_or_init(super::auth::copilot::discover_local_copilot_token)
                .as_ref()?;
            Some(LocalCredential {
                fingerprint: fingerprint(&["copilot", token]),
            })
        }
        _ => None,
    }
}

fn inspect_gemini_cli(path: &Path) -> Option<LocalCredential> {
    if !super::auth::gemini_cli::local_oauth_ready(path) {
        return None;
    }
    if let Some(dir) = path.parent() {
        let accounts_path = dir.join("google_accounts.json");
        if let Some(accounts) = read_json(&accounts_path)
            && let Some(active) = accounts.get("active")
        {
            let logged_out =
                active.is_null() || active.as_str().is_some_and(|value| value.trim().is_empty());
            let has_prior_accounts = accounts
                .get("old")
                .and_then(Value::as_array)
                .is_some_and(|old| !old.is_empty());
            let accounts_newer_than_creds = std::fs::metadata(&accounts_path)
                .and_then(|meta| meta.modified())
                .ok()
                .zip(
                    std::fs::metadata(path)
                        .and_then(|meta| meta.modified())
                        .ok(),
                )
                .is_some_and(|(accounts_mtime, creds_mtime)| accounts_mtime > creds_mtime);
            if logged_out && has_prior_accounts && accounts_newer_than_creds {
                return None;
            }
        }
        if let Some(settings) = read_json(&dir.join("settings.json"))
            && let Some(selected) = settings
                .pointer("/security/auth/selectedType")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            && selected != "oauth-personal"
        {
            return None;
        }
    }
    let document = read_json(path)?;
    let identity = text(&document, "id_token")
        .and_then(super::auth::oauth::decode_jwt_payload)
        .and_then(|claims| text(&claims, "sub").map(str::to_owned))
        .or_else(|| text(&document, "refresh_token").map(str::to_owned))
        .or_else(|| text(&document, "access_token").map(str::to_owned))?;
    Some(LocalCredential {
        fingerprint: fingerprint(&["gemini-cli", &identity]),
    })
}

fn read_json(path: &Path) -> Option<Value> {
    read_json_capped(path, MAX_CREDENTIAL_BYTES)
}

fn read_json_capped(path: &Path, limit: u64) -> Option<Value> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut raw = Vec::new();
    file.take(limit + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > limit {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

// Use only the identity selected for this CLI process. A usable login alone
// is insufficient evidence that two replies belong to the same account.
pub(crate) fn claude_allowance_owner(profile: Option<&Path>, token: &str) -> Option<String> {
    if !token.trim().is_empty() {
        return Some(fingerprint(&["claude-allowance-token", token.trim()]));
    }
    let [credentials, state] = if let Some(profile) = profile {
        [
            profile.join(".credentials.json"),
            profile.join(".claude.json"),
        ]
    } else {
        if let Ok(token) = std::env::var(super::claude_code::TOKEN_ENV)
            && !token.trim().is_empty()
        {
            return Some(fingerprint(&["claude-allowance-token", token.trim()]));
        }
        crate::platform::oauth::claude_code_login_paths()
    };
    if let Some(document) = read_json_capped(&state, MAX_CLAUDE_STATE_BYTES)
        && let Some(account) = document.get("oauthAccount")
        && let Some(id) = text(account, "accountUuid")
    {
        return Some(fingerprint(&[
            "claude-allowance-account",
            id,
            text(account, "organizationUuid").unwrap_or_default(),
        ]));
    }
    // Some native CLI logins have no account UUID. A refresh token rotation
    // then invalidates the snapshot, even if it was a same-account refresh.
    let document = read_json(&credentials)?;
    Some(fingerprint(&[
        "claude-allowance-refresh",
        text(document.get("claudeAiOauth")?, "refreshToken")?,
    ]))
}

/// Mixin runs the official CLI, which keeps managing its own login; the
/// login only needs to exist. A setup token lives in the environment, an
/// interactive login in the credential file or the account state file.
fn inspect_claude_code(at: &Locations) -> Option<LocalCredential> {
    at.claude_cli.as_ref()?;
    if let Some(token) = at.claude_token() {
        return Some(LocalCredential {
            fingerprint: fingerprint(&["claude-code", token]),
        });
    }
    let [credentials, state] = &at.claude_login;
    let account = read_json_capped(state, MAX_CLAUDE_STATE_BYTES)
        .and_then(|document| text(document.get("oauthAccount")?, "accountUuid").map(str::to_owned));
    let signed_in = account.is_some()
        || read_json(credentials).is_some_and(|document| {
            document
                .get("claudeAiOauth")
                .is_some_and(|oauth| text(oauth, "refreshToken").is_some())
        });
    signed_in.then(|| LocalCredential {
        fingerprint: fingerprint(&["claude-code", account.as_deref().unwrap_or("default")]),
    })
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn unexpired(value: &Value, key: &str) -> bool {
    text(value, key)
        .and_then(|expiry| chrono::DateTime::parse_from_rfc3339(expiry).ok())
        .is_some_and(|expiry| {
            expiry.timestamp() > chrono::Utc::now().timestamp() + TOKEN_MARGIN_SECONDS
        })
}

fn fingerprint(parts: &[&str]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        context.update(part.as_bytes());
        context.update(&[0]);
    }
    context.finish().as_ref()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn inspect_agy(path: &Path) -> Option<LocalCredential> {
    let document = read_json(path)?;
    if !matches!(
        text(&document, "auth_method"),
        None | Some("consumer" | "oauth" | "oauth-personal")
    ) {
        return None;
    }
    let token = document.get("token")?;
    let refresh = text(token, "refresh_token");
    let access = text(token, "access_token");
    if refresh.is_none() && !(access.is_some() && unexpired(token, "expiry")) {
        return None;
    }
    Some(LocalCredential {
        fingerprint: fingerprint(&["agy", refresh.or(access)?]),
    })
}

fn inspect_kiro(path: &Path) -> Option<LocalCredential> {
    let document = read_json(path)?;
    inspect_kiro_document(&document)
}

fn inspect_kiro_document(document: &Value) -> Option<LocalCredential> {
    let refresh = text(document, "refreshToken");
    let access = text(document, "accessToken");
    if refresh.is_none() && !(access.is_some() && unexpired(document, "expiresAt")) {
        return None;
    }
    // The refresh token rotates when Kiro renews the session, so identify the
    // account by profile or client registration instead.
    let identity = text(document, "profileArn")
        .or_else(|| text(document, "clientIdHash"))
        .or_else(|| text(document, "sourceKey"))
        .or_else(|| text(document, "provider"))
        .unwrap_or("default");
    Some(LocalCredential {
        fingerprint: fingerprint(&["kiro", identity]),
    })
}

fn ignored_at(at: &Locations) -> Vec<String> {
    std::fs::read(&at.ignore)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

/// Remember (or forget) that the user removed an auto-discovered account.
pub fn set_preset_ignored(preset_id: &str, ignored: bool) -> anyhow::Result<()> {
    set_ignored_at(&Locations::current(), preset_id, ignored)
}

/// Whether automatic local OAuth discovery for `preset_id` is currently ignored.
pub fn is_preset_ignored(preset_id: &str) -> bool {
    ignored_at(&Locations::current())
        .iter()
        .any(|entry| entry == preset_id)
}

fn set_ignored_at(at: &Locations, preset_id: &str, ignored: bool) -> anyhow::Result<()> {
    let mut entries = ignored_at(at);
    let present = entries.iter().any(|entry| entry == preset_id);
    if present == ignored {
        return Ok(());
    }
    if ignored {
        entries.push(preset_id.to_owned());
    } else {
        entries.retain(|entry| entry != preset_id);
    }
    crate::platform::oauth::save_oauth(&at.ignore, &serde_json::to_vec(&entries)?)
        .context("save ignored discovered providers")
}

/// Providers found in local logins that no stored provider already covers.
/// A configured provider of the same preset wins, even when disabled.
pub fn discover(configured: &[ProviderDefinition]) -> anyhow::Result<Vec<ProviderDefinition>> {
    discover_at(&Locations::current(), configured)
}

fn discover_at(
    at: &Locations,
    configured: &[ProviderDefinition],
) -> anyhow::Result<Vec<ProviderDefinition>> {
    let ignored = ignored_at(at);
    let mut found = Vec::new();
    for preset in AUTO_PRESETS {
        let preset_id = preset.as_str();
        if configured.iter().any(|provider| {
            provider.id == preset.default_id() && provider.preset_id.as_deref() == Some(preset_id)
        }) || ignored.iter().any(|entry| entry == preset_id)
        {
            continue;
        }
        let Some(credential) = inspect(preset, at) else {
            continue;
        };
        let id = preset.default_id();
        ensure!(
            !configured.iter().any(|provider| provider.id == id),
            "cannot add the discovered {preset_id} login: provider id {id} is already used by a different provider"
        );
        // A setup token exists only in the shell that exported it; keep it so
        // the background service, which lacks that environment, can pass it
        // to the CLI.
        let token = match preset {
            ProviderPreset::ClaudeCode => at.claude_token().unwrap_or_default(),
            _ => "",
        };
        let mut provider = preset.create(id, token);
        provider.discovered_credential = Some(credential.fingerprint);
        provider.models_refresh_error = Some(PENDING_REFRESH.to_owned());
        found.push(provider);
    }
    Ok(found)
}

/// Applies discovery to a stored configuration: adds new accounts and resets
/// the model directory of an auto-discovered provider whose account changed.
/// Returns whether anything changed.
pub fn reconcile(providers: &mut Vec<ProviderDefinition>) -> anyhow::Result<bool> {
    reconcile_at(&Locations::current(), providers)
}

fn reconcile_at(at: &Locations, providers: &mut Vec<ProviderDefinition>) -> anyhow::Result<bool> {
    let mut changed = false;
    for provider in providers.iter_mut() {
        let Some(previous) = provider.discovered_credential.clone() else {
            continue;
        };
        let Some(preset) = provider
            .preset_id
            .as_deref()
            .and_then(|id| ProviderPreset::parse(id).ok())
        else {
            continue;
        };
        if provider.id != preset.default_id() {
            continue;
        }
        let Some(current) = inspect(preset, at) else {
            continue;
        };
        if current.fingerprint != previous {
            if preset == ProviderPreset::ClaudeCode
                && let Some(token) = at.claude_token()
            {
                provider.auth.api_key = token.to_owned();
            }
            provider.discovered_credential = Some(current.fingerprint);
            provider.cached_models.clear();
            provider.selected_models.clear();
            provider.new_models.clear();
            provider.models_refreshed_at_ms = None;
            provider.models_refresh_error = Some(PENDING_REFRESH.to_owned());
            changed = true;
        }
    }
    let added = discover_at(at, providers)?;
    changed |= !added.is_empty();
    providers.extend(added);
    Ok(changed)
}

/// Runtime view of the stored providers: persisted auto-discovered accounts
/// whose login disappeared are dropped, and unsaved discoveries are added.
pub fn runtime_providers(
    stored: Vec<ProviderDefinition>,
) -> anyhow::Result<Vec<ProviderDefinition>> {
    runtime_providers_at(&Locations::current(), stored)
}

fn runtime_providers_at(
    at: &Locations,
    stored: Vec<ProviderDefinition>,
) -> anyhow::Result<Vec<ProviderDefinition>> {
    let mut providers: Vec<ProviderDefinition> = stored
        .into_iter()
        .filter(|provider| {
            provider.discovered_credential.is_none()
                || provider.auth.is_configured()
                || provider
                    .preset_id
                    .as_deref()
                    .and_then(|id| ProviderPreset::parse(id).ok())
                    .is_some_and(|preset| provider.id != preset.default_id())
                || provider
                    .preset_id
                    .as_deref()
                    .and_then(|id| ProviderPreset::parse(id).ok())
                    .and_then(|preset| inspect(preset, at))
                    .is_some()
        })
        .collect();
    providers.extend(discover_at(at, &providers)?);
    Ok(providers)
}
