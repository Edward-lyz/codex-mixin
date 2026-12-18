//! Passive Codex primary ChatGPT account tracking and projection.
//!
//! When Codex CLI / Codex App is signed into a ChatGPT account, Mixin passively
//! tracks that active account:
//! - If an existing `openai` provider already holds the same `account_id`
//!   (whether Mixin-owned OAuth or a previously adopted external Codex entry),
//!   it receives the primary marker without overwriting its credential source.
//! - If no provider holds that account yet, Mixin automatically adopts it as an
//!   `ExternalCodex` provider so bare official models work immediately.
//! - If the user removes the active primary provider, suppression is scoped to
//!   that single Codex login session (`suppressed_account_id`): staying on the
//!   same account keeps it suppressed, while switching accounts or signing out
//!   clears the suppression.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ModelOrder;
use super::auth::official::OfficialLoginMetadata;
use super::local_oauth::PENDING_REFRESH;
use super::oauth_binding::{OAuthCredentialSource, ProviderOAuthBinding};
use super::spec::ProviderPreset;
use super::types::{ModelSelectionMode, ProviderDefinition, validate_provider_id};

/// Maximum length for the slug derived from a ChatGPT email local part when
/// allocating a readable ID for an auto-adopted Codex account.
const MAX_EMAIL_SLUG_LEN: usize = 20;

/// Pin the account of a stored version 2 named OpenAI account, without touching
/// its cached models.
///
/// The login is read next to `config_path`, never from the process-wide config
/// location, so reading an alternate configuration or importing one cannot
/// adopt this machine's named accounts. An unreadable or invalid login leaves
/// the instance unbound.
pub fn backfill_named_openai_bindings(providers: &mut [ProviderDefinition], config_path: &Path) {
    for provider in providers.iter_mut() {
        if provider.preset_id.as_deref() != Some("openai") || provider.oauth.is_some() {
            continue;
        }
        if validate_provider_id(&provider.id).is_err() {
            continue;
        }
        let path = crate::platform::oauth::account_oauth_path_at(config_path, &provider.id);
        match super::auth::official::account_id_at(&path) {
            Ok(Some(account_id)) => {
                provider.oauth = Some(ProviderOAuthBinding::new(
                    OAuthCredentialSource::Account,
                    Some(account_id),
                ));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                provider = %provider.id,
                error = %format!("{error:#}"),
                "legacy OpenAI login is unreadable; the account stays unbound"
            ),
        }
    }
}

/// Which OpenAI provider currently holds the active Codex primary marker, or
/// which single Codex login session the user explicitly suppressed by removing
/// its provider.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DefaultOpenAiAccount {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suppressed: bool,
    /// Account identity active when the user removed the primary provider.
    /// Scopes suppression to that account/session so switching accounts or
    /// signing out clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed_account_id: Option<String>,
}

impl DefaultOpenAiAccount {
    pub fn new(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            suppressed: false,
            suppressed_account_id: None,
        }
    }

    pub fn is_suppressed(&self) -> bool {
        self.suppressed
    }

    pub fn suppressed_account_id(&self) -> Option<&str> {
        self.suppressed
            .then_some(self.suppressed_account_id.as_deref())
            .flatten()
    }

    /// Whether auto-adoption is suppressed for a Codex login holding `account_id`.
    ///
    /// Legacy v1.0.8 tombstones carried `suppressed: true` without an account ID;
    /// once a concrete account ID is observed, they are healed automatically so
    /// switching or re-signing in is never permanently blocked.
    pub fn is_suppressed_for(&self, account_id: Option<&str>) -> bool {
        if !self.suppressed {
            return false;
        }
        match (&self.suppressed_account_id, account_id) {
            (Some(suppressed), Some(observed)) => suppressed == observed,
            (None, None) => true,
            _ => false,
        }
    }

    /// Instance ID this mapping points at, unless suppressed.
    pub fn instance_id(&self) -> Option<&str> {
        (!self.suppressed).then_some(self.provider_id.as_str())
    }

    /// Remember the instance that now holds the primary marker.
    pub fn bind(&mut self, provider_id: impl Into<String>) {
        self.provider_id = provider_id.into();
        self.suppressed = false;
        self.suppressed_account_id = None;
    }

    /// Tombstone the mapping for the current Codex login session.
    pub fn suppress_account(&mut self, account_id: Option<String>) {
        self.suppressed = true;
        self.suppressed_account_id = account_id;
    }

    /// Tombstone without a known account ID (only for account-less logins).
    pub fn suppress(&mut self) {
        self.suppress_account(None);
    }
}

