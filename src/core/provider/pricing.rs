//! List-price cost estimates from models.dev.
//!
//! Prices come from the models.dev catalog the metadata resolver already
//! caches; the snapshot bundled at build time answers until that cache can be
//! read.
//! Only an exact model id (namespace and separators normalized), its undated
//! form, or an unambiguous dated or vendor alias is priced: a wrong price is
//! worse than none.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Deserialize;

/// How often a running gateway checks whether the models.dev cache changed.
const PRICE_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// models.dev's former name for its single long-context tier.
const LEGACY_LONG_CONTEXT_TOKENS: u64 = 200_000;
/// Antigravity overage is billed at Gemini Enterprise standard usage rates:
/// https://antigravity.google/docs/plans
/// https://cloud.google.com/model-garden/pricing (Global standard rates,
/// checked 2026-12-02). models.dev does not list these agent model ids.
const AGY_GEMINI_4_HYDROGEN: &str = "gemini-4-hydrogen";
const AGY_GEMINI_3_8_FLASH: &str = "gemini-3-8-flash";
/// 2027-01-01T00:00:00Z, when the published 3.8 Flash rates change.
const AGY_GEMINI_3_8_FLASH_RATE_CHANGE_SECS: u64 = 1_798_761_600;
/// Effort suffixes accepted by the AGY transport (runtime/upstream/agy
/// `cli_effort`), stripped before matching a published model family.
const AGY_EFFORT_SUFFIXES: [&str; 7] =
    ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
/// First-party catalogs, used when no listing names its canonical vendor.
const VENDOR_ORDER: [&str; 10] = [
    "openai",
    "anthropic",
    "google",
    "deepseek",
    "xai",
    "mistral",
    "moonshotai",
    "zhipuai",
    "alibaba",
    "minimax",
];

/// USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

/// What one model costs: base rates and the rates a whole request is billed
/// at once its prompt exceeds a size, smallest size first.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelPrice {
    base: Rates,
    tiers: Vec<(u64, Rates)>,
}

