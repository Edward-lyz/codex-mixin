//! Passive local subscription plan detection for official OAuth/session providers.

use std::path::Path;

use serde_json::Value;

use super::types::ProviderDefinition;

const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;

/// Detect the account subscription plan for a provider without making network calls.
pub fn detect_provider_plan(provider: &ProviderDefinition) -> Option<String> {
    provider.validate().ok()?;
    match provider.preset_id.as_deref() {
        Some("openai") => detect_openai_plan(provider),
        Some("agy") => super::agy::cached_plan(provider),
        Some("claude-code") => detect_claude_plan(provider),
        _ if provider.id == "official" => detect_openai_plan(provider),
        _ => None,
    }
}

fn detect_openai_plan(provider: &ProviderDefinition) -> Option<String> {
    let path = provider
        .oauth_credential_path()
        .unwrap_or_else(crate::platform::oauth::official_auth_path);
    let meta = super::auth::official::login_metadata_at(&path)
        .ok()
        .flatten()?;
    normalize_plan_label(meta.plan_type.as_deref()?)
}

fn detect_claude_plan(provider: &ProviderDefinition) -> Option<String> {
    let [credentials, state] = if super::claude_code::uses_isolated_profile(&provider.id) {
        let profile = crate::platform::oauth::claude_code_account_config_dir(&provider.id);
        [
            profile.join(".credentials.json"),
            profile.join(".claude.json"),
        ]
    } else {
        crate::platform::oauth::claude_code_login_paths()
    };
    if let Some(doc) = read_json_capped(&credentials, MAX_STATE_BYTES)
        && let Some(oauth) = doc.get("claudeAiOauth")
        && let Some(plan) = claude_plan_from_object(oauth)
    {
        return Some(plan);
    }
    if let Some(doc) = read_json_capped(&state, MAX_STATE_BYTES)
        && let Some(account) = doc.get("oauthAccount")
        && let Some(plan) = claude_plan_from_object(account)
    {
        return Some(plan);
    }
    None
}

fn claude_plan_from_object(object: &Value) -> Option<String> {
    if let Some(tier) = text(object, "rateLimitTier")
        && let Some(plan) = normalize_claude_tier(tier)
    {
        return Some(plan);
    }
    for key in ["subscriptionType", "plan", "tier"] {
        if let Some(raw) = text(object, key)
            && let Some(plan) = normalize_plan_label(raw)
        {
            return Some(plan);
        }
    }
    None
}

fn normalize_claude_tier(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("max_20x") || lower.contains("max-20x") {
        return Some("Max 20x".to_owned());
    }
    if lower.contains("max_5x") || lower.contains("max-5x") {
        return Some("Max 5x".to_owned());
    }
    if lower.contains("max") {
        return Some("Max".to_owned());
    }
    if lower.contains("pro") {
        return Some("Pro".to_owned());
    }
    if lower.contains("enterprise") {
        return Some("Enterprise".to_owned());
    }
    if lower.contains("team") {
        return Some("Team".to_owned());
    }
    if lower.contains("free") {
        return Some("Free".to_owned());
    }
    None
}

fn normalize_plan_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "prolite" | "pro_lite" | "pro-lite" => "Pro Lite",
        "pro" => "Pro",
        "max" => "Max",
        "ultra" => "Ultra",
        "team" => "Team",
        "enterprise" => "Enterprise",
        "edu" => "Edu",
        _ => return Some(capitalize_first(trimmed)),
    };
    Some(normalized.to_owned())
}

fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn read_json_capped(path: &Path, limit: u64) -> Option<Value> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