/// The legacy default login found on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyDefaultAccount {
    pub source: OAuthCredentialSource,
    pub account_id: Option<String>,
}

/// Non-secret snapshot of a local ChatGPT OAuth login used for passive
/// primary-account reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ObservedOpenAiLogin {
    source: OAuthCredentialSource,
    account_id: Option<String>,
    plan_type: Option<String>,
    email: Option<String>,
}

impl ObservedOpenAiLogin {
    fn from_metadata(source: OAuthCredentialSource, meta: OfficialLoginMetadata) -> Self {
        Self {
            source,
            account_id: meta.account_id,
            plan_type: meta.plan_type,
            email: meta.email,
        }
    }

    fn as_legacy(&self) -> LegacyDefaultAccount {
        LegacyDefaultAccount {
            source: self.source,
            account_id: self.account_id.clone(),
        }
    }
}

/// Inspect the pre-provider default login without writing anything.
///
/// The order matches the legacy lookup: Mixin's own login first, then the Codex
/// CLI login (file, or its macOS Keychain entry when the file is absent).
pub fn inspect_legacy_default_account(config_path: &Path) -> Option<LegacyDefaultAccount> {
    inspect_legacy_main_account(config_path).or_else(inspect_legacy_external_codex)
}

/// Inspect only Mixin's own login, which lives next to `config_path`.
pub fn inspect_legacy_main_account(config_path: &Path) -> Option<LegacyDefaultAccount> {
    inspect_main_login(config_path).map(|observed| observed.as_legacy())
}

fn inspect_main_login(config_path: &Path) -> Option<ObservedOpenAiLogin> {
    let main = crate::platform::oauth::oauth_path_at(config_path, "official");
    if !main.is_file() {
        return None;
    }
    match super::auth::official::login_metadata_at(&main) {
        Ok(Some(meta)) => Some(ObservedOpenAiLogin::from_metadata(
            OAuthCredentialSource::Main,
            meta,
        )),
        Ok(None) => Some(ObservedOpenAiLogin {
            source: OAuthCredentialSource::Main,
            account_id: None,
            plan_type: None,
            email: None,
        }),
        Err(error) => {
            tracing::warn!(
                path = %main.display(),
                error = %format!("{error:#}"),
                "existing OpenAI login is unreadable; the default account needs re-authorization"
            );
            Some(ObservedOpenAiLogin {
                source: OAuthCredentialSource::Main,
                account_id: None,
                plan_type: None,
                email: None,
            })
        }
    }
}

enum ExternalCodexProbe {
    Present(ObservedOpenAiLogin),
    Absent,
    /// Reading the file or macOS Keychain failed transiently (e.g. timeout or
    /// permission error). Callers must not interpret this as a Codex sign-out.
    Unreadable {
        file_exists: bool,
    },
}

/// Inspect the Codex CLI login (file, or its macOS Keychain entry).
fn probe_external_codex_login() -> ExternalCodexProbe {
    let external = crate::platform::oauth::codex_auth_path();
    match super::auth::official::login_metadata_at(&external) {
        Ok(Some(meta)) => ExternalCodexProbe::Present(ObservedOpenAiLogin::from_metadata(
            OAuthCredentialSource::ExternalCodex,
            meta,
        )),
        // A Codex config that only carries `OPENAI_API_KEY` or has no tokens
        // is not a ChatGPT login.
        Ok(None) => ExternalCodexProbe::Absent,
        Err(error) => {
            tracing::warn!(
                path = %external.display(),
                error = %format!("{error:#}"),
                "local Codex login is unreadable; keeping current state"
            );
            ExternalCodexProbe::Unreadable {
                file_exists: external.is_file(),
            }
        }
    }
}

