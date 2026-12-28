//! Provider usage accounting and persistence for prompt-cache diagnostics.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, header};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

use crate::gateway_access::{GatewayClient, GatewayClientKeys};
use crate::provider::{ModelPrices, ProviderPreset};
use crate::usage::{
    PERSIST_BUSY_TIMEOUT, TurnLedger, TurnQuery, TurnUsage, UsageAggregateWrite, UsageSeriesBucket,
    UsageSeriesWindow, configure_usage_connection, enqueue_usage_aggregate, enqueue_usage_failure,
    ensure_usage_tables, flush_usage_writer,
};

const MAX_RECORDED_TTFT_MICROS: u64 = 50_000_000;
const MIN_RECORDED_OUTPUT_TOKENS: u64 = 100;

const CODEX_PRODUCTS: &[&str] = &[
    "codex",
    "codex desktop",
    "codex-app",
    "codex-tui",
    "codex_atlas",
    "codex_chatgpt_desktop",
    "codex_cli_rs",
    "codex_exec",
    "codex_vscode",
    "acp-extension-codex",
    "@agentclientprotocol/codex-acp",
];

// These model SDKs can prepend their own product name before the caller's.
// An arbitrary prefix does not qualify: its tail may describe something else.
const SDK_PRODUCTS: &[&str] = &[
    "ai-sdk",
    "anthropic",
    "asyncanthropic",
    "asyncopenai",
    "google-genai-sdk",
    "openai",
];

fn usage_client_from_product(user_agent: &str) -> Option<GatewayClient> {
    // Compare full product names, including Codex Desktop and the scoped
    // ACP adapter, without treating lookalike prefixes as the same client.
    if CODEX_PRODUCTS.iter().any(|product| {
        user_agent
            .strip_prefix(product)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    }) {
        return Some(GatewayClient::Codex);
    }
    let product = user_agent.split('/').next().unwrap_or_default().trim_end();
    match product {
        "claude-cli" | "claude-code" => Some(GatewayClient::Claude),
        "claude-desktop" | "claude desktop" => Some(GatewayClient::ClaudeDesktop),
        "dsh" | "deepseek-harness" => Some(GatewayClient::Dsh),
        "opencode" => Some(GatewayClient::OpenCode),
        "pi" | "pi-coding-agent" => Some(GatewayClient::Pi),
        "gemini-cli" | "geminicli" => Some(GatewayClient::framework("gemini")),
        "hermes-agent" => Some(GatewayClient::framework("hermes")),
        "mistermorph" => Some(GatewayClient::framework("morph")),
        "cline" => Some(GatewayClient::framework("cline")),
        "omp" => Some(GatewayClient::framework("omp")),
        "grok-shell" | "grok-pager" | "xai-grok-build" => Some(GatewayClient::framework("grok")),
        _ => None,
    }
}

fn usage_client_after_sdk(user_agent: &str) -> Option<GatewayClient> {
    let first = user_agent
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | ',' | '('))
        .next()?;
    if !SDK_PRODUCTS.contains(&first) {
        return None;
    }

    // Comments may contain product names, nested comments, or escaped
    // parentheses. Treat comments and commas as separators, not product text.
    let mut depth = 0usize;
    let mut escaped = false;
    let groups = user_agent.split(|ch| {
        if std::mem::take(&mut escaped) {
            return true;
        }
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => {
                depth -= 1;
                return true;
            }
            '\\' if depth > 0 => escaped = true,
            _ => {}
        }
        depth > 0 || ch == ','
    });
    for group in groups.filter(|group| !group.is_empty()) {
        let mut products = group.split_ascii_whitespace().peekable();
        while let Some(product) = products.next() {
            // Preserve the space in the Desktop product names.
            if matches!(product, "claude" | "codex")
                && products
                    .peek()
                    .is_some_and(|next| *next == "desktop" || next.starts_with("desktop/"))
            {
                return Some(if product == "claude" {
                    GatewayClient::ClaudeDesktop
                } else {
                    GatewayClient::Codex
                });
            }
            if let Some(client) = usage_client_from_product(product) {
                return Some(client);
            }
        }
    }
    None
}

