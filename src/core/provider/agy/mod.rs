//! Account-scoped Antigravity discovery and measured quota windows.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crate::error::ErrorReason;
use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use serde_json::Value;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

use super::{ProviderDefinition, ProviderModel, ProviderProtocol, ProviderRuntime};

pub(super) const PRESET_ID: &str = "agy";

/// Model id suffixes that select a reasoning effort in the AGY catalogue.
pub(crate) const EFFORT_SUFFIXES: [(&str, &str); 8] = [
    ("-low", "low"),
    ("-medium", "medium"),
    ("-high", "high"),
    ("-xhigh", "xhigh"),
    ("-max", "max"),
    ("-none", "none"),
    ("-minimal", "low"),
    ("-ultra", "max"),
];

pub(crate) fn split_effort_suffix(id: &str) -> (&str, Option<&'static str>) {
    let lower = id.to_ascii_lowercase();
    for (suffix, level) in EFFORT_SUFFIXES {
        if lower.ends_with(suffix) && id.len() > suffix.len() {
            return (&id[..id.len() - suffix.len()], Some(level));
        }
    }
    (id, None)
}

pub(crate) fn effort_rank(level: &str) -> u8 {
    match level {
        "none" => 0,
        "low" => 1,
        "medium" => 2,
        "high" => 3,
        "xhigh" => 4,
        "max" => 5,
        _ => 6,
    }
}

fn display_name_priority(level: Option<&str>) -> u8 {
    match level {
        None => 0,
        Some("medium") => 1,
        Some("high") => 2,
        Some("low") => 3,
        Some("xhigh") => 4,
        Some("max") => 5,
        Some("none") => 6,
        Some(_) => 7,
    }
}

fn strip_display_effort_suffix(label: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind('(')
        && trimmed.ends_with(')')
    {
        let inner = trimmed[open + 1..trimmed.len() - 1].trim();
        let is_effort = matches!(
            inner.to_ascii_lowercase().as_str(),
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
        );
        if is_effort {
            let head = trimmed[..open].trim_end();
            if !head.is_empty() {
                return head.to_owned();
            }
        }
    }
    trimmed.to_owned()
}

fn merge_capability(current: Option<bool>, incoming: Option<bool>) -> Option<bool> {
    match (current, incoming) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        (None, None) => None,
    }
}

#[derive(Debug)]
pub(super) struct AgyAdapter;

pub(super) static ADAPTER: AgyAdapter = AgyAdapter;

impl super::adapter::ProviderAdapter for AgyAdapter {
    /// The personal Antigravity transport speaks the Gemini wire through the
    /// CLI. Pinning the protocol keeps a manually selected protocol from
    /// bypassing the Gemini-shaped request the CLI receives.
    fn protocol_for_model(&self, _def: &ProviderDefinition, _model: &str) -> ProviderProtocol {
        ProviderProtocol::GoogleGemini
    }

    fn wire_policy_for_model(&self, def: &ProviderDefinition, model: &str) -> super::WirePolicy {
        let mut policy = super::adapter::base_wire_policy(def, model);
        // The CLI owns the conversation; there is no HTTP fallback.
        policy.resume_conversation = true;
        policy
    }
}

pub(crate) fn require_native_account(provider: &ProviderDefinition) -> anyhow::Result<()> {
    ensure!(
        provider.auth.api_key.trim().is_empty(),
        "local AGY OAuth cannot represent a provider configured with an explicit API key"
    );
    let url = reqwest::Url::parse(&provider.base_url)?;
    ensure!(
        url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && matches!(
                url.host_str(),
                Some("daily-cloudcode-pa.googleapis.com" | "cloudcode-pa.googleapis.com")
            ),
        "local AGY authentication is restricted to the supported Google HTTPS endpoints"
    );
    Ok(())
}