impl ModelPrice {
    /// USD for one request. `input` excludes cache reads and writes, as the
    /// usage counters record it; an unlisted cache rate bills at input.
    pub(crate) fn cost_usd(
        &self,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> f64 {
        let prompt = input.saturating_add(cache_read).saturating_add(cache_write);
        let rates = self
            .tiers
            .iter()
            .rev()
            .find(|(above, _)| prompt > *above)
            .map_or(&self.base, |(_, rates)| rates);
        rates.cost_usd(input, cache_read, cache_write, output)
    }

    /// USD for counters summed over many requests, whose prompt sizes are no
    /// longer known: every token at the base rates.
    pub(crate) fn base_cost_usd(
        &self,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> f64 {
        self.base.cost_usd(input, cache_read, cache_write, output)
    }
}

impl Rates {
    fn cost_usd(&self, input: u64, cache_read: u64, cache_write: u64, output: u64) -> f64 {
        let rates = self;
        (input as f64 * rates.input
            + cache_read as f64 * rates.cache_read.unwrap_or(rates.input)
            + cache_write as f64 * rates.cache_write.unwrap_or(rates.input)
            + output as f64 * rates.output)
            / 1_000_000.0
    }
}

/// Prices keyed by normalized model id, with memoized lookups for the
/// request path.
#[derive(Debug, Default)]
pub(crate) struct ModelPrices {
    by_id: HashMap<String, Arc<ModelPrice>>,
    /// Ids with their namespace ("siliconflow/deepseek-r1-0528"): a relay's
    /// own listing of a model it serves under that name.
    by_qualified: HashMap<String, Arc<ModelPrice>>,
    /// Undated ids whose undated and dated listings all share one price.
    by_family: HashMap<String, Arc<ModelPrice>>,
    by_alias: HashMap<String, Arc<ModelPrice>>,
    /// Model vendors models.dev names in canonical ids ("openai", "anthropic").
    vendors: HashSet<String>,
    memo: Mutex<HashMap<String, Option<Arc<ModelPrice>>>>,
}

#[derive(Deserialize)]
struct RawProvider {
    #[serde(default)]
    models: HashMap<String, RawModel>,
}

#[derive(Deserialize)]
struct RawModel {
    #[serde(default)]
    cost: Option<RawCost>,
    #[serde(default)]
    canonical_model_id: Option<String>,
}

#[derive(Default, Deserialize)]
struct RawRates {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Deserialize)]
struct RawCost {
    #[serde(flatten)]
    rates: RawRates,
    #[serde(default)]
    tiers: Vec<RawTier>,
    #[serde(default)]
    context_over_200k: Option<RawRates>,
}

#[derive(Deserialize)]
struct RawTier {
    #[serde(flatten)]
    rates: RawRates,
    #[serde(default)]
    tier: Option<RawTierSize>,
}

#[derive(Deserialize)]
struct RawTierSize {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

impl RawRates {
    /// A part a tier leaves out is the base price's.
    fn resolve(&self, base: Option<&Rates>) -> Option<Rates> {
        let rate = |value: Option<f64>| value.filter(|rate| rate.is_finite() && *rate >= 0.0);
        Some(Rates {
            input: rate(self.input).or(base.map(|base| base.input))?,
            output: rate(self.output).or(base.map(|base| base.output))?,
            cache_read: rate(self.cache_read).or(base.and_then(|base| base.cache_read)),
            cache_write: rate(self.cache_write).or(base.and_then(|base| base.cache_write)),
        })
    }
}

impl RawCost {
    fn price(&self) -> Option<ModelPrice> {
        let base = self.rates.resolve(None)?;
        let mut tiers = self
            .tiers
            .iter()
            .filter_map(|tier| {
                let size = tier.tier.as_ref()?;
                if size.kind.as_deref().is_some_and(|kind| kind != "context") {
                    return None;
                }
                Some((
                    size.size.filter(|size| *size > 0)?,
                    tier.rates.resolve(Some(&base))?,
                ))
            })
            .collect::<Vec<_>>();
        if tiers.is_empty()
            && let Some(rates) = self
                .context_over_200k
                .as_ref()
                .and_then(|rates| rates.resolve(Some(&base)))
        {
            tiers.push((LEGACY_LONG_CONTEXT_TOKENS, rates));
        }
        tiers.sort_by_key(|(above, _)| *above);
        Some(ModelPrice { base, tiers })
    }
}

impl ModelPrices {
    /// The models.dev cache the metadata resolver keeps, else the bundled
    /// snapshot when that cache is absent or unreadable. Never fails: no
    /// prices means every request is unpriced.
    fn from_default_files(path: &Path) -> Self {
        if path.exists() {
            match Self::from_catalog_file(path) {
                Ok(prices) => return prices,
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    error = %format!("{error:#}"),
                    "failed to read prices from the models.dev cache"
                ),
            }
        }
        Self::bundled().unwrap_or_else(|error| {
            tracing::error!(error = %format!("{error:#}"), "bundled model prices are unreadable");
            Self::default()
        })
    }

    fn bundled() -> anyhow::Result<Self> {
        Self::from_catalog_slice(&super::models_dev::bundled_catalog_json()?)
    }

    fn from_catalog_file(path: &Path) -> anyhow::Result<Self> {
        Self::from_catalog_slice(&std::fs::read(path)?)
    }