/// Label new usage rows. Never use this label for access control, routing, or
/// session identity, and never put a credential on the ledger.
pub(crate) fn usage_client(headers: &HeaderMap, keys: &GatewayClientKeys) -> String {
    // Grok Build's unified CLI can still send a Cursor User-Agent.
    // A dedicated key identifies the managed client without guessing from UA.
    const KEY_IDENTIFIED_CLIENTS: &[&str] = &["agy", "grok", "cursor-local"];
    if KEY_IDENTIFIED_CLIENTS
        .iter()
        .any(|id| keys.frameworks.contains_key(*id))
        && let Some(GatewayClient::Framework(id)) = keys.authenticate(headers)
        && KEY_IDENTIFIED_CLIENTS.contains(&id.as_ref())
    {
        return id.into_owned();
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if let Some(client) =
        usage_client_from_product(&user_agent).or_else(|| usage_client_after_sdk(&user_agent))
    {
        return client.display_name().to_owned();
    }

    let originator = ["originator", "x-codex-originator"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .any(|value| {
            CODEX_PRODUCTS
                .iter()
                .any(|product| value.trim().eq_ignore_ascii_case(product))
        });
    // Codex app-server may use its host's name instead of its own product name.
    let codex_turn = ["x-codex-window-id", "x-codex-turn-metadata"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .any(|value| !value.trim().is_empty());
    if originator || codex_turn {
        GatewayClient::Codex.display_name().to_owned()
    } else {
        "gateway".to_owned()
    }
}

/// Provider-level token and prompt cache counters observed on upstream
/// responses, kept compact so the menu can visualize usage without retaining
/// request bodies or history.
#[derive(Clone, Debug, Default, Serialize, serde::Deserialize)]
pub(crate) struct ProviderTokenUsage {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) request_count: u64,
    pub(crate) input_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_hit_percent: Option<f64>,
    pub(crate) average_ttft_ms: Option<f64>,
    pub(crate) output_tps: Option<f64>,
    /// Upstream replies that failed; `request_count` counts only replies
    /// that reported usage, so the attempt total is the sum of both.
    pub(crate) error_count: u64,
    /// List-price USD of the counted replies whose model has a models.dev
    /// price; None when none of them has one.
    pub(crate) estimated_cost_usd: Option<f64>,
    /// Counted replies whose model has no price, left out of the estimate.
    pub(crate) unpriced_request_count: u64,
    /// Additive cache hits from prompts whose cache split was measured.
    #[serde(default)]
    pub(crate) observed_cache_read_tokens: u64,
    /// The remainder of those prompts, including cache writes.
    #[serde(default)]
    pub(crate) observed_uncached_input_tokens: u64,
    #[serde(skip)]
    pub(crate) timing_sample_count: u64,
    #[serde(skip)]
    pub(crate) total_ttft_micros: u64,
    #[serde(skip)]
    pub(crate) total_generation_micros: u64,
    #[serde(skip)]
    pub(crate) timed_output_tokens: u64,
    #[serde(skip)]
    pub(crate) total_output_tps: f64,
    #[serde(skip)]
    pub(crate) tps_sample_count: u64,
}

type DailyKey = (u64, String, String);

#[derive(Debug, Default)]
struct TokenUsageState {
    entries: HashMap<(String, String), ProviderTokenUsage>,
    // Iterate just the requested days, in the wire order used for cost sums.
    daily_entries: BTreeMap<DailyKey, ProviderTokenUsage>,
}

impl TokenUsageState {
    fn daily_rows(
        &self,
        days: Range<u64>,
    ) -> impl Iterator<Item = (&DailyKey, &ProviderTokenUsage)> {
        // The empty provider and model sort before every other key for the day.
        let first_key = |day| (day, String::new(), String::new());
        self.daily_entries
            .range(first_key(days.start)..first_key(days.end))
    }
}

fn recent_days(days: u64) -> anyhow::Result<Range<u64>> {
    anyhow::ensure!(days > 0, "usage range must contain at least one day");
    // A clock correction can leave future rows in the persisted ledger.
    let tomorrow = current_unix_day()? + 1;
    Ok(tomorrow.saturating_sub(days)..tomorrow)
}

fn current_unix_day() -> anyhow::Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86_400)
}

fn load_persisted_usage(path: &Path) -> anyhow::Result<TokenUsageState> {
    flush_usage_writer();
    let connection = Connection::open(path)?;
    connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    configure_usage_connection(&connection)?;
    ensure_usage_tables(&connection)?;
    let mut statement = connection.prepare(
        "SELECT provider_id, model_id, request_count, input_tokens, cache_read_tokens,
                cache_creation_tokens, output_tokens, observed_cache_read_tokens,
                observed_uncached_input_tokens, timing_sample_count, total_ttft_micros,
                total_generation_micros, timed_output_tokens, total_output_tps, tps_sample_count,
                error_count, estimated_cost_usd, unpriced_request_count
         FROM token_usage",
    )?;
    let rows = statement.query_map([], |row| {
        let provider_id = row.get::<_, String>(0)?;
        let model_id = row.get::<_, String>(1)?;
        Ok((
            (provider_id.clone(), model_id.clone()),
            ProviderTokenUsage {
                provider_id,
                model_id,
                request_count: row.get(2)?,
                input_tokens: row.get(3)?,
                cache_read_tokens: row.get(4)?,
                cache_creation_tokens: row.get(5)?,
                output_tokens: row.get(6)?,
                cache_hit_percent: None,
                average_ttft_ms: None,
                output_tps: None,
                observed_cache_read_tokens: row.get(7)?,
                observed_uncached_input_tokens: row.get(8)?,
                timing_sample_count: row.get(9)?,
                total_ttft_micros: row.get(10)?,
                total_generation_micros: row.get(11)?,
                timed_output_tokens: row.get(12)?,
                total_output_tps: row.get(13)?,
                tps_sample_count: row.get(14)?,
                error_count: row.get(15)?,
                estimated_cost_usd: row.get(16)?,
                unpriced_request_count: row.get(17)?,
            },
        ))
    })?;
    let entries = rows.collect::<Result<HashMap<_, _>, _>>()?;
    drop(statement);
    let mut daily_statement = connection.prepare(
        "SELECT day, provider_id, model_id, request_count, input_tokens, cache_read_tokens,
                cache_creation_tokens, output_tokens, observed_cache_read_tokens,
                observed_uncached_input_tokens, timing_sample_count, total_ttft_micros,
                total_generation_micros, timed_output_tokens, total_output_tps, tps_sample_count,
                error_count, estimated_cost_usd, unpriced_request_count
         FROM token_usage_daily",
    )?;
    let daily_rows = daily_statement.query_map([], |row| {
        let day = row.get::<_, u64>(0)?;
        let provider_id = row.get::<_, String>(1)?;
        let model_id = row.get::<_, String>(2)?;
        Ok((
            (day, provider_id.clone(), model_id.clone()),
            ProviderTokenUsage {
                provider_id,
                model_id,
                request_count: row.get(3)?,
                input_tokens: row.get(4)?,
                cache_read_tokens: row.get(5)?,
                cache_creation_tokens: row.get(6)?,
                output_tokens: row.get(7)?,
                cache_hit_percent: None,
                average_ttft_ms: None,
                output_tps: None,
                observed_cache_read_tokens: row.get(8)?,
                observed_uncached_input_tokens: row.get(9)?,
                timing_sample_count: row.get(10)?,
                total_ttft_micros: row.get(11)?,
                total_generation_micros: row.get(12)?,
                timed_output_tokens: row.get(13)?,
                total_output_tps: row.get(14)?,
                tps_sample_count: row.get(15)?,
                error_count: row.get(16)?,
                estimated_cost_usd: row.get(17)?,
                unpriced_request_count: row.get(18)?,
            },
        ))
    })?;
    let daily_entries = daily_rows.collect::<Result<BTreeMap<_, _>, _>>()?;
    drop(daily_statement);
    let mut state = TokenUsageState {
        entries,
        daily_entries,
    };
    // The hash map is built by insertion, so it can carry a lot of slack after a
    // large history load; release it before the gateway holds them for hours.
    state.entries.shrink_to_fit();
    Ok(state)
}