fn inspect_legacy_external_codex() -> Option<LegacyDefaultAccount> {
    match probe_external_codex_login() {
        ExternalCodexProbe::Present(observed) => Some(observed.as_legacy()),
        ExternalCodexProbe::Unreadable { file_exists: true } => Some(LegacyDefaultAccount {
            source: OAuthCredentialSource::ExternalCodex,
            account_id: None,
        }),
        ExternalCodexProbe::Absent | ExternalCodexProbe::Unreadable { file_exists: false } => None,
    }
}

/// Allocate the instance ID for the migrated default account.
///
/// `openai` is preferred; an existing user instance keeps that name, so the
/// account moves to `openai-codex` and then a numbered suffix.
pub fn allocate_default_provider_id<'a>(existing: impl IntoIterator<Item = &'a str>) -> String {
    let existing: HashSet<&str> = existing.into_iter().collect();
    if !existing.contains("openai") {
        return "openai".to_owned();
    }
    allocate_suffixed_id(&existing, "openai-codex")
}

fn allocate_suffixed_id(existing: &HashSet<&str>, base: &str) -> String {
    if !existing.contains(base) {
        return base.to_owned();
    }
    let mut index = 2u32;
    loop {
        let candidate = format!("{base}-{index}");
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

fn sanitize_slug(raw: &str, max_len: usize) -> Option<String> {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if slug.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn allocate_codex_provider_id<'a>(
    existing: impl IntoIterator<Item = &'a str>,
    observed: &ObservedOpenAiLogin,
) -> String {
    let existing: HashSet<&str> = existing.into_iter().collect();
    if !existing.contains("openai") {
        return "openai".to_owned();
    }
    if let Some(plan) = observed
        .plan_type
        .as_deref()
        .and_then(|plan| sanitize_slug(plan, MAX_EMAIL_SLUG_LEN))
    {
        let candidate = format!("openai-{plan}");
        if validate_provider_id(&candidate).is_ok() && !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    if let Some(local) = observed
        .email
        .as_deref()
        .and_then(|email| email.split('@').next())
        .and_then(|local| sanitize_slug(local, MAX_EMAIL_SLUG_LEN))
    {
        let candidate = format!("openai-{local}");
        if validate_provider_id(&candidate).is_ok() && !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    allocate_suffixed_id(&existing, "openai-codex")
}

fn codex_display_name(provider_id: &str, observed: &ObservedOpenAiLogin) -> String {
    if provider_id == "openai" {
        return String::new();
    }
    if let Some(plan) = observed.plan_type.as_deref() {
        let mut chars = plan.chars();
        if let Some(first) = chars.next() {
            let label = format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
            return format!("ChatGPT {label}");
        }
    }
    String::new()
}

/// Build the provider instance for an adopted ChatGPT account.
///
/// The explicit model selection mode preserves the old distinction: an unset
/// `official_selected_models` means "no restriction" (`All`), while an explicit
/// list - including an empty one - means exactly those models.
pub fn default_openai_instance(
    provider_id: &str,
    legacy: &LegacyDefaultAccount,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
) -> ProviderDefinition {
    build_openai_instance(
        provider_id,
        "",
        legacy,
        selected_models,
        model_order,
        model_context_overrides,
    )
}

fn build_openai_instance(
    provider_id: &str,
    display_name: &str,
    legacy: &LegacyDefaultAccount,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
) -> ProviderDefinition {
    let mut provider = ProviderPreset::OpenAi.create(provider_id, display_name);
    provider.model_order = *model_order;
    provider.model_context_overrides = model_context_overrides.clone();
    match selected_models {
        Some(mut models) => {
            model_order.apply(&mut models);
            provider.selected_models = models;
            provider.model_selection = ModelSelectionMode::Selected;
        }
        None => {
            provider.selected_models = Vec::new();
            provider.model_selection = ModelSelectionMode::All;
        }
    }
    provider.oauth = Some(ProviderOAuthBinding::new(
        legacy.source,
        legacy.account_id.clone(),
    ));
    provider.cached_models.clear();
    provider.models_refreshed_at_ms = None;
    provider.models_refresh_error = Some(PENDING_REFRESH.to_owned());
    provider.enabled = true;
    provider
}

/// Check that the stored primary-account mapping and provider instances agree.
///
/// Multiple `ExternalCodex` instances may coexist (switched-away external
/// accounts stay offline in the provider list so switching back re-activates
/// them), and any `openai` provider (including Mixin-owned `Account` instances)
/// may hold the active Codex primary marker.
pub fn validate_default_openai_account(
    providers: &[ProviderDefinition],
    mapping: Option<&DefaultOpenAiAccount>,
) -> anyhow::Result<()> {
    let main_count = providers
        .iter()
        .filter(|provider| {
            provider
                .oauth
                .as_ref()
                .is_some_and(|binding| binding.source == OAuthCredentialSource::Main)
        })
        .count();
    anyhow::ensure!(
        main_count <= 1,
        "more than one provider is bound to Mixin's main ChatGPT login; only one instance may hold it"
    );
    match mapping {
        Some(mapping) if mapping.is_suppressed() => {}
        Some(mapping) => match providers
            .iter()
            .find(|provider| provider.id == mapping.provider_id)
        {
            Some(provider)
                if provider.preset_id.as_deref() == Some(ProviderPreset::OpenAi.as_str()) => {}
            Some(provider) => anyhow::bail!(
                "provider configuration records provider {} as the primary ChatGPT account, but it is not an OpenAI OAuth provider",
                provider.id
            ),
            None => anyhow::bail!(
                "provider configuration records provider {} as the primary ChatGPT account, but no instance with that ID exists",
                mapping.provider_id
            ),
        },
        None => {}
    }
    Ok(())
}

fn provider_matches_account(
    provider: &ProviderDefinition,
    expected: &str,
    config_path: &Path,
) -> bool {
    if provider.preset_id.as_deref() != Some(ProviderPreset::OpenAi.as_str()) {
        return false;
    }
    let Some(binding) = provider.oauth.as_ref() else {
        return false;
    };
    if binding.account_id.is_some() {
        return binding.account_matches(expected);
    }
    if binding.source.is_external() {
        return false;
    }
    let path = match binding.source {
        OAuthCredentialSource::Main => {
            crate::platform::oauth::oauth_path_at(config_path, "official")
        }
        OAuthCredentialSource::Account => {
            crate::platform::oauth::account_oauth_path_at(config_path, &provider.id)
        }
        OAuthCredentialSource::ExternalCodex => return false,
    };
    super::auth::official::account_id_at(&path)
        .ok()
        .flatten()
        .as_deref()
        == Some(expected)
}

fn find_matching_openai_provider(
    providers: &[ProviderDefinition],
    observed: &ObservedOpenAiLogin,
    config_path: &Path,
) -> Option<String> {
    if let Some(expected) = observed.account_id.as_deref() {
        // Prefer Mixin-owned OAuth accounts (Account/Main) over ExternalCodex
        // so an independent login keeps its own refreshable credentials.
        if let Some(owned) = providers.iter().find(|provider| {
            provider
                .oauth
                .as_ref()
                .is_none_or(|binding| !binding.source.is_external())
                && provider_matches_account(provider, expected, config_path)
        }) {
            return Some(owned.id.clone());
        }
        return providers
            .iter()
            .find(|provider| provider_matches_account(provider, expected, config_path))
            .map(|provider| provider.id.clone());
    }
    // Account-less logins match strictly within the same credential source so
    // an account-less Main login never duplicates itself or aliases ExternalCodex.
    providers
        .iter()
        .find(|provider| {
            provider.preset_id.as_deref() == Some(ProviderPreset::OpenAi.as_str())
                && provider.oauth.as_ref().is_some_and(|binding| {
                    binding.source == observed.source && binding.account_id.is_none()
                })
        })
        .map(|provider| provider.id.clone())
}

fn adopt_or_mark_observed(
    providers: &mut Vec<ProviderDefinition>,
    mapping: &mut Option<DefaultOpenAiAccount>,
    observed: &ObservedOpenAiLogin,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
    config_path: &Path,
) -> bool {
    if mapping
        .as_ref()
        .is_some_and(|current| current.is_suppressed_for(observed.account_id.as_deref()))
    {
        return false;
    }
    if let Some(matched_id) = find_matching_openai_provider(providers, observed, config_path) {
        let next = Some(DefaultOpenAiAccount::new(matched_id));
        if *mapping != next {
            *mapping = next;
            return true;
        }
        return false;
    }
    let provider_id = allocate_codex_provider_id(
        providers.iter().map(|provider| provider.id.as_str()),
        observed,
    );
    let display_name = codex_display_name(&provider_id, observed);
    let legacy = observed.as_legacy();
    let instance = build_openai_instance(
        &provider_id,
        &display_name,
        &legacy,
        selected_models,
        model_order,
        model_context_overrides,
    );
    providers.push(instance);
    *mapping = Some(DefaultOpenAiAccount::new(provider_id));
    true
}

/// Reconcile the passive Codex primary ChatGPT account marker in memory.
///
/// Returns `true` if `providers` or `mapping` changed. Nothing is written to
/// disk here; callers decide whether this read stays read-only (`providers list`)
/// or persists (explicit writes and the gateway watcher).
pub fn reconcile_default_openai_account(
    providers: &mut Vec<ProviderDefinition>,
    mapping: &mut Option<DefaultOpenAiAccount>,
    selected_models: Option<Vec<String>>,
    model_order: &ModelOrder,
    model_context_overrides: &BTreeMap<String, u64>,
    config_path: &Path,
    include_external_codex: bool,
) -> anyhow::Result<bool> {
    validate_default_openai_account(providers, mapping.as_ref())?;
    let external_absent = if include_external_codex {
        match probe_external_codex_login() {
            ExternalCodexProbe::Present(codex) => {
                return Ok(adopt_or_mark_observed(
                    providers,
                    mapping,
                    &codex,
                    selected_models,
                    model_order,
                    model_context_overrides,
                    config_path,
                ));
            }
            ExternalCodexProbe::Unreadable { file_exists } => {
                // Transient Keychain or file-read failures must never be
                // mistaken for a Codex sign-out; preserve any existing mapping.
                if mapping.is_some() || !file_exists {
                    return Ok(false);
                }
                let unreadable = ObservedOpenAiLogin {
                    source: OAuthCredentialSource::ExternalCodex,
                    account_id: None,
                    plan_type: None,
                    email: None,
                };
                return Ok(adopt_or_mark_observed(
                    providers,
                    mapping,
                    &unreadable,
                    selected_models,
                    model_order,
                    model_context_overrides,
                    config_path,
                ));
            }
            ExternalCodexProbe::Absent => true,
        }
    } else {
        false
    };
    let main = inspect_main_login(config_path);
    let mut changed = false;
    if let Some(current) = mapping.as_ref() {
        if current.is_suppressed() {
            let suppresses_main = main.as_ref().is_some_and(|main_login| {
                current.is_suppressed_for(main_login.account_id.as_deref())
            });
            // Clear suppression when Codex explicitly signed out or when a
            // concrete Main login exists that is not suppressed (including
            // healing legacy v1.0.8 account-less tombstones).
            if (external_absent && !suppresses_main) || (main.is_some() && !suppresses_main) {
                *mapping = None;
                changed = true;
            }
        } else if external_absent {
            let points_to_main = providers.iter().any(|provider| {
                provider.id == current.provider_id
                    && provider
                        .oauth
                        .as_ref()
                        .is_some_and(|binding| binding.source == OAuthCredentialSource::Main)
            });
            if !points_to_main {
                *mapping = None;
                changed = true;
            }
        }
    }
    if mapping.is_none()
        && let Some(main_login) = main
    {
        changed |= adopt_or_mark_observed(
            providers,
            mapping,
            &main_login,
            selected_models,
            model_order,
            model_context_overrides,
            config_path,
        );
    }
    Ok(changed)
}

/// Read the active Codex login's account ID without touching Mixin's own login.
pub fn current_external_codex_account_id() -> Option<String> {
    match probe_external_codex_login() {
        ExternalCodexProbe::Present(observed) => observed.account_id,
        ExternalCodexProbe::Absent | ExternalCodexProbe::Unreadable { .. } => None,
    }
}

/// Probe a non-secret fingerprint of the active Codex login for change detection.
/// Propagates transient file/Keychain errors so callers never treat errors as sign-out.
pub fn probe_external_codex_fingerprint() -> anyhow::Result<Option<String>> {
    let external = crate::platform::oauth::codex_auth_path();
    super::auth::official::login_fingerprint_at(&external)
}