pub(crate) async fn discover_models(
    client: &reqwest::Client,
    definition: &ProviderDefinition,
    provider: &ProviderRuntime,
) -> anyhow::Result<Vec<ProviderModel>> {
    let headers = auth_headers(definition).await?;
    let project = match headers.as_ref() {
        Some(headers) => project_id(client, provider, headers).await?,
        None => "aicode-consumers".to_owned(),
    };
    let value = fetch_json(
        client,
        provider,
        headers,
        "fetchAvailableModels",
        Some(serde_json::json!({"project": project})),
    )
    .await?;
    parse_models(&value)
}

type ProjectCache = HashMap<(String, reqwest::header::HeaderValue), (Instant, String)>;
static PROJECTS: LazyLock<std::sync::Mutex<ProjectCache>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
const PROJECT_CACHE_LIMIT: usize = 16;
const PROJECT_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

pub(crate) async fn project_id(
    client: &reqwest::Client,
    provider: &ProviderRuntime,
    headers: &reqwest::header::HeaderMap,
) -> anyhow::Result<String> {
    let authorization = headers
        .get(reqwest::header::AUTHORIZATION)
        .context("AGY OAuth authorization is missing")?
        .clone();
    let key = (provider.definition().base_url.clone(), authorization);
    {
        let cache = PROJECTS
            .lock()
            .map_err(|_| anyhow::anyhow!("AGY project cache lock failed"))?;
        if let Some((_, project)) = cache
            .get(&key)
            .filter(|(expires, _)| *expires > Instant::now())
        {
            return Ok(project.clone());
        }
    }
    let mut project = None;
    let mut rejection_reason = None;
    // Some accounts expose their project only through the account list.
    // loadCodeAssist is a POST RPC while listCloudAICompanionProjects is GET.
    for (operation, body) in [
        (
            "loadCodeAssist",
            Some(
                serde_json::json!({"metadata":{"ideType":"ANTIGRAVITY","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}}),
            ),
        ),
        ("listCloudAICompanionProjects", None),
    ] {
        let value = fetch_json(client, provider, Some(headers.clone()), operation, body).await?;
        ensure!(
            value.is_object(),
            "invalid AGY {operation} project response"
        );
        if let Some(plan) = extract_plan_tier(&value) {
            save_cached_plan(provider.definition().clone(), plan).await;
        }
        project = std::iter::once(&value)
            .chain(
                ["projects", "projectIds", "cloudaicompanionProjects"]
                    .into_iter()
                    .filter_map(|field| value.get(field).and_then(Value::as_array))
                    .flatten(),
            )
            .flat_map(|entry| {
                entry.as_str().into_iter().chain(
                    [
                        "antigravityProjectId",
                        "projectId",
                        "backendProjectId",
                        "userDefinedCloudaicompanionProject",
                        "cloudaicompanionProject",
                        "project",
                    ]
                    .into_iter()
                    .filter_map(|field| entry.get(field))
                    .filter_map(|value| {
                        value
                            .as_str()
                            .or_else(|| value.get("id").and_then(Value::as_str))
                    }),
                )
            })
            .map(str::trim)
            .find(|project| !project.is_empty() && !project.chars().any(char::is_control))
            .map(str::to_owned);
        if project.is_some() {
            break;
        }
        if rejection_reason.is_none() {
            rejection_reason = project_rejection_reason(&value);
        }
    }
    let project = match project {
        Some(project) => project,
        None => {
            if let Some(reason) = rejection_reason {
                bail!(
                    "AGY account has no Cloud Code project ({reason}); complete account onboarding before using the provider"
                );
            }
            bail!(
                "AGY account has no Cloud Code project in loadCodeAssist or listCloudAICompanionProjects; complete account onboarding before using the provider"
            );
        }
    };
    let mut cache = PROJECTS
        .lock()
        .map_err(|_| anyhow::anyhow!("AGY project cache lock failed"))?;
    cache.retain(|_, (expires, _)| *expires > Instant::now());
    if cache.len() >= PROJECT_CACHE_LIMIT
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (expires, _))| *expires)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(key, (Instant::now() + PROJECT_CACHE_TTL, project.clone()));
    Ok(project)
}

fn project_rejection_reason(value: &Value) -> Option<String> {
    value
        .pointer("/projectValidationError/message")
        .and_then(Value::as_str)
        .into_iter()
        .chain(
            value
                .get("ineligibleTiers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|tier| tier.get("reasonMessage").and_then(Value::as_str)),
        )
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(str::to_owned)
}

async fn auth_headers(
    definition: &ProviderDefinition,
) -> anyhow::Result<Option<reqwest::header::HeaderMap>> {
    if !definition.auth.api_key.trim().is_empty() {
        return Ok(None);
    }
    require_native_account(definition)?;
    Ok(Some(super::auth::agy::get_agy_headers(definition).await?))
}

async fn fetch_json(
    client: &reqwest::Client,
    provider: &ProviderRuntime,
    headers: Option<reqwest::header::HeaderMap>,
    operation: &str,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let url = reqwest::Url::parse(&provider.definition().base_url)?
        .join(&format!("/v1internal:{operation}"))?;
    let request = match body {
        Some(body) => client.post(url).json(&body),
        None => client.get(url),
    }
    .timeout(std::time::Duration::from_secs(20));
    let request = match headers {
        Some(headers) => request.headers(headers),
        None => provider.apply_auth(request),
    };
    let response = request.send().await?;
    ensure!(
        response.status().is_success(),
        ErrorReason::from_status(response.status())
            .error(format!("AGY {operation} returned {}", response.status()))
    );
    bounded_json(response, operation).await
}

pub(crate) async fn bounded_json(
    mut response: reqwest::Response,
    operation: &str,
) -> anyhow::Result<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_RESPONSE_BYTES,
            "AGY {operation} response exceeds 1 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).context("invalid AGY response JSON")
}

#[derive(Deserialize)]
struct ModelEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default, alias = "displayName")]
    label: Option<String>,
    #[serde(default, alias = "inputTokenLimit", alias = "maxTokens")]
    context_window: Option<u64>,
    #[serde(default, alias = "outputTokenLimit", alias = "maxOutputTokens")]
    max_output_tokens: Option<u64>,
    #[serde(default, alias = "supportsImages")]
    supports_image: Option<bool>,
    #[serde(default, alias = "supportsThinking")]
    supports_thinking: Option<bool>,
    #[serde(default)]
    supports_web_search: Option<bool>,
    #[serde(default)]
    supports_function_tools: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AgentModels {
    agent_model_sorts: Vec<AgentModelSort>,
    default_agent_model_id: Option<String>,
    web_search_model_ids: Option<HashSet<String>>,
}