#[derive(Default)]
struct LegacyDailyTotal {
    request_count: u64,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    estimated_cost_usd: Option<f64>,
    unpriced_request_count: u64,
}

impl LegacyDailyTotal {
    fn covers(&self, usage: &ProviderTokenUsage) -> bool {
        self.request_count == usage.request_count
            && self.input_tokens == usage.input_tokens
            && self.cache_read_tokens == usage.cache_read_tokens
            && self.cache_creation_tokens == usage.cache_creation_tokens
            && self.output_tokens == usage.output_tokens
    }
}

/// Prices counters recorded before cost estimates existed, once, at base
/// rates: their per-request prompt sizes, which select a long-context tier,
/// are gone. Only providers still configured are estimated, and Antigravity
/// agent models use their published rates. A row whose model is still
/// unpriced is retried next start.
fn price_legacy_rows(
    connection: &Connection,
    state: &mut TokenUsageState,
    prices: &crate::provider::ModelPrices,
    configured_providers: &HashSet<String>,
    agy_providers: &HashSet<String>,
) -> anyhow::Result<()> {
    let price_at = |usage: &ProviderTokenUsage, at: SystemTime| -> Option<f64> {
        prices
            .lookup(&usage.model_id)
            .or_else(|| {
                agy_providers
                    .contains(&usage.provider_id)
                    .then(|| ModelPrices::published_agy_price(&usage.model_id, at))
                    .flatten()
            })
            .map(|price| {
                price.base_cost_usd(
                    usage.input_tokens,
                    usage.cache_read_tokens,
                    usage.cache_creation_tokens,
                    usage.output_tokens,
                )
            })
    };
    let transaction = connection.unchecked_transaction()?;
    let now = SystemTime::now();
    let mut daily_totals: HashMap<(String, String), LegacyDailyTotal> = HashMap::new();
    for ((day, provider_id, model_id), usage) in &mut state.daily_entries {
        let at = UNIX_EPOCH + Duration::from_secs(day.saturating_mul(86_400));
        if configured_providers.contains(&usage.provider_id)
            && usage.estimated_cost_usd.is_none()
            && usage.request_count > 0
        {
            let changed = match price_at(usage, at) {
                Some(cost) => {
                    usage.estimated_cost_usd = Some(cost);
                    usage.unpriced_request_count = 0;
                    true
                }
                None => {
                    let changed = usage.unpriced_request_count != usage.request_count;
                    usage.unpriced_request_count = usage.request_count;
                    changed
                }
            };
            if changed {
                transaction.execute(
                    "UPDATE token_usage_daily SET estimated_cost_usd = ?1, unpriced_request_count = ?2
                     WHERE day = ?3 AND provider_id = ?4 AND model_id = ?5
                           AND estimated_cost_usd IS NULL",
                    params![
                        usage.estimated_cost_usd,
                        usage.unpriced_request_count,
                        *day,
                        *provider_id,
                        *model_id
                    ],
                )?;
            }
        }
        let total = daily_totals
            .entry((provider_id.clone(), model_id.clone()))
            .or_default();
        total.request_count = total.request_count.saturating_add(usage.request_count);
        total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
        total.cache_read_tokens = total
            .cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        total.cache_creation_tokens = total
            .cache_creation_tokens
            .saturating_add(usage.cache_creation_tokens);
        total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
        total.unpriced_request_count = total
            .unpriced_request_count
            .saturating_add(usage.unpriced_request_count);
        total.estimated_cost_usd = match (total.estimated_cost_usd, usage.estimated_cost_usd) {
            (Some(subtotal), Some(cost)) => Some(subtotal + cost),
            (None, Some(cost)) => Some(cost),
            (subtotal, None) => subtotal,
        };
    }
    for usage in state.entries.values_mut() {
        if !configured_providers.contains(&usage.provider_id)
            || usage.estimated_cost_usd.is_some()
            || usage.request_count == 0
        {
            continue;
        }
        // Sum daily costs when they cover this aggregate exactly. It preserves
        // the rate card in effect for each day; the timestamp-less total cannot
        // reconstruct that split itself.
        match daily_totals.get(&(usage.provider_id.clone(), usage.model_id.clone())) {
            Some(daily) if daily.covers(usage) => {
                usage.estimated_cost_usd = daily.estimated_cost_usd;
                usage.unpriced_request_count = daily.unpriced_request_count;
            }
            _ => match price_at(usage, now) {
                Some(cost) => {
                    usage.estimated_cost_usd = Some(cost);
                    usage.unpriced_request_count = 0;
                }
                None => usage.unpriced_request_count = usage.request_count,
            },
        }
        transaction.execute(
            "UPDATE token_usage SET estimated_cost_usd = ?1, unpriced_request_count = ?2
             WHERE provider_id = ?3 AND model_id = ?4 AND estimated_cost_usd IS NULL",
            params![
                usage.estimated_cost_usd,
                usage.unpriced_request_count,
                usage.provider_id,
                usage.model_id
            ],
        )?;
    }
    transaction.commit().map_err(Into::into)
}

/// In-memory aggregate of the counters seen on streamed provider responses.
#[derive(Debug, Default)]
pub(crate) struct TokenUsageAggregator {
    plugin_observer: std::sync::OnceLock<std::sync::Weak<crate::plugin_pipeline::PluginPipeline>>,
    state: Arc<Mutex<TokenUsageState>>,
    persist_path: Option<PathBuf>,
    turns: Arc<TurnLedger>,
    provider_adapters: HashMap<String, &'static dyn crate::provider::ProviderAdapter>,
    configured_providers: Option<HashSet<String>>,
    /// Antigravity instances, whose unlisted agent models use published
    /// Gemini standard rates as a provider-scoped fallback.
    agy_providers: HashSet<String>,
    /// Gateway id -> published slug -> original owner, wire id and rates.
    remote_models: HashMap<String, HashMap<String, crate::provider::ModelOrigin>>,
    pub(crate) prices: Arc<crate::provider::LivePrices>,
}