    fn from_catalog_slice(raw: &[u8]) -> anyhow::Result<Self> {
        let catalog: HashMap<String, RawProvider> =
            serde_json::from_slice(raw).context("models.dev catalog has an unexpected shape")?;
        // Every listing of a model id, then the one priced by its vendor. A
        // listing named without a namespace, then the model id itself, break
        // ties, so the choice never depends on map order.
        type Listing<'a> = (&'a str, &'a str, Option<&'a str>, ModelPrice);
        let mut bare = HashMap::<String, Vec<Listing>>::new();
        let mut qualified = HashMap::<String, Vec<Listing>>::new();
        let mut vendors = HashSet::new();
        for (provider_id, provider) in &catalog {
            for (model_id, model) in &provider.models {
                let Some(price) = model.cost.as_ref().and_then(RawCost::price) else {
                    continue;
                };
                let vendor = model
                    .canonical_model_id
                    .as_deref()
                    .and_then(|canonical| canonical.split_once('/'))
                    .map(|(vendor, _)| vendor);
                vendors.extend(vendor.map(normalize));
                let listing = (provider_id.as_str(), model_id.as_str(), vendor, price);
                if model_id.contains('/') {
                    qualified
                        .entry(normalize_qualified(model_id))
                        .or_default()
                        .push(listing.clone());
                }
                bare.entry(normalize(model_id)).or_default().push(listing);
            }
        }
        let pick = |listings: HashMap<String, Vec<Listing>>| {
            listings
                .into_iter()
                .filter(|(id, _)| !id.is_empty())
                .filter_map(|(id, mut candidates)| {
                    let canonical = candidates.iter().find_map(|(_, _, vendor, _)| *vendor);
                    candidates.sort_by_cached_key(|(provider, model, _, _)| {
                        (
                            canonical != Some(*provider),
                            model.contains('/'),
                            VENDOR_ORDER
                                .iter()
                                .position(|vendor| vendor == provider)
                                .unwrap_or(VENDOR_ORDER.len()),
                            (*provider).to_owned(),
                            (*model).to_owned(),
                        )
                    });
                    let (_, _, _, price) = candidates.into_iter().next()?;
                    Some((id, Arc::new(price)))
                })
                .collect::<HashMap<_, _>>()
        };
        let by_id = pick(bare);
        let by_qualified = pick(qualified);
        // A name several listings share keeps a price only when they agree.
        let unambiguous = |names: &mut dyn Iterator<Item = (&str, &Arc<ModelPrice>)>| {
            let mut found = HashMap::<String, Option<Arc<ModelPrice>>>::new();
            for (name, price) in names {
                found
                    .entry(name.to_owned())
                    .and_modify(|existing| {
                        if existing.as_ref().is_some_and(|existing| existing != price) {
                            *existing = None;
                        }
                    })
                    .or_insert_with(|| Some(Arc::clone(price)));
            }
            found
                .into_iter()
                .filter_map(|(name, price)| Some((name, price?)))
                .collect::<HashMap<_, _>>()
        };
        // An unlisted snapshot date prices like its model only when every
        // listed date, and the undated id, agree.
        let by_family = unambiguous(
            &mut by_id
                .iter()
                .map(|(id, price)| (strip_date_suffix(id), price)),
        );
        let by_alias = unambiguous(&mut by_id.iter().filter_map(|(id, price)| {
            (strip_date_suffix(id) == id)
                .then(|| vendor_alias(id))
                .flatten()
                .filter(|alias| !by_id.contains_key(*alias))
                .map(|alias| (alias, price))
        }));
        Ok(Self {
            by_id,
            by_qualified,
            by_family,
            by_alias,
            vendors,
            memo: Mutex::default(),
        })
    }

    /// The list price of an upstream model id, or None when models.dev has
    /// no exact match.
    pub(crate) fn lookup(&self, model: &str) -> Option<Arc<ModelPrice>> {
        let mut memo = self.memo.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = memo.get(model) {
            return found.clone();
        }
        let id = normalize(model);
        let undated = strip_date_suffix(&id);
        // A namespaced id that no listing names prices like its bare model
        // only when the namespace is the model's vendor ("openai/gpt-4o"); a
        // relay namespace can resell the model at any price.
        let bare = match model.rsplit_once('/') {
            Some((namespace, _)) => self.vendors.contains(&normalize(namespace)),
            None => true,
        };
        let found = model
            .contains('/')
            .then(|| self.by_qualified.get(&normalize_qualified(model)))
            .flatten()
            .or_else(|| bare.then(|| self.by_id.get(&id)).flatten())
            .or_else(|| bare.then(|| self.by_family.get(undated)).flatten())
            .or_else(|| bare.then(|| self.by_alias.get(undated)).flatten())
            .cloned();
        memo.insert(model.to_owned(), found.clone());
        found
    }

    /// Published Antigravity rates for the two agent model families that
    /// models.dev omits. `at` selects the Gemini 3.8 Flash rate card.
    pub(crate) fn published_agy_price(model: &str, at: SystemTime) -> Option<Arc<ModelPrice>> {
        let id = normalize(model);
        let family = match id.rsplit_once('-') {
            Some((family, suffix)) if AGY_EFFORT_SUFFIXES.contains(&suffix) => family,
            _ => id.as_str(),
        };
        let rates = match family {
            AGY_GEMINI_4_HYDROGEN => Rates {
                input: 1.50,
                output: 7.50,
                cache_read: Some(0.075),
                cache_write: None,
            },
            AGY_GEMINI_3_8_FLASH => {
                let changed = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
                    >= AGY_GEMINI_3_8_FLASH_RATE_CHANGE_SECS;
                if changed {
                    Rates {
                        input: 1.50,
                        output: 7.50,
                        cache_read: Some(0.15),
                        cache_write: None,
                    }
                } else {
                    Rates {
                        input: 0.75,
                        output: 3.75,
                        cache_read: Some(0.075),
                        cache_write: None,
                    }
                }
            }
            _ => return None,
        };
        Some(Arc::new(ModelPrice {
            base: rates,
            tiers: Vec::new(),
        }))
    }
}