#[derive(Deserialize)]
struct AgentModelSort {
    groups: Vec<AgentModelGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentModelGroup {
    model_ids: Vec<String>,
}

pub(crate) fn parse_models(value: &Value) -> anyhow::Result<Vec<ProviderModel>> {
    let agent_models = AgentModels::deserialize(value).context("invalid AGY agent model groups")?;
    let agent_model_ids = agent_models
        .agent_model_sorts
        .into_iter()
        .flat_map(|sort| sort.groups)
        .flat_map(|group| group.model_ids)
        .chain(agent_models.default_agent_model_id)
        .collect::<HashSet<_>>();
    let models = value
        .get("models")
        .context("AGY directory is missing models")?;
    let entries: Vec<(Option<String>, ModelEntry)> = match models {
        Value::Array(models) => models
            .iter()
            .map(|model| serde_json::from_value(model.clone()).map(|entry| (None, entry)))
            .collect::<Result<_, _>>()?,
        Value::Object(models) => models
            .iter()
            .map(|(id, model)| {
                serde_json::from_value(model.clone()).map(|entry| (Some(id.clone()), entry))
            })
            .collect::<Result<_, _>>()?,
        _ => anyhow::bail!("AGY models must be an array or object"),
    };
    let mut ids = HashSet::new();
    let mut groups: Vec<(String, Vec<ModelVariant>)> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    for (key, entry) in entries {
        let id = key
            .or_else(|| entry.id.clone())
            .context("AGY model is missing its upstream ID")?;
        ensure!(
            !id.trim().is_empty() && !id.chars().any(char::is_control),
            "invalid AGY model ID"
        );
        ensure!(ids.insert(id.clone()), "duplicate AGY model ID: {id}");
        ensure!(
            entry.context_window != Some(0) && entry.max_output_tokens != Some(0),
            "AGY model {id} has an invalid token limit"
        );
        // Native agent models use function calls, but the directory omits a
        // per-model tools flag. Keep unclassified models unknown.
        let supports_function_tools = entry
            .supports_function_tools
            .or_else(|| agent_model_ids.contains(&id).then_some(true));
        let supports_web_search = entry.supports_web_search.or_else(|| {
            agent_models
                .web_search_model_ids
                .as_ref()
                .map(|ids| ids.contains(&id))
        });
        let (base, level) = split_effort_suffix(&id);
        let base = base.to_owned();
        let index = *group_index.entry(base.clone()).or_insert_with(|| {
            groups.push((base, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(ModelVariant {
            id,
            level,
            entry,
            supports_function_tools,
            supports_web_search,
        });
    }
    let mut discovered = Vec::with_capacity(groups.len());
    for (id, mut variants) in groups {
        variants.sort_by_key(|variant| variant.level.map(effort_rank).unwrap_or(0));
        let display_name = variants
            .iter()
            .filter_map(|variant| {
                variant
                    .entry
                    .label
                    .as_deref()
                    .map(|label| (display_name_priority(variant.level), label))
            })
            .min_by_key(|(priority, _)| *priority)
            .map(|(_, label)| strip_display_effort_suffix(label));
        let context_window = variants
            .iter()
            .filter_map(|variant| variant.entry.context_window)
            .max();
        let max_output_tokens = variants
            .iter()
            .filter_map(|variant| variant.entry.max_output_tokens)
            .max();
        let mut supports_image = None;
        let mut supports_thinking = None;
        let mut supports_web_search = None;
        let mut supports_function_tools = None;
        for variant in &variants {
            supports_image = merge_capability(supports_image, variant.entry.supports_image);
            supports_thinking =
                merge_capability(supports_thinking, variant.entry.supports_thinking);
            supports_web_search =
                merge_capability(supports_web_search, variant.supports_web_search);
            supports_function_tools =
                merge_capability(supports_function_tools, variant.supports_function_tools);
        }
        let aliases = variants
            .iter()
            .map(|variant| variant.id.clone())
            .collect::<Vec<_>>();
        discovered.push(ProviderModel {
            id,
            aliases,
            display_name,
            protocol: Some(ProviderProtocol::GoogleGemini),
            context_window,
            max_output_tokens,
            supports_image,
            supports_thinking,
            supports_web_search,
            supports_function_tools,
            ..Default::default()
        });
    }
    Ok(discovered)
}

/// One directory entry before effort suffixes are folded into a base model.
struct ModelVariant {
    id: String,
    level: Option<&'static str>,
    entry: ModelEntry,
    supports_function_tools: Option<bool>,
    supports_web_search: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgyQuotaWindow {
    pub id: String,
    pub label: String,
    pub remaining_percent: f64,
    pub reset_at: Option<String>,
    pub window_seconds: Option<u64>,
}

/// The AGY summary exposes separate Gemini and third-party buckets. Do not
/// infer an unknown bucket from a display label or charge it across families.
pub(crate) fn quota_prefixes(id: &str) -> &'static [&'static str] {
    match id {
        "gemini-weekly" | "gemini-5h" => &["gemini-"],
        "3p-weekly" | "3p-5h" => &["claude-", "gpt-"],
        _ => &[],
    }
}

pub async fn fetch_agy_quota(provider: &ProviderDefinition) -> anyhow::Result<Vec<AgyQuotaWindow>> {
    let headers = auth_headers(provider).await?;
    let runtime = ProviderRuntime::new(provider.clone(), &|name| std::env::var(name).ok())?;
    let client = crate::platform::proxy::auto_proxy(reqwest::Client::builder()).build()?;
    quota_with_client(&client, &runtime, headers).await
}

pub(crate) async fn quota_with_client(
    client: &reqwest::Client,
    runtime: &ProviderRuntime,
    headers: Option<reqwest::header::HeaderMap>,
) -> anyhow::Result<Vec<AgyQuotaWindow>> {
    let report = fetch_json(
        client,
        runtime,
        headers,
        "retrieveUserQuotaSummary",
        Some(serde_json::json!({})),
    )
    .await?;
    if let Some(plan) = extract_plan_tier(&report) {
        save_cached_plan(runtime.definition().clone(), plan).await;
    }
    parse_quota(&report)
}

// 24-hour TTL for cached AGY plan tier so tier changes eventually refresh.
const PLAN_CACHE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

fn short_sha256_hex(parts: &[&str]) -> String {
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

fn plan_cache_path(provider_id: &str) -> std::path::PathBuf {
    // Hash provider_id so cache file names cannot traverse outside the OAuth state dir.
    let key = short_sha256_hex(&["agy-plan-id", provider_id]);
    crate::platform::oauth::oauth_path(&format!("agy-plan-{key}"))
}

fn account_fingerprint(provider: &ProviderDefinition) -> Option<String> {
    let token_path = if provider.is_legacy_oauth_instance() {
        crate::platform::oauth::agy_auth_path()
    } else {
        provider.owned_oauth_path()
    };
    if let Some(path) = token_path
        && let Ok(bytes) = std::fs::read(&path)
        && let Ok(doc) = serde_json::from_slice::<Value>(&bytes)
        && let Some(token) = doc.get("token")
    {
        let secret = token
            .get("refresh_token")
            .or_else(|| token.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(secret) = secret {
            return Some(short_sha256_hex(&["agy-plan-account", secret]));
        }
    }
    provider
        .discovered_credential
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|fp| short_sha256_hex(&["agy-plan-discovered", fp]))
}

async fn save_cached_plan(provider: ProviderDefinition, plan: String) {
    let _ = tokio::task::spawn_blocking(move || {
        if provider.validate().is_err() {
            return;
        }
        let Some(fingerprint) = account_fingerprint(&provider) else {
            return;
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Ok(bytes) = serde_json::to_vec(&serde_json::json!({
            "plan": plan,
            "fingerprint": fingerprint,
            "updated_at_ms": now_ms,
        })) {
            let _ = crate::platform::oauth::save_oauth(&plan_cache_path(&provider.id), &bytes);
        }
    })
    .await;
}

pub(crate) fn cached_plan(provider: &ProviderDefinition) -> Option<String> {
    let current_fp = account_fingerprint(provider)?;
    let bytes = std::fs::read(plan_cache_path(&provider.id)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let cached_fp = value.get("fingerprint").and_then(Value::as_str)?;
    if cached_fp != current_fp {
        return None;
    }
    let updated_at_ms = value.get("updated_at_ms").and_then(Value::as_i64)?;
    let age_ms = chrono::Utc::now().timestamp_millis() - updated_at_ms;
    if age_ms > PLAN_CACHE_TTL_MS {
        return None;
    }
    value
        .get("plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned)
}

pub(crate) fn extract_plan_tier(value: &Value) -> Option<String> {
    for key in ["paidTier", "currentTier", "userTier"] {
        let Some(tier) = value.get(key) else {
            continue;
        };
        if let Some(plan) = normalize_agy_tier(tier) {
            return Some(plan);
        }
    }
    None
}

fn normalize_agy_tier(tier: &Value) -> Option<String> {
    let id = tier
        .as_str()
        .or_else(|| tier.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = tier
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let combined = format!(
        "{} {}",
        id.unwrap_or_default().to_ascii_lowercase(),
        name.unwrap_or_default().to_ascii_lowercase()
    );
    if combined.contains("ultra") {
        return Some("Ultra".to_owned());
    }
    if combined.contains("pro") {
        return Some("Pro".to_owned());
    }
    if combined.contains("enterprise") {
        return Some("Enterprise".to_owned());
    }
    if combined.contains("team") {
        return Some("Team".to_owned());
    }
    if combined.contains("standard") {
        return Some("Standard".to_owned());
    }
    if combined.contains("free") {
        return Some("Free".to_owned());
    }
    name.or(id).map(str::to_owned)
}

#[derive(Deserialize)]
struct QuotaGroup {
    #[serde(alias = "displayName")]
    name: String,
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
struct QuotaBucket {
    #[serde(default, rename = "bucketId")]
    id: Option<String>,
    #[serde(alias = "displayName")]
    name: Option<String>,
    window: Option<String>,
    #[serde(alias = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(alias = "resetTime")]
    reset_time: Option<String>,
    enabled: Option<bool>,
    disabled: Option<bool>,
}

// AGY can omit displayName or include the family in it. Prefer the structured
// window and keep legacy labels like "Weekly Limit Remaining" readable.
fn quota_label_and_span(group: &str, bucket: &str, period: Option<&str>) -> (String, Option<u64>) {
    let family = strip_suffix_ignore_case(group.trim(), "models");
    let family = family.split(" and ").next().unwrap_or(family).trim();
    // Older summaries may supply only "Gemini 4 Argon Weekly Limit".
    // Strip a complete family name, never a partial word.
    let mut window = [group.trim(), family]
        .into_iter()
        .find_map(|prefix| {
            let (head, tail) = bucket.split_at_checked(prefix.len())?;
            (head.eq_ignore_ascii_case(prefix) && tail.starts_with(char::is_whitespace))
                .then(|| tail.trim_start())
        })
        .unwrap_or(bucket);
    for suffix in ["remaining", "limit"] {
        window = strip_suffix_ignore_case(window, suffix);
    }
    let (label, span) = match period.unwrap_or(window).to_ascii_lowercase().as_str() {
        "five hour" | "five hours" | "5 hour" | "5 hours" | "5h" => ("5h", Some(5 * 3_600)),
        "weekly" | "week" | "7 day" | "7 days" | "7d" => ("7d", Some(7 * 86_400)),
        _ => (window, None),
    };
    if label.is_empty() {
        return (family.to_owned(), span);
    }
    (format!("{family} {label}"), span)
}

fn strip_suffix_ignore_case<'a>(text: &'a str, suffix: &str) -> &'a str {
    let split = text.len().saturating_sub(suffix.len());
    match (text.get(..split), text.get(split..)) {
        (Some(head), Some(tail)) if tail.eq_ignore_ascii_case(suffix) => head.trim_end(),
        _ => text,
    }
}

fn quota_field(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn parse_quota(value: &Value) -> anyhow::Result<Vec<AgyQuotaWindow>> {
    let groups: Vec<QuotaGroup> = serde_json::from_value(
        value
            .get("groups")
            .context("AGY usage is missing quota groups")?
            .clone(),
    )?;
    let mut windows = BTreeMap::new();
    for group in groups {
        ensure!(
            !group.name.trim().is_empty(),
            "AGY quota group has an empty name"
        );
        for bucket in group.buckets {
            if bucket.disabled == Some(true) || bucket.enabled == Some(false) {
                continue;
            }
            let period = quota_field(bucket.window.as_deref());
            let upstream_id = quota_field(bucket.id.as_deref());
            let name = quota_field(bucket.name.as_deref())
                .or(period)
                .or(upstream_id)
                .context("AGY quota bucket has no name, window or ID")?;
            let fraction = bucket
                .remaining_fraction
                .context("AGY quota bucket has no measured remaining fraction")?;
            ensure!(
                fraction.is_finite() && (0.0..=1.0).contains(&fraction),
                "invalid AGY quota fraction"
            );
            if let Some(reset) = &bucket.reset_time {
                chrono::DateTime::parse_from_rfc3339(reset)
                    .context("invalid AGY quota reset time")?;
            }
            let id = upstream_id
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/{name}", group.name));
            let (label, window_seconds) = quota_label_and_span(&group.name, name, period);
            let window = AgyQuotaWindow {
                id: id.clone(),
                label,
                remaining_percent: fraction * 100.0,
                reset_at: bucket.reset_time,
                window_seconds,
            };
            ensure!(
                windows.insert(id, window).is_none(),
                "duplicate AGY quota bucket"
            );
        }
    }
    ensure!(
        !windows.is_empty(),
        "AGY returned no measured quota windows"
    );
    Ok(windows.into_values().collect())
}