impl TokenUsageAggregator {
    pub(crate) fn try_from_default_path() -> anyhow::Result<Self> {
        let path = crate::config::stored_config_path()
            .parent()
            .map(|parent| parent.join(crate::usage::USAGE_LEDGER_FILENAME));
        let prices = crate::provider::LivePrices::load();
        let state = match path.as_deref() {
            Some(path) if path.exists() => load_persisted_usage(path)?,
            _ => TokenUsageState::default(),
        };
        Ok(Self {
            plugin_observer: Default::default(),
            state: Arc::new(Mutex::new(state)),
            turns: Arc::new(TurnLedger::load(path.clone())?),
            persist_path: path,
            provider_adapters: HashMap::new(),
            configured_providers: None,
            agy_providers: HashSet::new(),
            remote_models: HashMap::new(),
            prices: Arc::new(prices),
        })
    }

    pub(super) fn reconfigured(
        &self,
        providers: &[&crate::provider::ProviderDefinition],
    ) -> anyhow::Result<Self> {
        Self {
            state: self.state.clone(),
            turns: self.turns.clone(),
            prices: self.prices.clone(),
            persist_path: self.persist_path.clone(),
            ..Default::default()
        }
        .with_providers(providers)
    }

    pub(crate) fn with_providers(
        mut self,
        providers: &[&crate::provider::ProviderDefinition],
    ) -> anyhow::Result<Self> {
        // Pre-migration "official" records remain visible locally. Only
        // named instances can prove ownership for a remote report.
        // Keep history on disk so re-adding a provider restores its usage.
        // Legacy costs can be reconstructed only for local models. In
        // particular a remote's unknown price must stay unknown on restart.
        let mut configured_providers: HashSet<String> = providers
            .iter()
            .filter(|p| !p.is_remote_mixin())
            .map(|provider| provider.id.clone())
            .chain(std::iter::once("official".to_owned()))
            .collect();
        self.provider_adapters = providers
            .iter()
            .map(|provider| (provider.id.clone(), crate::provider::adapter_for(provider)))
            .collect();
        self.agy_providers = providers
            .iter()
            .filter(|provider| {
                provider
                    .preset_id
                    .as_deref()
                    .and_then(|id| ProviderPreset::parse(id).ok())
                    == Some(ProviderPreset::Agy)
            })
            .map(|provider| provider.id.clone())
            .collect();
        // Only live routes can need a reported-model lookup. Historical
        // aliases use the same startup index without keeping it resident.
        let active_models: Vec<String> = providers
            .iter()
            .filter(|provider| !provider.is_remote_mixin())
            .flat_map(|provider| provider.effective_selected_models())
            .collect();
        let has_persisted = self.persist_path.as_deref().is_some_and(Path::exists);
        if has_persisted || !active_models.is_empty() {
            let prices = self.prices.prewarm(&active_models);
            if let Some(path) = self.persist_path.as_deref().filter(|path| path.exists()) {
                let connection = Connection::open(path)?;
                connection.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
                configure_usage_connection(&connection)?;
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                price_legacy_rows(
                    &connection,
                    &mut state,
                    &prices,
                    &configured_providers,
                    &self.agy_providers,
                )?;
                self.turns.price_legacy_rows(
                    path,
                    &prices,
                    &configured_providers,
                    &self.agy_providers,
                )?;
            }
        }
        for provider in providers.iter().filter(|p| p.is_remote_mixin()) {
            configured_providers.insert(provider.id.clone());
            let directory = self.remote_models.entry(provider.id.clone()).or_default();
            for model in &provider.cached_models {
                if let Some(origin) = model.origin.as_deref().filter(|v| v.route_kind.is_none()) {
                    directory.insert(model.id.clone(), origin.clone());
                }
            }
        }
        self.configured_providers = Some(configured_providers);
        Ok(self)
    }

    pub(crate) fn record_turn(&self, turn: TurnUsage) {
        if let Some(pipeline) = self
            .plugin_observer
            .get()
            .and_then(std::sync::Weak::upgrade)
        {
            pipeline.observe_usage(&turn);
        }
        self.turns.record(turn);
    }

    pub(super) fn unmetered_observer(&self) -> Option<Arc<crate::plugin_pipeline::PluginPipeline>> {
        self.plugin_observer
            .get()?
            .upgrade()
            .filter(|p| p.observes_usage())
    }

    pub(crate) fn bind_usage_plugins(&self, plugins: &Arc<crate::plugin_pipeline::PluginPipeline>) {
        let _ = self.plugin_observer.set(Arc::downgrade(plugins));
    }

    pub(crate) fn turns(&self, query: &TurnQuery) -> Vec<TurnUsage> {
        let mut turns = self
            .turns
            .query(query, Some(&|owner, _| self.includes_provider(owner)));
        for turn in &mut turns {
            if !self.cache_metrics_available(&turn.provider_id, &turn.upstream_model_id) {
                turn.cache_hit_percent = None;
            }
        }
        crate::clients::session_titles::fill_gateway_titles(&mut turns);
        turns
    }

    pub(crate) fn cache_metrics_available(&self, provider_id: &str, model_id: &str) -> bool {
        self.provider_adapters
            .get(provider_id)
            .is_none_or(|adapter| adapter.cache_metrics_available(model_id))
    }

    pub(super) fn is_remote(&self, provider: &str) -> bool {
        self.remote_models.contains_key(provider)
    }

    // A remote's historical or newly selected fallback may be absent from
    // this computer's model menu. Keep its spend while the parent is paired.
    fn includes_provider(&self, id: &str) -> bool {
        self.configured_providers
            .as_ref()
            .is_none_or(|ids| ids.contains(id))
            || id
                .split_once('/')
                .is_some_and(|(host, _)| self.is_remote(host))
    }

    pub(super) fn remote_origin(
        &self,
        provider: &str,
        slug: &str,
    ) -> Option<&crate::provider::ModelOrigin> {
        self.remote_models.get(provider)?.get(slug)
    }