/// Lowercase, without a namespace, a bracketed variant ("[1m]"), separators
/// other than '-'. A snapshot date stays: dated listings can differ in price.
fn normalize(model: &str) -> String {
    let model = model.rsplit('/').next().unwrap_or(model);
    let model = model.split('[').next().unwrap_or(model);
    model
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '.', ' ', ':'], "-")
        .trim_matches('-')
        .to_owned()
}

/// `normalize` keeping the namespace.
fn normalize_qualified(model: &str) -> String {
    model
        .split('/')
        .map(normalize)
        .collect::<Vec<_>>()
        .join("/")
}

/// Removes `-YYYYMMDD` or `-YYYY-MM-DD`.
fn strip_date_suffix(name: &str) -> &str {
    let digits = |part: &str, len: usize| {
        part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    let parts: Vec<&str> = name.rsplitn(4, '-').collect();
    if parts.len() == 4 && digits(parts[0], 2) && digits(parts[1], 2) && digits(parts[2], 4) {
        return parts[3];
    }
    match name.rsplit_once('-') {
        Some((rest, tail)) if digits(tail, 8) => rest,
        _ => name,
    }
}

/// "opus-5-5" for "claude-opus-5-5": relays list models without the vendor
/// word. The alias must still name a version, so "mini" never qualifies.
fn vendor_alias(id: &str) -> Option<&str> {
    let (vendor, alias) = id.split_once('-')?;
    (vendor.bytes().all(|byte| byte.is_ascii_alphabetic())
        && alias.contains('-')
        && alias.bytes().any(|byte| byte.is_ascii_digit())
        && alias.bytes().any(|byte| byte.is_ascii_alphabetic()))
    .then_some(alias)
}

/// Prices that follow the models.dev cache in a long-running gateway. A
/// changed cache file is re-read on a background thread; lookups keep the
/// previous prices until it finishes.
#[derive(Debug, Default)]
pub(crate) struct LivePrices(Arc<Mutex<LiveState>>);

#[derive(Debug, Default)]
struct LiveState {
    prices: Arc<ModelPrices>,
    stamp: Option<(u64, SystemTime)>,
    checked_at: Option<Instant>,
    loading: bool,
}

/// Size and modification time; None when the cache is absent.
fn cache_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

impl LivePrices {
    pub(crate) fn load() -> Self {
        let path = super::models_dev::metadata_catalog_path();
        // Stamped before reading: a write during the read triggers a reload.
        let stamp = cache_stamp(&path);
        Self(Arc::new(Mutex::new(LiveState {
            prices: Arc::new(ModelPrices::from_default_files(&path)),
            stamp,
            checked_at: Some(Instant::now()),
            loading: false,
        })))
    }

    pub(crate) fn current(&self) -> Arc<ModelPrices> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.loading
            && state
                .checked_at
                .is_none_or(|checked| checked.elapsed() >= PRICE_RECHECK_INTERVAL)
        {
            state.checked_at = Some(Instant::now());
            let path = super::models_dev::metadata_catalog_path();
            let stamp = cache_stamp(&path);
            if stamp != state.stamp {
                state.loading = true;
                let shared = Arc::clone(&self.0);
                let spawned = std::thread::Builder::new()
                    .name("model-prices-reload".to_owned())
                    .spawn(move || {
                        let prices = Arc::new(ModelPrices::from_default_files(&path));
                        let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        state.prices = prices;
                        state.stamp = stamp;
                        state.loading = false;
                    });
                if let Err(error) = spawned {
                    state.loading = false;
                    tracing::warn!(error = %error, "failed to start the model price reload");
                }
            }
        }
        Arc::clone(&state.prices)
    }
}
