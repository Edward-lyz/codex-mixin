//! List-price cost estimates from models.dev.
//!
//! Prices come from the models.dev catalog the metadata resolver already
//! caches; the snapshot bundled at build time answers until that cache can be
//! read.
//! A maker's canonical id can supply an unambiguous price for a release
//! listed under a different name. Resolve names within the requested
//! namespace before considering a bare id shared across vendors.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// How often a running gateway checks whether the models.dev cache changed.
const PRICE_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Upper bound on the per-model lookup memo, so a long-lived table cannot
/// accumulate every id ever seen.
const PRICE_MEMO_CAP: usize = 256;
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
const AGY_EFFORT_SUFFIXES: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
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
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawRates")]
struct Rates {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

// Both the catalog loader and the Mixin wire format admit only finite rates.
// NaN cannot enter the equality comparison of saved provider snapshots.
impl Eq for Rates {}

impl TryFrom<RawRates> for Rates {
    type Error = &'static str;

    fn try_from(raw: RawRates) -> Result<Self, Self::Error> {
        if [raw.cache_read, raw.cache_write]
            .into_iter()
            .flatten()
            .any(|rate| !rate.is_finite() || rate < 0.0)
        {
            return Err("invalid cache rate");
        }
        raw.resolve(None).ok_or("invalid model rate")
    }
}

/// What one model costs: base rates and the rates a whole request is billed
/// at once its prompt exceeds a size, smallest size first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelPrice {
    base: Rates,
    tiers: Vec<(u64, Rates)>,
}

impl ModelPrice {
    // Tier selection walks backwards from the highest context threshold.
    // A peer must preserve the order used by RawCost::price.
    pub(super) fn has_ordered_tiers(&self) -> bool {
        self.tiers.first().is_none_or(|(above, _)| *above > 0)
            && self.tiers.is_sorted_by_key(|(above, _)| *above)
    }