    fn model_price(
        &self,
        provider_id: &str,
        model_id: &str,
        returned_model: Option<&str>,
    ) -> Option<Arc<crate::provider::ModelPrice>> {
        if let Some((gateway, child)) = provider_id.split_once('/') {
            let slug = crate::provider::catalog_model_slug(model_id, child);
            return self
                .remote_origin(gateway, &slug)?
                .price_usd_per_million
                .clone()
                .map(Arc::new);
        }
        if let Some(models) = self.remote_models.get(provider_id) {
            return models
                .get(model_id)?
                .price_usd_per_million
                .clone()
                .map(Arc::new);
        }
        // Preserve the mainline returned-model fallback for local relays
        // only. A paired gateway owns its price card, including absent rates.
        self.prices.lookup_or_else(model_id, |prices| {
            let published = |id: &str| {
                self.agy_providers
                    .contains(provider_id)
                    .then(|| ModelPrices::published_agy_price(id, SystemTime::now()))
                    .flatten()
            };
            let base_price = self
                .agy_providers
                .contains(provider_id)
                .then(|| crate::provider::agy::split_effort_suffix(model_id))
                .and_then(|(family, effort)| effort.and_then(|_| prices.lookup(family)));
            base_price.or_else(|| published(model_id)).or_else(|| {
                let id = returned_model
                    .and_then(crate::protocol::openai_events::bounded_reported_model)
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && *id != model_id)?;
                prices.lookup(id).or_else(|| published(id))
            })
        })
    }

    /// Estimated list-price USD for 1M blended tokens (80% input, 20% output)
    /// using the already-loaded `LivePrices` catalog.
    pub(crate) fn model_blended_cost_per_million(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<f64> {
        self.model_price(provider_id, model_id, None)
            .map(|price| price.base_cost_usd(800_000, 0, 0, 200_000))
    }

    /// Adds one reply's counters and returns its list-price estimate. A failed
    /// reply is estimated at zero; None means its model has no list price.
    pub(crate) fn record(
        &self,
        provider_id: &str,
        model_id: &str,
        usage: &UpstreamCacheUsage,
        completed: bool,
        returned_model: Option<&str>,
        served: Option<&crate::provider::ModelOrigin>,
    ) -> Option<f64> {
        // Priced when recorded: the request's own prompt size selects the tier.
        let cost = if completed {
            let estimate = |price: &crate::provider::ModelPrice| {
                price.cost_usd(
                    usage.input_tokens.unwrap_or(0),
                    usage.cache_read_tokens.unwrap_or(0),
                    usage.cache_creation_tokens.unwrap_or(0),
                    usage.output_tokens.unwrap_or(0),
                )
            };
            match served {
                // A missing price on a fresh receipt supersedes any old rate.
                Some(origin) => origin.price_usd_per_million.as_ref().map(estimate),
                None => self
                    .model_price(provider_id, model_id, returned_model)
                    .as_deref()
                    .map(estimate),
            }
        } else {
            Some(0.0)
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = state
            .entries
            .entry((provider_id.to_owned(), model_id.to_owned()))
            .or_default();
        add_usage(entry, provider_id, model_id, usage, cost);
        let day = match current_unix_day() {
            Ok(day) => {
                let daily_entry = state
                    .daily_entries
                    .entry((day, provider_id.to_owned(), model_id.to_owned()))
                    .or_default();
                add_usage(daily_entry, provider_id, model_id, usage, cost);
                Some(day)
            }
            Err(error) => {
                tracing::error!(error = %error, "system clock cannot represent token usage day");
                None
            }
        };
        drop(state);
        if let (Some(path), Some(day)) = (self.persist_path.clone(), day) {
            let timing_recorded = is_representative_timing_sample(usage);
            let (observed_cache_read_tokens, observed_uncached_input_tokens) =
                usage.cache_hit_sample().unwrap_or_default();
            let output_tps = match (usage.output_tokens, usage.generation_micros) {
                (Some(tokens), Some(micros)) if timing_recorded && micros > 0 => {
                    tokens as f64 * 1_000_000.0 / micros as f64
                }
                _ => 0.0,
            };
            enqueue_usage_aggregate(
                path,
                UsageAggregateWrite {
                    day,
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    input_tokens: usage.input_tokens.unwrap_or(0),
                    cache_read_tokens: usage.cache_read_tokens.unwrap_or(0),
                    cache_creation_tokens: usage.cache_creation_tokens.unwrap_or(0),
                    output_tokens: usage.output_tokens.unwrap_or(0),
                    observed_cache_read_tokens,
                    observed_uncached_input_tokens,
                    timing_sample_count: u64::from(timing_recorded),
                    total_ttft_micros: usage.ttft_micros.unwrap_or(0),
                    total_generation_micros: usage.generation_micros.unwrap_or(0),
                    timed_output_tokens: usage
                        .output_tokens
                        .filter(|_| timing_recorded)
                        .unwrap_or(0),
                    output_tps,
                    tps_sample_count: u64::from(output_tps > 0.0),
                    cost,
                    unpriced_request_count: u64::from(cost.is_none()),
                },
            );
        }
        cost
    }

    /// Counts one failed upstream reply for the provider/model and its day.
    pub(crate) fn record_failure(&self, provider_id: &str, model_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (provider_id.to_owned(), model_id.to_owned());
        let entry = state.entries.entry(key).or_default();
        if entry.provider_id.is_empty() {
            entry.provider_id = provider_id.to_owned();
            entry.model_id = model_id.to_owned();
        }
        entry.error_count = entry.error_count.saturating_add(1);
        let day = match current_unix_day() {
            Ok(day) => {
                let daily_entry = state
                    .daily_entries
                    .entry((day, provider_id.to_owned(), model_id.to_owned()))
                    .or_default();
                if daily_entry.provider_id.is_empty() {
                    daily_entry.provider_id = provider_id.to_owned();
                    daily_entry.model_id = model_id.to_owned();
                }
                daily_entry.error_count = daily_entry.error_count.saturating_add(1);
                Some(day)
            }
            Err(error) => {
                tracing::error!(error = %error, "system clock cannot represent token usage day");
                None
            }
        };
        drop(state);
        if let (Some(path), Some(day)) = (self.persist_path.clone(), day) {
            enqueue_usage_failure(path, day, provider_id.to_owned(), model_id.to_owned());
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<ProviderTokenUsage> {
        let entries = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .values()
            .cloned()
            .collect::<Vec<_>>();
        self.finalize_entries(entries)
    }

    pub(crate) fn snapshot_for_days(&self, days: u64) -> anyhow::Result<Vec<ProviderTokenUsage>> {
        let days = recent_days(days)?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut aggregated = HashMap::<(&str, &str), ProviderTokenUsage>::new();
        for ((_, provider_id, model_id), usage) in state.daily_rows(days) {
            let entry = aggregated
                .entry((provider_id, model_id))
                .or_insert_with(|| ProviderTokenUsage {
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    ..ProviderTokenUsage::default()
                });
            add_aggregated_usage(entry, usage);
        }
        let entries = aggregated.into_values().collect();
        drop(state);
        Ok(self.finalize_entries(entries))
    }

    fn finalize_entries(&self, mut entries: Vec<ProviderTokenUsage>) -> Vec<ProviderTokenUsage> {
        entries.retain(|entry| self.includes_provider(&entry.provider_id));
        for entry in &mut entries {
            self.finalize_usage(entry);
        }
        entries.sort_unstable_by(|left, right| {
            left.provider_id
                .cmp(&right.provider_id)
                .then_with(|| left.model_id.cmp(&right.model_id))
        });
        entries
    }

    fn finalize_usage(&self, entry: &mut ProviderTokenUsage) {
        // This is a snapshot. Keep the original token totals, but do not
        // let unsupported metrics contribute weight when shells combine rows.
        if !self.cache_metrics_available(&entry.provider_id, &entry.model_id) {
            entry.observed_cache_read_tokens = 0;
            entry.observed_uncached_input_tokens = 0;
        }
        let observed = entry
            .observed_cache_read_tokens
            .saturating_add(entry.observed_uncached_input_tokens);
        entry.cache_hit_percent = (observed > 0)
            .then_some(entry.observed_cache_read_tokens as f64 / observed as f64 * 100.0);
        entry.average_ttft_ms = (entry.timing_sample_count > 0)
            .then_some(entry.total_ttft_micros as f64 / entry.timing_sample_count as f64 / 1_000.0);
        entry.output_tps = (entry.total_generation_micros > 0).then_some(
            entry.timed_output_tokens as f64 * 1_000_000.0 / entry.total_generation_micros as f64,
        );
    }
}

/// One provider/model total for a single UTC day, for usage-over-time charts.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct DailyTokenUsage {
    /// Days since the Unix epoch (UTC).
    pub(crate) day: u64,
    #[serde(flatten)]
    pub(crate) usage: ProviderTokenUsage,
}

impl TokenUsageAggregator {
    /// A shared key sees only its own retained counters. Summing the host's
    /// daily table would expose other devices using the same allowed model.
    pub(crate) async fn grant_rows(
        &self,
        grant: &str,
        days: Option<u64>,
        daily: bool,
    ) -> anyhow::Result<Vec<DailyTokenUsage>> {
        let path = self.persist_path.clone();
        let grant = grant.to_owned();
        tokio::task::spawn_blocking(move || {
            flush_usage_writer();
            let Some(path) = path.filter(|p| p.exists()) else { return Ok(Vec::new()); };
            let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
            let scoped: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('token_usage_turns') WHERE name='grant_id')",
                [], |row| row.get(0))?;
            if !scoped { return Ok(Vec::new()); }
            let since = days.map_or(0, crate::usage::first_day_start_ms);
            let mut stmt = db.prepare(
                "SELECT CASE WHEN ?3 THEN at_ms / ?4 ELSE 0 END AS day, provider_id, upstream_model_id,
                  SUM(status!='failed'), SUM(status='failed'), SUM(COALESCE(input_tokens,0)),
                  SUM(COALESCE(cache_read_tokens,0)), SUM(COALESCE(cache_creation_tokens,0)),
                  SUM(COALESCE(output_tokens,0)), SUM(estimated_cost_usd),
                  SUM(status!='failed' AND estimated_cost_usd IS NULL),
                  AVG(ttft_ms), AVG(output_tps),
                  SUM(CASE WHEN cache_read_tokens IS NOT NULL AND input_tokens IS NOT NULL THEN cache_read_tokens ELSE 0 END),
                  SUM(CASE WHEN cache_read_tokens IS NOT NULL AND input_tokens IS NOT NULL THEN input_tokens+COALESCE(cache_creation_tokens,0) ELSE 0 END)
                 FROM token_usage_turns WHERE grant_id=?1 AND at_ms>=?2 AND at_ms<=?5
                 GROUP BY day, provider_id, upstream_model_id ORDER BY day, provider_id, upstream_model_id")?;
            let rows = stmt.query_map(params![grant, since, daily, crate::usage::DAY_MS, crate::usage::unix_millis()], |row| {
                let hits: u64 = row.get(13)?;
                let misses: u64 = row.get(14)?;
                let observed = hits.saturating_add(misses);
                Ok(DailyTokenUsage { day: row.get(0)?, usage: ProviderTokenUsage {
                    provider_id: row.get(1)?, model_id: row.get(2)?,
                    request_count: row.get(3)?, error_count: row.get(4)?,
                    input_tokens: row.get(5)?, cache_read_tokens: row.get(6)?,
                    cache_creation_tokens: row.get(7)?, output_tokens: row.get(8)?,
                    estimated_cost_usd: row.get(9)?, unpriced_request_count: row.get(10)?,
                    average_ttft_ms: row.get(11)?, output_tps: row.get(12)?,
                    observed_cache_read_tokens: hits, observed_uncached_input_tokens: misses,
                    cache_hit_percent: if observed == 0 { None } else { Some(hits as f64 * 100.0 / observed as f64) },
                    ..Default::default()
                }})
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        }).await?
    }

    /// Per-day rows for the last `days` days, oldest first.
    pub(crate) fn daily_series(&self, days: u64) -> anyhow::Result<Vec<DailyTokenUsage>> {
        let days = recent_days(days)?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut rows = state
            .daily_rows(days)
            .filter(|((_, provider, _), _)| self.includes_provider(provider))
            .map(|((day, _, _), usage)| DailyTokenUsage {
                day: *day,
                usage: usage.clone(),
            })
            .collect::<Vec<_>>();
        drop(state);
        for row in &mut rows {
            self.finalize_usage(&mut row.usage);
        }
        Ok(rows)
    }

    /// Bucketed usage series for the Traffic chart and mini activity bars.
    pub(crate) fn usage_series(
        &self,
        window: UsageSeriesWindow,
        provider_id: Option<&str>,
        by_provider: bool,
        grant_id: Option<&str>,
        published: impl Fn(&str, &str) -> bool,
    ) -> anyhow::Result<Vec<UsageSeriesBucket>> {
        let include = |provider: &str, model: &str| {
            self.includes_provider(provider) && published(provider, model)
        };
        if let Some(days) = window.days()
            && grant_id.is_none()
        {
            let days = recent_days(days)?;
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut merged = BTreeMap::<(u64, Option<&str>), UsageSeriesBucket>::new();
            if !by_provider {
                for day in days.clone() {
                    let bucket_start_ms = day.saturating_mul(86_400_000);
                    merged.insert(
                        (bucket_start_ms, None),
                        UsageSeriesBucket {
                            bucket_start_ms,
                            ..UsageSeriesBucket::default()
                        },
                    );
                }
            }
            // Only additive counters are needed here, not the derived per-model
            // percentages, latencies or copies of every daily row.
            for ((day, provider, model), usage) in state.daily_rows(days) {
                if provider_id.is_some_and(|filter| {
                    provider != filter
                        && provider
                            .split_once('/')
                            .is_none_or(|(root, _)| root != filter)
                }) || !include(provider, model)
                {
                    continue;
                }
                let bucket_start_ms = day.saturating_mul(86_400_000);
                let key_provider = by_provider.then_some(provider.as_str());
                let entry = merged
                    .entry((bucket_start_ms, key_provider))
                    .or_insert_with(|| UsageSeriesBucket {
                        bucket_start_ms,
                        provider_id: key_provider.map(str::to_owned),
                        ..UsageSeriesBucket::default()
                    });
                entry.requests = entry.requests.saturating_add(usage.request_count);
                entry.errors = entry.errors.saturating_add(usage.error_count);
                if usage.cache_read_tokens > 0 {
                    entry.cached_requests =
                        entry.cached_requests.saturating_add(usage.request_count);
                }
                entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
                entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
                entry.cache_read_tokens = entry
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                entry.estimated_cost_usd += usage.estimated_cost_usd.unwrap_or_default();
                entry.cache_creation_tokens = entry
                    .cache_creation_tokens
                    .saturating_add(usage.cache_creation_tokens);
                entry.unpriced_request_count = entry
                    .unpriced_request_count
                    .saturating_add(usage.unpriced_request_count);
            }
            return Ok(merged.into_values().collect());
        }
        Ok(self
            .turns
            .series(window, provider_id, by_provider, Some(&include), grant_id))
    }
}

fn add_usage(
    entry: &mut ProviderTokenUsage,
    provider_id: &str,
    model_id: &str,
    usage: &UpstreamCacheUsage,
    cost: Option<f64>,
) {
    // The map key already owns these strings; only a fresh entry needs copies.
    if entry.provider_id.is_empty() {
        entry.provider_id = provider_id.to_owned();
        entry.model_id = model_id.to_owned();
    }
    entry.request_count = entry.request_count.saturating_add(1);
    match cost {
        Some(cost) => {
            entry.estimated_cost_usd = Some(entry.estimated_cost_usd.unwrap_or(0.0) + cost)
        }
        None => entry.unpriced_request_count = entry.unpriced_request_count.saturating_add(1),
    }
    entry.input_tokens = entry
        .input_tokens
        .saturating_add(usage.input_tokens.unwrap_or(0));
    entry.cache_read_tokens = entry
        .cache_read_tokens
        .saturating_add(usage.cache_read_tokens.unwrap_or(0));
    entry.cache_creation_tokens = entry
        .cache_creation_tokens
        .saturating_add(usage.cache_creation_tokens.unwrap_or(0));
    entry.output_tokens = entry
        .output_tokens
        .saturating_add(usage.output_tokens.unwrap_or(0));
    if let Some((cache_read, uncached)) = usage.cache_hit_sample() {
        entry.observed_cache_read_tokens =
            entry.observed_cache_read_tokens.saturating_add(cache_read);
        entry.observed_uncached_input_tokens = entry
            .observed_uncached_input_tokens
            .saturating_add(uncached);
    }
    if is_representative_timing_sample(usage)
        && let (Some(ttft_micros), Some(generation_micros), Some(output_tokens)) = (
            usage.ttft_micros,
            usage.generation_micros,
            usage.output_tokens,
        )
    {
        entry.timing_sample_count = entry.timing_sample_count.saturating_add(1);
        entry.total_ttft_micros = entry.total_ttft_micros.saturating_add(ttft_micros);
        entry.total_generation_micros = entry
            .total_generation_micros
            .saturating_add(generation_micros);
        entry.timed_output_tokens = entry.timed_output_tokens.saturating_add(output_tokens);
        if generation_micros > 0 {
            entry.total_output_tps += output_tokens as f64 * 1_000_000.0 / generation_micros as f64;
            entry.tps_sample_count = entry.tps_sample_count.saturating_add(1);
        }
    }
}

fn is_representative_timing_sample(usage: &UpstreamCacheUsage) -> bool {
    matches!(
        (usage.ttft_micros, usage.generation_micros, usage.output_tokens),
        (Some(ttft), Some(_), Some(output_tokens))
            if ttft <= MAX_RECORDED_TTFT_MICROS
                && output_tokens >= MIN_RECORDED_OUTPUT_TOKENS
    )
}

fn add_aggregated_usage(entry: &mut ProviderTokenUsage, usage: &ProviderTokenUsage) {
    entry.request_count = entry.request_count.saturating_add(usage.request_count);
    entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
    entry.cache_read_tokens = entry
        .cache_read_tokens
        .saturating_add(usage.cache_read_tokens);
    entry.cache_creation_tokens = entry
        .cache_creation_tokens
        .saturating_add(usage.cache_creation_tokens);
    entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
    entry.observed_cache_read_tokens = entry
        .observed_cache_read_tokens
        .saturating_add(usage.observed_cache_read_tokens);
    entry.observed_uncached_input_tokens = entry
        .observed_uncached_input_tokens
        .saturating_add(usage.observed_uncached_input_tokens);
    entry.timing_sample_count = entry
        .timing_sample_count
        .saturating_add(usage.timing_sample_count);
    entry.total_ttft_micros = entry
        .total_ttft_micros
        .saturating_add(usage.total_ttft_micros);
    entry.total_generation_micros = entry
        .total_generation_micros
        .saturating_add(usage.total_generation_micros);
    entry.timed_output_tokens = entry
        .timed_output_tokens
        .saturating_add(usage.timed_output_tokens);
    entry.total_output_tps += usage.total_output_tps;
    entry.tps_sample_count = entry
        .tps_sample_count
        .saturating_add(usage.tps_sample_count);
    entry.error_count = entry.error_count.saturating_add(usage.error_count);
    if let Some(cost) = usage.estimated_cost_usd {
        entry.estimated_cost_usd = Some(entry.estimated_cost_usd.unwrap_or(0.0) + cost);
    }
    entry.unpriced_request_count = entry
        .unpriced_request_count
        .saturating_add(usage.unpriced_request_count);
}

/// Provider cache counters observed on a streamed response. Each protocol names
/// them differently, so they are normalised to uncached input plus cache reads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct UpstreamCacheUsage {
    gemini_prompt: Option<u64>,
    gemini_output: crate::protocol::gemini::OutputTokens,
    pub(crate) input_tokens: Option<u64>,
    pub(crate) cache_read_tokens: Option<u64>,
    pub(crate) cache_creation_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) ttft_micros: Option<u64>,
    pub(crate) generation_micros: Option<u64>,
}

impl UpstreamCacheUsage {
    // Only complete splits contribute to a hit rate. An explicit zero is a
    // measured miss, while a missing counter must not dilute other replies.
    fn cache_hit_sample(&self) -> Option<(u64, u64)> {
        Some((
            self.cache_read_tokens?,
            self.input_tokens?
                .saturating_add(self.cache_creation_tokens.unwrap_or(0)),
        ))
    }

    pub(crate) fn absorb(&mut self, usage: &Value) {
        // Anthropic Messages reports uncached input directly; DeepSeek and other
        // Chat Completions upstreams split it into hit and miss counters, and
        // OpenAI Responses nests the hit inside `input_tokens_details`.
        let field = |name: &str| usage.get(name).and_then(Value::as_u64);
        if let Some(cache_read) = crate::protocol::extract_cached_read_tokens(usage) {
            self.cache_read_tokens = Some(cache_read);
        }
        // `prompt_tokens` counts the whole prompt including cache reads, so the
        // uncached part has to be derived to stay comparable across protocols.
        let input = field("prompt_cache_miss_tokens")
            .or_else(|| {
                field("prompt_tokens")
                    .map(|prompt| prompt.saturating_sub(self.cache_read_tokens.unwrap_or(0)))
            })
            .or_else(|| {
                field("input_tokens").map(|input| {
                    if usage.get("input_tokens_details").is_some() {
                        input.saturating_sub(self.cache_read_tokens.unwrap_or(0))
                    } else {
                        input
                    }
                })
            });
        if let Some(input) = input {
            self.input_tokens = Some(input);
        }
        if let Some(created) = field("cache_creation_input_tokens") {
            self.cache_creation_tokens = Some(created);
        }
        if let Some(output) = field("output_tokens").or_else(|| field("completion_tokens")) {
            self.output_tokens = Some(output);
        }
    }

    /// Gemini reports `usageMetadata`, where `promptTokenCount` includes the
    /// cached part. Keep the full prompt to handle a later cache count.
    /// Return newly reported thoughts for the per-turn breakdown.
    pub(crate) fn absorb_gemini(&mut self, metadata: &Value) -> Option<u64> {
        let field = |name: &str| metadata.get(name).and_then(Value::as_u64);
        let prompt = field("promptTokenCount");
        let cached = field("cachedContentTokenCount");
        if prompt.is_some() || cached.is_some() {
            self.gemini_prompt = prompt.or(self.gemini_prompt);
            self.cache_read_tokens = cached.or(self.cache_read_tokens);
            if let Some(prompt) = self.gemini_prompt {
                self.input_tokens =
                    Some(prompt.saturating_sub(self.cache_read_tokens.unwrap_or(0)));
            }
        }
        let (output, thoughts) = self.gemini_output.observe(metadata);
        self.output_tokens = output.or(self.output_tokens);
        thoughts
    }

    /// True when the provider supplied usable counters.
    /// All-zero placeholder usage on intermediate frames does not count by itself.
    pub(crate) fn observed(&self) -> bool {
        [
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
            self.output_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|value| value > 0)
    }
}

#[cfg(test)]
mod grok_usage_tests {
    use super::*;

    #[test]
    fn managed_build_keys_disambiguate_legacy_cursor_user_agent() {
        let mut keys = GatewayClientKeys::default();
        keys.frameworks
            .insert("grok".into(), Some("fixture-build-cli".into()));
        keys.frameworks
            .insert("cursor-local".into(), Some("fixture-build-desktop".into()));
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, "Cursor/2.0.21".parse().unwrap());
        assert_eq!(usage_client(&headers, &keys), "gateway");
        headers.insert(
            header::AUTHORIZATION,
            "Bearer fixture-build-cli".parse().unwrap(),
        );
        assert_eq!(usage_client(&headers, &keys), "grok");
        headers.insert(
            header::AUTHORIZATION,
            "Bearer fixture-build-desktop".parse().unwrap(),
        );
        assert_eq!(usage_client(&headers, &keys), "cursor-local");
        headers.insert(
            header::AUTHORIZATION,
            "Bearer fixture-unrecognized".parse().unwrap(),
        );
        assert_eq!(usage_client(&headers, &keys), "gateway");
        headers.insert(header::USER_AGENT, "grok-pager/2.0.21".parse().unwrap());
        assert_eq!(usage_client(&headers, &keys), "grok");
    }
}