    fn has_charge(&self) -> bool {
        self.base.has_charge() || self.tiers.iter().any(|(_, rates)| rates.has_charge())
    }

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
    fn has_charge(&self) -> bool {
        self.input > 0.0
            || self.output > 0.0
            || self.cache_read.is_some_and(|rate| rate > 0.0)
            || self.cache_write.is_some_and(|rate| rate > 0.0)
    }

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
pub struct ModelPrices {
    by_id: HashMap<Box<str>, Arc<ModelPrice>>,
    /// Ids with their namespace ("siliconflow/deepseek-r1-0528"): a relay's
    /// own listing of a model it serves under that name.
    by_qualified: HashMap<Box<str>, Arc<ModelPrice>>,
    /// Undated ids whose undated and dated listings all share one price.
    by_family: HashMap<Box<str>, Arc<ModelPrice>>,
    by_alias: HashMap<Box<str>, Arc<ModelPrice>>,
    /// Exact canonical names, kept out of family and alias generation.
    /// A known but unpriced name still reserves its maker's namespace.
    by_canonical: HashMap<Box<str>, Option<Arc<ModelPrice>>>,
    /// Model vendors models.dev names in canonical ids ("openai", "anthropic").
    vendors: HashSet<Box<str>>,
    memo: Mutex<HashMap<Box<str>, Option<Arc<ModelPrice>>>>,
}

/// Bit-pattern identity for interning equal rate cards without making `f64`
/// part of an `Eq` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RateKey([u64; 4]);

impl Rates {
    fn key(&self) -> RateKey {
        RateKey([
            float_bits(self.input),
            float_bits(self.output),
            self.cache_read.map_or(u64::MAX, float_bits),
            self.cache_write.map_or(u64::MAX, float_bits),
        ])
    }
}

fn float_bits(value: f64) -> u64 {
    // Normalize -0.0 so equal rates intern to the same entry.
    if value == 0.0 { 0 } else { value.to_bits() }
}

/// Hashable identity of one complete rate card.
type PriceKey = (RateKey, Vec<(u64, RateKey)>);

fn price_key(price: &ModelPrice) -> PriceKey {
    (
        price.base.key(),
        price
            .tiers
            .iter()
            .map(|(above, rates)| (*above, rates.key()))
            .collect(),
    )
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

/// Remember disagreements so a third listing cannot erase an earlier conflict.
fn note_price(
    prices: &mut HashMap<Box<str>, Option<Arc<ModelPrice>>>,
    name: Box<str>,
    price: &Arc<ModelPrice>,
) {
    prices
        .entry(name)
        .and_modify(|existing| {
            if existing.as_ref().is_some_and(|existing| existing != price) {
                *existing = None;
            }
        })
        .or_insert_with(|| Some(Arc::clone(price)));
}

impl ModelPrices {
    /// One rates snapshot per directory, using the same catalog and vendor
    /// fallback as the request ledger. Never price a provider-qualified alias.
    pub fn for_directory() -> Self {
        Self::from_default_files(&super::models_dev::metadata_catalog_path())
    }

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
        // Deserialize the bundled snapshot straight from the zstd stream.
        let catalog = super::models_dev::deserialize_bundled_catalog()?;
        Self::from_catalog(catalog)
    }

    fn from_catalog_file(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        Self::from_catalog_reader(std::io::BufReader::new(file))
    }

    fn from_catalog_reader<R: std::io::Read>(reader: R) -> anyhow::Result<Self> {
        let catalog: HashMap<String, RawProvider> = serde_json::from_reader(reader)
            .context("models.dev catalog has an unexpected shape")?;
        Self::from_catalog(catalog)
    }

    fn from_catalog(catalog: HashMap<String, RawProvider>) -> anyhow::Result<Self> {
        // Every listing of a model id, then the one priced by its vendor. A
        // listing named without a namespace, then the model id itself, break
        // ties, so the choice never depends on map order.
        type Listing<'a> = (&'a str, &'a str, Option<&'a str>, Arc<ModelPrice>);
        let mut bare = HashMap::<Box<str>, Vec<Listing>>::new();
        let mut qualified = HashMap::<Box<str>, Vec<Listing>>::new();
        let mut by_canonical = HashMap::new();
        let mut unquoted = Vec::new();
        let mut vendors = HashSet::new();
        // Many listings repeat one rate card; keep a single allocation for it.
        let mut interned = HashMap::<PriceKey, Arc<ModelPrice>>::new();
        for (provider_id, provider) in &catalog {
            for (model_id, model) in &provider.models {
                let canonical = model
                    .canonical_model_id
                    .as_deref()
                    .and_then(|canonical| canonical.split_once('/'));
                // A reseller can point at the same release without speaking
                // for its maker. Only the maker can claim a canonical name.
                let claimed = canonical
                    .filter(|(maker, name)| {
                        *maker == provider_id.as_str() && !maker.is_empty() && !name.contains('/')
                    })
                    .and_then(|(maker, name)| {
                        let name = normalize(name);
                        (!name.is_empty()).then(|| {
                            let full = format!("{}/{name}", normalize(maker));
                            (full.into_boxed_str(), name)
                        })
                    });
                let Some(price) = model.cost.as_ref().and_then(RawCost::price) else {
                    if let Some((full, _)) = claimed {
                        unquoted.push(full);
                    }
                    continue;
                };
                let price = interned
                    .entry(price_key(&price))
                    .or_insert_with(|| Arc::new(price))
                    .clone();
                let vendor = canonical.map(|(vendor, _)| vendor);
                vendors.extend(vendor.map(|vendor| Box::<str>::from(normalize(vendor))));
                let id = normalize(model_id);
                if let Some((full, name)) = claimed {
                    note_price(&mut by_canonical, full, &price);
                    if name != id {
                        note_price(&mut by_canonical, name.into_boxed_str(), &price);
                    }
                }
                let listing = (provider_id.as_str(), model_id.as_str(), vendor, price);
                if model_id.contains('/') {
                    qualified
                        .entry(Box::<str>::from(normalize_qualified(model_id)))
                        .or_default()
                        .push(listing.clone());
                }
                bare.entry(id.into_boxed_str()).or_default().push(listing);
            }
        }
        // Reserve unquoted names after collecting prices. A missing price
        // cannot contradict a valid quote for the same release.
        for full in unquoted {
            by_canonical.entry(full).or_default();
        }
        let pick = |listings: HashMap<Box<str>, Vec<Listing>>| {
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
                    Some((id, price))
                })
                .collect::<HashMap<_, _>>()
        };
        for (name, price) in &mut by_canonical {
            // A maker's own direct listing (even zero) outranks its aliases.
            // Resolve this before 'pick' discards the origin of bare prices.
            let direct = name.split_once('/').and_then(|(maker, id)| {
                bare.get(id)?
                    .iter()
                    .filter(|(provider, model, _, _)| {
                        !model.contains('/') && normalize(provider) == maker
                    })
                    .min_by_key(|(_, model, _, _)| *model)
                    .map(|(_, _, _, listed)| Arc::clone(listed))
            });
            // An entirely free alias only establishes that its own id is free.
            if direct.is_some() || !price.as_deref().is_some_and(ModelPrice::has_charge) {
                *price = direct;
            }
        }
        let by_id = pick(bare);
        let by_qualified = pick(qualified);
        // A name several listings share keeps a price only when they agree.
        let unambiguous = |names: &mut dyn Iterator<Item = (&str, &Arc<ModelPrice>)>| {
            let mut found = HashMap::<Box<str>, Option<Arc<ModelPrice>>>::new();
            for (name, price) in names {
                note_price(&mut found, name.into(), price);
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
            (strip_date_suffix(id) == &**id)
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
            by_canonical,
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
        let qualified = model.contains('/').then(|| normalize_qualified(model));
        let canonical = self.by_canonical.get(qualified.as_deref().unwrap_or(&id));
        // Once a maker claims this exact name, a different vendor's bare
        // price must never fill it, even if quotes are missing or disagree.
        let bare = match model.rsplit_once('/') {
            Some((namespace, _)) => {
                canonical.is_none() && self.vendors.contains(normalize(namespace).as_str())
            }
            None => true,
        };
        let found = qualified
            .as_deref()
            .and_then(|name| self.by_qualified.get(name))
            .or_else(|| bare.then(|| self.by_id.get(id.as_str())).flatten())
            .or_else(|| bare.then(|| self.by_family.get(undated)).flatten())
            .or_else(|| bare.then(|| self.by_alias.get(undated)).flatten())
            .or_else(|| canonical.and_then(Option::as_ref))
            .cloned();
        if memo.len() >= PRICE_MEMO_CAP {
            memo.clear();
        }
        memo.insert(Box::<str>::from(model), found.clone());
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

/// Prices that follow the models.dev cache in a long-running gateway.
///
/// Fully priced routes need only their own rate cards. An unpriced route
/// can report any model at stream completion, so keep the already resolved
/// price index for that catalog generation. Raw metadata is never retained.
#[derive(Debug, Default)]
pub(crate) struct LivePrices {
    state: Arc<Mutex<LiveState>>,
    /// Serializes catalog loads so concurrent first-time misses do
    /// not parse `models_dev_api.json` simultaneously.
    load_lock: Arc<Mutex<()>>,
}

#[derive(Debug, Default)]
struct LiveState {
    routes: HashMap<Box<str>, Arc<ModelPrice>>,
    catalog: Option<Arc<ModelPrices>>,
    stamp: Option<(u64, SystemTime)>,
    checked_at: Option<Instant>,
}

enum PriceSource {
    Route(Arc<ModelPrice>),
    Catalog(Arc<ModelPrices>),
}

impl LiveState {
    fn cached(&self, model: &str) -> Option<PriceSource> {
        self.routes
            .get(model)
            .cloned()
            .map(PriceSource::Route)
            .or_else(|| self.catalog.clone().map(PriceSource::Catalog))
    }
}

/// Size and modification time; None when the cache is absent.
fn cache_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

fn load_default_prices_blocking(path: &Path) -> ModelPrices {
    let in_multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if in_multi_thread {
        tokio::task::block_in_place(|| ModelPrices::from_default_files(path))
    } else {
        ModelPrices::from_default_files(path)
    }
}

impl LivePrices {
    pub(crate) fn load() -> Self {
        let path = super::models_dev::metadata_catalog_path();
        Self {
            state: Arc::new(Mutex::new(LiveState {
                stamp: cache_stamp(&path),
                checked_at: Some(Instant::now()),
                ..LiveState::default()
            })),
            load_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Publish a consistent snapshot for active routes and return the same
    /// index to the caller for pricing legacy rows.
    pub(crate) fn prewarm(&self, models: &[String]) -> Arc<ModelPrices> {
        let _guard = self
            .load_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let path = super::models_dev::metadata_catalog_path();
        let stamp = cache_stamp(&path);
        let prices = Arc::new(load_default_prices_blocking(&path));
        let mut next = LiveState {
            stamp,
            checked_at: Some(Instant::now()),
            ..LiveState::default()
        };
        for model in models {
            if next.routes.contains_key(model.as_str()) {
                continue;
            }
            if next.routes.len() < PRICE_MEMO_CAP
                && let Some(price) = prices.lookup(model)
            {
                next.routes.insert(model.as_str().into(), price);
            } else {
                next.routes = HashMap::new();
                next.catalog = Some(Arc::clone(&prices));
                break;
            }
        }
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = next;
        prices
    }

    /// An unpriced route can consult another name in exactly the same
    /// snapshot, even if the catalog is refreshed while recording a reply.
    pub(crate) fn lookup_or_else(
        &self,
        model: &str,
        fallback: impl FnOnce(&ModelPrices) -> Option<Arc<ModelPrice>>,
    ) -> Option<Arc<ModelPrice>> {
        match self.source(model) {
            PriceSource::Route(price) => Some(price),
            PriceSource::Catalog(prices) => prices.lookup(model).or_else(|| fallback(&prices)),
        }
    }

    /// Only a changed file or a route outside the configured set needs a load.
    fn source(&self, model: &str) -> PriceSource {
        let now = Instant::now();
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state
                .checked_at
                .is_none_or(|checked| now.duration_since(checked) >= PRICE_RECHECK_INTERVAL)
            {
                state.checked_at = Some(now);
                let path = super::models_dev::metadata_catalog_path();
                let stamp = cache_stamp(&path);
                if stamp != state.stamp {
                    state.routes.clear();
                    state.catalog = None;
                    state.stamp = stamp;
                }
            }
            if let Some(found) = state.cached(model) {
                return found;
            }
        }
        let _guard = self
            .load_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(found) = state.cached(model) {
                return found;
            }
        }
        let path = super::models_dev::metadata_catalog_path();
        let stamp = cache_stamp(&path);
        let prices = Arc::new(load_default_prices_blocking(&path));
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = LiveState {
            catalog: Some(Arc::clone(&prices)),
            stamp,
            checked_at: Some(Instant::now()),
            ..LiveState::default()
        };
        PriceSource::Catalog(prices)
    }
}
