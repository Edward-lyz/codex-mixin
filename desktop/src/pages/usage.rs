//! Usage page: daily totals from `usage --daily`, compared with the period
//! before, plus a per-model breakdown.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{Datelike as _, Timelike as _};
use gpui_kit::assets::IconName;
use gpui_kit::base::{Progress, ProgressIndicator};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::{AreaChart, BarChart};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, Context, ElementId, Entity,
    Hsla, InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity,
    Window, div, list, prelude::FluentBuilder as _, px,
};
use rust_i18n::t;
use serde::Deserialize;

use super::agents::agent_icon;
use super::connection::choice_button;
use super::placeholder;
use crate::model::{LocalUsageAgent, UsageSeriesBucket};
use crate::quota_card::{
    MiniActivityBar, ProviderMiniSeries, ProviderSpendSummary, QuotaCardDensity, render_quota_card,
};
use crate::store::{QUOTA_REFRESH_INTERVAL, RelayUsageChanged, Store, query};
use crate::theme;
use crate::tr;
use crate::widgets::{Segmented, page_header, status_dot};

const RANGES: [u64; 4] = [1, 7, 30, 90];
const SECONDS_PER_DAY: i64 = 86_400;
const TRAFFIC_POLL_INTERVAL: Duration = Duration::from_secs(15);
const OVERVIEW_POLL_INTERVAL: Duration = Duration::from_secs(60);

fn range_series_window(days: u64) -> &'static str {
    match days {
        1 => "24h",
        7 => "7d",
        30 => "30d",
        _ => "90d",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UsageChartMode {
    Traffic,
    Tokens,
}

#[derive(Debug, Default, Deserialize)]
struct DailyUsage {
    day: i64,
    provider_id: String,
    model_id: String,
    request_count: u64,
    #[serde(default)]
    error_count: u64,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    observed_cache_read_tokens: Option<u64>,
    #[serde(default)]
    observed_uncached_input_tokens: Option<u64>,
    #[serde(default)]
    cache_hit_percent: Option<f64>,
    #[serde(default)]
    cache_creation_tokens: u64,
    #[serde(default)]
    unpriced_request_count: u64,
    #[serde(default)]
    estimated_cost_usd: Option<f64>,
    #[serde(default)]
    average_ttft_ms: Option<f64>,
    #[serde(default)]
    output_tps: Option<f64>,
}

// Only the CLI knows which replies reported cache usage. Its observed misses
// already include cache writes. A legacy percentage cannot weight another row.
#[derive(Clone, Copy, Default)]
enum CacheSamples {
    #[default]
    Empty,
    Observed {
        hits: u128,
        misses: u128,
    },
    Unweighted(Option<f64>),
}

impl CacheSamples {
    fn add(&mut self, row: &DailyUsage) {
        let counts = match (
            row.observed_cache_read_tokens,
            row.observed_uncached_input_tokens,
        ) {
            (Some(hits), Some(misses)) => Some((hits, misses)),
            (None, None)
                if row.cache_read_tokens > 0
                    || row.cache_creation_tokens > 0
                    || row.cache_hit_percent.is_some() =>
            {
                let misses = row.input_tokens.saturating_add(row.cache_creation_tokens);
                Some((row.cache_read_tokens, misses))
            }
            _ => None,
        };
        *self = match (*self, counts) {
            (Self::Empty, Some((hits, misses))) => Self::Observed {
                hits: hits.into(),
                misses: misses.into(),
            },
            (Self::Observed { hits, misses }, Some((h, m))) => Self::Observed {
                hits: hits + u128::from(h),
                misses: misses + u128::from(m),
            },
            (Self::Empty, None) => Self::Unweighted(
                row.cache_hit_percent
                    .filter(|rate| (0.0..=100.0).contains(rate)),
            ),
            _ => Self::Unweighted(None),
        };
    }

    fn percent(self) -> Option<f64> {
        match self {
            Self::Observed { hits, misses } if hits + misses > 0 => {
                Some(hits as f64 / (hits + misses) as f64 * 100.0)
            }
            Self::Unweighted(rate) => rate,
            _ => None,
        }
    }

    fn detail(self) -> SharedString {
        match self {
            Self::Observed { hits, misses } if hits + misses > 0 => {
                let total = hits + misses;
                tr!("usage.cache_sample", hits = hits, total = total)
            }
            Self::Unweighted(Some(_)) => tr!("usage.cache_reported"),
            Self::Unweighted(None) => tr!("usage.cache_missing_counts"),
            _ => tr!("usage.cache_no_sample"),
        }
    }
}

enum Comparison {
    Relative(f64, f64),
    Rate(CacheSamples, CacheSamples),
}

#[derive(Clone, Default)]
struct Totals {
    requests: u64,
    errors: u64,
    input: u64,
    output: u64,
    cache: CacheSamples,
    cost: f64,
    unpriced: u64,
    /// Request-weighted latency sum, divided by `latency_requests`.
    latency_sum: f64,
    latency_requests: u64,
}

impl Totals {
    fn add(&mut self, row: &DailyUsage) {
        self.requests += row.request_count;
        self.errors += row.error_count;
        self.input += row.input_tokens + row.cache_read_tokens + row.cache_creation_tokens;
        self.output += row.output_tokens;
        self.cache.add(row);
        self.cost += row.estimated_cost_usd.unwrap_or_default();
        self.unpriced += row.unpriced_request_count;
        if let Some(latency) = row.average_ttft_ms {
            self.latency_sum += latency * row.request_count as f64;
            self.latency_requests += row.request_count;
        }
    }

    fn latency(&self) -> Option<f64> {
        (self.latency_requests > 0).then(|| self.latency_sum / self.latency_requests as f64)
    }

    fn cost_label(&self) -> String {
        if self.unpriced > 0 && self.unpriced == self.requests {
            return NO_VALUE.to_owned();
        }
        crate::quota_card::format_usd(self.cost, self.unpriced > 0)
    }
}

/// Newest turns loaded by the Turn view.
const TURN_LIMIT: usize = 200;
/// How often the Turn view reads new turns while it follows the ledger.
const FOLLOW_INTERVAL: Duration = Duration::from_secs(3);
/// Turns of the selected session listed in the inspector.
const SESSION_TURNS: usize = 8;
const TURN_TIME_WIDTH: f32 = 76.0;
const TURN_AGENT_WIDTH: f32 = 112.0;
const TURN_TOKEN_WIDTH: f32 = 56.0;
const TURN_CACHE_WIDTH: f32 = 96.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UsageView {
    Overview,
    Turns,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnFilter {
    All,
    Failed,
    Unpriced,
}

/// One upstream reply from `usage --turns`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Turn {
    at_ms: i64,
    session: String,
    #[serde(default)]
    session_display: Option<String>,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    local_call_id: Option<String>,
    provider_id: String,
    catalog_slug: String,
    #[serde(default)]
    upstream_model_id: String,
    returned_model: Option<String>,
    model_matches: Option<bool>,
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    #[serde(default)]
    reasoning_chars: u64,
    #[serde(default)]
    cache_hit_percent: Option<f64>,
    #[serde(default)]
    ttft_ms: Option<f64>,
    #[serde(default)]
    output_tps: Option<f64>,
    #[serde(default)]
    estimated_cost_usd: Option<f64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TurnList {
    Gateway(Vec<Turn>),
    Offline {
        turns: Vec<Turn>,
        unreadable_agents: Vec<String>,
    },
}

impl Turn {
    fn key(&self) -> String {
        if let Some(id) = &self.local_call_id {
            return id.clone();
        }
        format!(
            "{}-{}-{}-{}-{}",
            self.at_ms, self.session, self.provider_id, self.upstream_model_id, self.catalog_slug
        )
    }

    fn failed(&self) -> bool {
        self.status == "failed"
    }

    fn is_local(&self) -> bool {
        self.source.as_deref() == Some("local_session")
    }

    fn cost_detail(&self) -> (String, SharedString) {
        if self.failed() {
            return (NO_VALUE.to_owned(), tr!("usage.turn.cost_failed"));
        }
        if self.is_local() {
            return (NO_VALUE.to_owned(), tr!("usage.turn.cost_local"));
        }
        let Some(cost) = self
            .estimated_cost_usd
            .filter(|cost| cost.is_finite() && *cost >= 0.0)
        else {
            let detail = if self.tokens().is_some() {
                tr!("usage.turn.cost_missing")
            } else {
                tr!("usage.turn.cost_no_usage")
            };
            return (NO_VALUE.to_owned(), detail);
        };
        // Display the recorded estimate at reply precision, without repricing
        // the turn against today's rates or adding reasoning tokens again.
        let label = if cost > 0.0 && cost < 0.000001 {
            "<$0.000001".to_owned()
        } else {
            let mut amount = format!("${cost:.6}");
            for _ in 0..4 {
                if !amount.ends_with('0') {
                    break;
                }
                amount.pop();
            }
            amount
        };
        (label, tr!("usage.turn.cost_priced"))
    }

    fn title(&self) -> SharedString {
        self.session_display
            .clone()
            .map(SharedString::from)
            .unwrap_or_else(|| {
                if self.is_local() {
                    tr!("usage.turn.local_title", id = self.session)
                } else {
                    self.session.clone().into()
                }
            })
    }

    fn render_agent(&self, local_agents: &[LocalUsageAgent], cx: &App) -> impl IntoElement {
        let cell = h_flex()
            .w(px(TURN_AGENT_WIDTH))
            .flex_none()
            .overflow_hidden();
        let Some(client) = self.client.as_deref().filter(|name| *name != "gateway") else {
            return cell
                .truncate()
                .text_color(cx.theme().colors.muted_foreground)
                .child(tr!("usage.turn.unknown_source"));
        };
        let icon = match local_agents.iter().find(|agent| agent.client == client) {
            Some(agent) => agent_icon(&agent.id, cx),
            None => agent_icon(&client.to_ascii_lowercase().replace(' ', "-"), cx),
        };
        cell.gap_1p5()
            .child(div().flex_none().child(icon))
            .child(div().truncate().child(agent_label(client)))
    }

    fn cache_hit(&self) -> String {
        self.cache_hit_percent
            .map_or_else(|| NO_VALUE.to_owned(), |percent| format!("{percent:.1}%"))
    }

    fn tokens(&self) -> Option<u64> {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        ]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add)
    }

    fn unpriced(&self) -> bool {
        self.status == "completed"
            && !self.is_local()
            && self.tokens().is_some()
            && self.estimated_cost_usd.is_none()
    }

    /// Clock time for today's turns, date and time for older ones.
    fn time(&self, today: chrono::NaiveDate) -> SharedString {
        let Some(time) = chrono::DateTime::from_timestamp_millis(self.at_ms) else {
            return NO_VALUE.into();
        };
        let local = time.with_timezone(&chrono::Local);
        let format = if local.date_naive() == today {
            "%H:%M:%S"
        } else {
            "%m-%d %H:%M"
        };
        local.format(format).to_string().into()
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [
                self.session.as_str(),
                self.session_display.as_deref().unwrap_or_default(),
                self.client.as_deref().unwrap_or_default(),
                self.catalog_slug.as_str(),
                self.upstream_model_id.as_str(),
                self.provider_id.as_str(),
            ]
            .iter()
            .any(|field| field.to_lowercase().contains(query))
    }
}

fn agent_label(client: &str) -> SharedString {
    match client {
        "Claude" => "Claude Code".into(),
        "agy" => "Antigravity CLI".into(),
        _ => client.to_owned().into(),
    }
}

fn local_usage_agents(cx: &App) -> &[LocalUsageAgent] {
    let store = Store::global(cx);
    let store = store.read(cx);
    if store.preview() {
        return &[];
    }
    store
        .interface
        .value
        .as_ref()
        .map_or(&[], |interface| interface.local_usage_agents.as_slice())
}

#[derive(Clone)]
struct DayBar {
    label: SharedString,
    tokens: f64,
}

#[derive(Clone)]
struct TrafficPoint {
    label: SharedString,
    requests: f64,
    cached: f64,
    errors: f64,
}

pub struct UsagePage {
    view: UsageView,
    // A cloud overview replaces local totals. Mixing them would bill this
    // computer's remote calls twice. Session rows are always local.
    remote: Option<String>,
    range: usize,
    rows: Option<Vec<DailyUsage>>,
    rows_generation: u64,
    error: Option<SharedString>,
    loading: bool,
    chart_mode: UsageChartMode,
    traffic_open: bool,
    trends_only: bool,
    traffic_buckets: Option<Vec<UsageSeriesBucket>>,
    traffic_loading: bool,
    traffic_generation: u64,
    traffic_error: Option<SharedString>,
    /// Per-provider hourly buckets for the last 24h (feeds 5h mini bars & 24h spend).
    hourly_by_provider: Vec<UsageSeriesBucket>,
    hourly_loading: bool,
    hourly_stale: bool,
    hourly_generation: u64,
    hourly_error: Option<SharedString>,
    limits_open: bool,
    show_all_providers: bool,
    turns: Option<Vec<Turn>>,
    turn_list: ListState,
    turn_rows: HashMap<usize, Entity<TurnRow>>,
    row_agents: Vec<LocalUsageAgent>,
    row_theme: SharedString,
    turns_error: Option<SharedString>,
    unreadable_agents: Vec<String>,
    turns_loading: bool,
    turns_generation: u64,
    include_local: bool,
    agent_filter: Option<String>,
    known_agents: BTreeSet<String>,
    /// Whether the console shows this page; the Turn view only polls then.
    active: bool,
    /// Whether the Turn view reads new turns as they are recorded.
    follow: bool,
    /// Last quota refresh started by this page, to avoid refreshing on every visit.
    last_quota_refresh: Option<Instant>,
    turn_filter: TurnFilter,
    selected_turn: Option<String>,
    /// Turns that arrived with the last read, drawn with an entrance.
    fresh: HashSet<String>,
    search: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

fn today() -> i64 {
    chrono::Local::now().timestamp().div_euclid(SECONDS_PER_DAY)
}

fn day_label(day: i64) -> SharedString {
    chrono::DateTime::from_timestamp(day * SECONDS_PER_DAY, 0)
        .map(|time| time.format("%m-%d").to_string())
        .unwrap_or_default()
        .into()
}

pub fn compact_number(value: f64) -> String {
    if value >= 1_000_000_000.0 {
        format!("{:.2}B", value / 1_000_000_000.0)
    } else if value >= 1_000_000.0 {
        format!("{:.2}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}K", value / 1_000.0)
    } else {
        format!("{value:.0}")
    }
}

impl UsagePage {
    pub fn new(turns_first: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("usage.turn.search")));
        let search_subscription = cx.subscribe(&search, |page, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                page.turn_list.reset(0);
                cx.notify();
            }
        });
        let store = Store::global(cx);
        let relay_subscription =
            cx.subscribe(&store, |page, store, event: &RelayUsageChanged, cx| {
                if !page.active || page.view != UsageView::Overview {
                    return;
                }
                if let Some(id) = &page.remote
                    && event.0.contains(id)
                {
                    // Preserve a refresh observed during a slower chart read.
                    page.hourly_stale = page.hourly_loading;
                    page.reload(cx);
                }
                store.update(cx, |store, cx| {
                    for id in &event.0 {
                        if page.remote.as_ref().is_none_or(|current| current == id)
                            && !store
                                .pinned_quota
                                .as_ref()
                                .is_some_and(|(pinned, _)| pinned == id)
                        {
                            store.refresh_dirty_relay(id, cx);
                        }
                    }
                });
            });
        let store_subscription = cx.observe(&store, |page, store, cx| {
            if let Some(id) = &page.remote
                && store.read(cx).providers.value.as_ref().is_some_and(|list| {
                    !list.providers.iter().any(|p| {
                        p.enabled && &p.id == id && p.preset_id.as_deref() == Some("remote-mixin")
                    })
                })
            {
                page.remote = None;
                page.rows = None;
                page.error = None;
                page.reload(cx);
            }
            cx.notify();
        });
        // Follow the ledger while the Turn view is on screen; the loop ends
        // with the page.
        cx.spawn(async move |page, cx| {
            loop {
                cx.background_executor().timer(FOLLOW_INTERVAL).await;
                let polled = page.update(cx, |page, cx| {
                    if page.active
                        && page.follow
                        && !page.include_local
                        && page.view == UsageView::Turns
                    {
                        page.reload_turns(cx);
                    }
                });
                if polled.is_err() {
                    break;
                }
            }
        })
        .detach();
        // Refresh the 24h traffic series while Overview is visible.
        cx.spawn(async move |page, cx| {
            loop {
                cx.background_executor().timer(TRAFFIC_POLL_INTERVAL).await;
                let polled = page.update(cx, |page, cx| {
                    if page.periodic_overview(cx) && page.traffic_open && RANGES[page.range] == 1 {
                        page.reload_traffic(cx);
                    }
                });
                if polled.is_err() {
                    break;
                }
            }
        })
        .detach();
        // Keep the Overview totals and provider series current while this page
        // is visible. The 24h traffic chart has its own faster poll above.
        cx.spawn(async move |page, cx| {
            loop {
                cx.background_executor().timer(OVERVIEW_POLL_INTERVAL).await;
                let polled = page.update(cx, |page, cx| {
                    if page.active && page.view == UsageView::Overview {
                        Store::global(cx).update(cx, |store, cx| store.check_relay_activity(cx));
                    }
                    if page.periodic_overview(cx) && !page.loading {
                        page.reload_daily(cx);
                        page.reload_hourly_by_provider(cx);
                        if page
                            .last_quota_refresh
                            .is_none_or(|time| time.elapsed() >= QUOTA_REFRESH_INTERVAL)
                        {
                            page.last_quota_refresh = Some(Instant::now());
                            page.refresh_all_quotas(false, cx);
                        }
                        if page.traffic_open && RANGES[page.range] != 1 {
                            page.reload_traffic(cx);
                        }
                    }
                });
                if polled.is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut page = Self {
            remote: None,
            view: if turns_first {
                UsageView::Turns
            } else {
                UsageView::Overview
            },
            range: 2,
            rows: None,
            rows_generation: 0,
            error: None,
            loading: false,
            chart_mode: UsageChartMode::Traffic,
            traffic_open: true,
            trends_only: false,
            traffic_buckets: None,
            traffic_loading: false,
            traffic_generation: 0,
            traffic_error: None,
            hourly_by_provider: Vec::new(),
            hourly_loading: false,
            hourly_stale: false,
            hourly_generation: 0,
            hourly_error: None,
            limits_open: true,
            show_all_providers: false,
            turns: None,
            turn_rows: HashMap::new(),
            row_agents: Vec::new(),
            row_theme: SharedString::default(),
            // Measure the next row even when the last visible row fits exactly.
            // Otherwise GPUI can calculate a zero scroll range at that boundary.
            turn_list: ListState::new(0, ListAlignment::Top, px(1.0)),
            turns_error: None,
            unreadable_agents: Vec::new(),
            turns_loading: false,
            turns_generation: 0,
            include_local: false,
            agent_filter: None,
            known_agents: BTreeSet::new(),
            active: true,
            follow: true,
            last_quota_refresh: None,
            turn_filter: TurnFilter::All,
            selected_turn: None,
            fresh: HashSet::new(),
            search,
            _subscriptions: vec![search_subscription, store_subscription, relay_subscription],
        };
        if turns_first {
            page.reload_turns(cx);
        } else {
            page.reload(cx);
            page.refresh_quotas_if_due(cx);
        }
        page
    }

    /// Called by the console when it shows or leaves this page.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        let was_active = self.active;
        self.active = active;
        if active && !was_active {
            if self.view == UsageView::Turns {
                self.reload_turns(cx);
            } else {
                self.reload(cx);
                // Quota may have changed while the page was hidden. Reopening
                // starts a read immediately; the background poll stays throttled.
                self.refresh_quotas_now(cx);
            }
        }
    }

    // The CLI marks community relays. Keep interactive reads, local charts
    // and direct gateways live without polling a relay from short-lived CLIs.
    fn periodic_overview(&self, cx: &App) -> bool {
        self.active
            && self.view == UsageView::Overview
            && self.remote.as_ref().is_none_or(|id| {
                Store::global(cx)
                    .read(cx)
                    .providers
                    .value
                    .as_ref()
                    .is_some_and(|list| {
                        list.providers
                            .iter()
                            .any(|p| &p.id == id && !p.remote_relay)
                    })
            })
    }

    fn refresh_all_quotas(&self, include_relay: bool, cx: &mut Context<Self>) {
        let store = Store::global(cx);
        if store.read(cx).preview() {
            return;
        }
        let ids: Vec<String> = store
            .read(cx)
            .providers
            .value
            .as_ref()
            .map(|list| {
                list.providers
                    .iter()
                    .filter(|provider| {
                        provider.enabled && (include_relay || !provider.remote_relay)
                    })
                    .map(|provider| provider.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        store.update(cx, |store, cx| {
            for id in &ids {
                store.refresh_quota(id, cx);
            }
        });
    }

    fn refresh_quotas_if_due(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self
            .last_quota_refresh
            .is_some_and(|last| now.duration_since(last) < QUOTA_REFRESH_INTERVAL)
        {
            return;
        }
        self.refresh_quotas_now(cx);
    }

    fn refresh_quotas_now(&mut self, cx: &mut Context<Self>) {
        // The store keeps one quota read in flight per provider, so forcing
        // this on activation cannot stack requests.
        self.last_quota_refresh = Some(Instant::now());
        self.refresh_all_quotas(true, cx);
    }

    fn usage_args(&self) -> Vec<String> {
        match &self.remote {
            Some(id) => vec!["remote".into(), "usage".into(), id.clone()],
            None => vec!["usage".into()],
        }
    }

    fn reload_traffic(&mut self, cx: &mut Context<Self>) {
        self.traffic_generation = self.traffic_generation.wrapping_add(1);
        let generation = self.traffic_generation;
        self.traffic_loading = true;
        let window = range_series_window(RANGES[self.range]);
        let mut args = self.usage_args();
        args.extend([
            "--series".into(),
            "--window".into(),
            window.into(),
            "--json".into(),
        ]);
        let task = query::<Vec<UsageSeriesBucket>>(args, cx);
        cx.spawn(async move |page, cx| {
            let result = task.await;
            page.update(cx, |page, cx| {
                if page.traffic_generation != generation {
                    return;
                }
                page.traffic_loading = false;
                match result {
                    Ok(buckets) => {
                        page.traffic_buckets = Some(buckets);
                        page.traffic_error = None;
                    }
                    Err(error) => page.traffic_error = Some(error.message.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reload_hourly_by_provider(&mut self, cx: &mut Context<Self>) {
        if self.hourly_loading {
            return;
        }
        self.hourly_loading = true;
        self.hourly_stale = false;
        self.hourly_generation = self.hourly_generation.wrapping_add(1);
        let generation = self.hourly_generation;
        let mut args = self.usage_args();
        args.extend([
            "--series".into(),
            "--window".into(),
            "24h".into(),
            "--by-provider".into(),
            "--json".into(),
        ]);
        let task = query::<Vec<UsageSeriesBucket>>(args, cx);
        cx.spawn(async move |page, cx| {
            let result = task.await;
            page.update(cx, |page, cx| {
                if page.hourly_generation != generation {
                    return;
                }
                page.hourly_loading = false;
                match result {
                    Ok(buckets) => {
                        page.hourly_by_provider = buckets;
                        page.hourly_error = None;
                    }
                    Err(error) => page.hourly_error = Some(error.message.into()),
                }
                if page.hourly_stale && page.active && page.view == UsageView::Overview {
                    page.reload_hourly_by_provider(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reload_turns(&mut self, cx: &mut Context<Self>) {
        if self.turns_loading {
            return;
        }
        self.turns_loading = true;
        let generation = self.turns_generation;
        let mut args = vec![
            "usage".into(),
            "--turns".into(),
            "--json".into(),
            "--limit".into(),
            TURN_LIMIT.to_string(),
        ];
        if !local_usage_agents(cx).is_empty() {
            if self.include_local {
                args.push("--include-local".into());
            }
            if let Some(agent) = &self.agent_filter {
                args.push(format!("--agent={agent}"));
            }
        }
        let task = query::<TurnList>(args, cx);
        // Only a manual local refresh has a visible loading indicator.
        if self.include_local || self.turns.is_none() {
            cx.notify();
        }
        cx.spawn(async move |page, cx| {
            let result = task.await;
            page.update(cx, |page, cx| {
                page.turns_loading = false;
                if generation != page.turns_generation {
                    if page.active && page.view == UsageView::Turns {
                        page.reload_turns(cx);
                    }
                    return;
                }
                match result {
                    Ok(list) => {
                        let (turns, unreadable_agents) = match list {
                            TurnList::Gateway(turns) => (turns, Vec::new()),
                            TurnList::Offline {
                                turns,
                                unreadable_agents,
                            } => (turns, unreadable_agents),
                        };
                        if page.turns.as_ref() == Some(&turns) {
                            let changed = page.include_local
                                || page.turns_error.is_some()
                                || !page.fresh.is_empty()
                                || page.unreadable_agents != unreadable_agents;
                            page.fresh.clear();
                            page.turns_error = None;
                            page.unreadable_agents = unreadable_agents;
                            if changed {
                                cx.notify();
                            }
                            return;
                        }
                        if page.selected_turn.is_some() {
                            // A refresh can move the expanded row even at the same count.
                            page.turn_list.remeasure();
                        }
                        // The first read has nothing to compare with, so
                        // only later reads mark turns as new.
                        page.fresh = match &page.turns {
                            Some(previous) => {
                                let known: HashSet<String> =
                                    previous.iter().map(Turn::key).collect();
                                turns
                                    .iter()
                                    .map(Turn::key)
                                    .filter(|key| !known.contains(key))
                                    .collect()
                            }
                            None => HashSet::new(),
                        };
                        page.known_agents.extend(
                            turns
                                .iter()
                                .filter_map(|turn| turn.client.clone())
                                .filter(|name| name != "gateway"),
                        );
                        page.turn_rows.clear();
                        page.turns = Some(turns);
                        page.turns_error = None;
                        page.unreadable_agents = unreadable_agents;
                    }
                    Err(error) => page.turns_error = Some(error.message.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn change_turn_scope(&mut self, cx: &mut Context<Self>) {
        // Let the active CLI query finish before starting a new one. A stale
        // result cannot replace the selected Agent/source or stack log scans.
        self.turns_generation = self.turns_generation.wrapping_add(1);
        self.turns = None;
        self.turn_rows.clear();
        self.turn_list.reset(0);
        self.turns_error = None;
        self.unreadable_agents.clear();
        self.selected_turn = None;
        self.reload_turns(cx);
        cx.notify();
    }

    fn show(&mut self, view: UsageView, cx: &mut Context<Self>) {
        self.view = view;
        if view == UsageView::Turns {
            if self.remote.take().is_some() {
                self.hourly_generation = self.hourly_generation.wrapping_add(1);
                self.hourly_loading = false;
                self.rows_generation = self.rows_generation.wrapping_add(1);
                self.rows = None;
                self.error = None;
                self.loading = false;
            }
            self.reload_turns(cx);
        } else if self.rows.is_none() && !self.loading {
            self.reload(cx);
            self.refresh_quotas_if_due(cx);
        }
        cx.notify();
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        // A different source must never display the previous gateway's
        // chart or spend while the new requests are still in flight.
        if self.rows.is_none() {
            self.traffic_buckets = None;
            self.traffic_error = None;
            self.hourly_by_provider.clear();
            self.hourly_error = None;
            self.hourly_loading = false;
        }
        self.reload_traffic(cx);
        self.reload_hourly_by_provider(cx);
        self.reload_daily(cx);
    }

    fn reload_daily(&mut self, cx: &mut Context<Self>) {
        self.rows_generation = self.rows_generation.wrapping_add(1);
        let generation = self.rows_generation;
        self.loading = true;
        cx.notify();
        // Twice the range so the summary cards can compare with the prior period,
        // and at least 30 days so the Usage limits spend footer always has 7d/30d totals.
        let days = (RANGES[self.range] * 2).max(30);
        let mut args = self.usage_args();
        args.extend([
            "--daily".into(),
            "--json".into(),
            "--days".into(),
            days.to_string(),
        ]);
        let task = query::<Vec<DailyUsage>>(args, cx);
        cx.spawn(async move |page, cx| {
            let result = task.await;
            page.update(cx, |page, cx| {
                if page.rows_generation != generation {
                    return;
                }
                page.loading = false;
                match result {
                    Ok(rows) => {
                        page.rows = Some(rows);
                        page.error = None;
                    }
                    Err(error) => {
                        if page.remote.is_some() {
                            page.rows = None;
                        }
                        page.error = Some(error.message.into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn card(
        icon: IconName,
        title: SharedString,
        value: String,
        comparison: Comparison,
        lower_is_better: bool,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors;
        let change = match comparison {
            Comparison::Relative(current, previous) => {
                (previous > 0.0).then(|| (current - previous) / previous * 100.0)
            }
            Comparison::Rate(current, previous) => current
                .percent()
                .zip(previous.percent())
                .map(|(a, b)| a - b),
        };
        let delta = match change {
            Some(change) => {
                let better = (change < 0.0) == lower_is_better;
                let color: Hsla = if change.abs() < 0.5 {
                    colors.muted_foreground
                } else if better {
                    colors.success
                } else {
                    colors.danger
                };
                let arrow = if change >= 0.0 {
                    "\u{2191}"
                } else {
                    "\u{2193}"
                };
                let label = match comparison {
                    Comparison::Relative(..) => t!(
                        "usage.change",
                        arrow = arrow,
                        percent = format!("{:.0}", change.abs())
                    ),
                    Comparison::Rate(..) => t!(
                        "usage.change_points",
                        arrow = arrow,
                        points = format!("{:.1}", change.abs())
                    ),
                };
                div().text_xs().text_color(color).child(label)
            }
            None => div()
                .text_xs()
                .text_color(colors.muted_foreground)
                .child(t!("usage.no_previous")),
        };
        v_flex()
            .flex_1()
            .min_w_32()
            .gap_2()
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .shadow_xs()
            .child({
                let header = h_flex()
                    .id(SharedString::from(format!("usage-card-{title}")))
                    .gap_2()
                    .text_xs()
                    .font_medium()
                    .text_color(colors.muted_foreground)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size_6()
                            .rounded_md()
                            .bg(colors.muted)
                            .child(Icon::new(icon).xsmall().text_color(colors.muted_foreground)),
                    )
                    .child(title);
                match comparison {
                    Comparison::Rate(sample, _) => {
                        let detail = sample.detail();
                        header.tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(detail.clone())
                                .build(window, cx)
                        })
                    }
                    Comparison::Relative(..) => header,
                }
            })
            .child(div().text_2xl().font_semibold().child(value))
            .child(delta)
    }
}

const NO_VALUE: &str = "\u{2014}";

fn traffic_x_label(bucket_start_ms: i64, window: &str) -> SharedString {
    let Some(utc) = chrono::DateTime::from_timestamp_millis(bucket_start_ms) else {
        return SharedString::default();
    };
    let local = utc.with_timezone(&chrono::Local);
    let formatted = match window {
        "10m" | "1h" => local.format("%H:%M").to_string(),
        "24h" => local.format("%H:00").to_string(),
        _ => local.format("%m-%d").to_string(),
    };
    formatted.into()
}

fn weekday_initial(weekday: chrono::Weekday) -> &'static str {
    match weekday {
        chrono::Weekday::Mon => "M",
        chrono::Weekday::Tue => "T",
        chrono::Weekday::Wed => "W",
        chrono::Weekday::Thu => "T",
        chrono::Weekday::Fri => "F",
        chrono::Weekday::Sat => "S",
        chrono::Weekday::Sun => "S",
    }
}

impl UsagePage {
    fn render_chart_card(
        &self,
        days: i64,
        daily_bars: Vec<DayBar>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors;
        let window_key = range_series_window(RANGES[self.range]);
        let open = self.traffic_open;
        let mode = self.chart_mode;

        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .id("usage-traffic-toggle")
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.traffic_open = !page.traffic_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(colors.muted_foreground),
                    )
                    .child(
                        Icon::new(if mode == UsageChartMode::Traffic {
                            IconName::Activity
                        } else {
                            IconName::ChartColumn
                        })
                        .small()
                        .text_color(colors.foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(colors.foreground)
                            .child(if mode == UsageChartMode::Traffic {
                                tr!("usage.traffic.title")
                            } else {
                                tr!("usage.daily_tokens")
                            }),
                    ),
            )
            .child(
                Segmented::new("usage-chart-mode")
                    .items([tr!("usage.traffic.title"), tr!("usage.traffic.tokens_tab")])
                    .selected(usize::from(mode == UsageChartMode::Tokens))
                    .on_change(cx.listener(|page, index: &usize, _, cx| {
                        let next = if *index == 1 {
                            UsageChartMode::Tokens
                        } else {
                            UsageChartMode::Traffic
                        };
                        if page.chart_mode != next {
                            page.chart_mode = next;
                            cx.notify();
                        }
                    })),
            );

        let card = v_flex()
            .gap_3()
            .p_5()
            .rounded_xl()
            .border_1()
            .border_color(colors.border)
            .bg(colors.group_box)
            .shadow_xs()
            .child(header);
        if !open {
            return card.into_any_element();
        }
        let legend_item = |color: Hsla, label: SharedString| {
            h_flex()
                .items_center()
                .gap_1p5()
                .child(div().w(px(12.0)).h(px(2.5)).rounded_full().bg(color))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(label),
                )
        };

        let chart_body: AnyElement = match mode {
            UsageChartMode::Traffic => match &self.traffic_buckets {
                Some(buckets) if !buckets.is_empty() => {
                    let points: Vec<TrafficPoint> = buckets
                        .iter()
                        .map(|bucket| TrafficPoint {
                            label: traffic_x_label(bucket.bucket_start_ms, window_key),
                            requests: bucket.requests as f64,
                            cached: bucket.cached_requests as f64,
                            errors: bucket.errors as f64,
                        })
                        .collect();
                    let chart = AreaChart::new(points)
                        .id("usage-traffic-chart")
                        .x(|point: &TrafficPoint| point.label.clone())
                        .y(|point: &TrafficPoint| point.requests)
                        .stroke(colors.chart_1)
                        .fill(colors.chart_1.opacity(0.08))
                        .natural()
                        .name(tr!("usage.traffic.requests"))
                        .y(|point: &TrafficPoint| point.cached)
                        .stroke(colors.success)
                        .fill(colors.success.opacity(0.06))
                        .natural()
                        .name(tr!("usage.traffic.cached"))
                        .y(|point: &TrafficPoint| point.errors)
                        .stroke(colors.danger)
                        .fill(colors.danger.opacity(0.06))
                        .natural()
                        .name(tr!("usage.traffic.errors"))
                        .y_axis(!self.trends_only)
                        .interactive(!self.trends_only)
                        .y_tick_count(4)
                        .x_tick_count(6)
                        .grid_dashed(true)
                        .appear_key(window_key)
                        .y_tick_format(compact_number)
                        .tooltip_value(|_, _, value| SharedString::from(compact_number(value)));
                    div().h(px(210.0)).w_full().child(chart).into_any_element()
                }
                _ => {
                    let message = match &self.traffic_error {
                        Some(error) => error.clone(),
                        None if self.traffic_loading => tr!("usage.loading"),
                        None => tr!("usage.traffic.empty"),
                    };
                    h_flex()
                        .h(px(120.0))
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(message)
                        .into_any_element()
                }
            },
            UsageChartMode::Tokens => {
                let bars: Vec<DayBar> = if days == 1 {
                    self.traffic_buckets
                        .as_ref()
                        .map(|buckets| {
                            buckets
                                .iter()
                                .map(|bucket| DayBar {
                                    label: traffic_x_label(bucket.bucket_start_ms, window_key),
                                    tokens: (bucket.input_tokens
                                        + bucket.cache_read_tokens
                                        + bucket.cache_creation_tokens
                                        + bucket.output_tokens)
                                        as f64,
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    daily_bars
                };
                if bars.is_empty() {
                    let message = match &self.traffic_error {
                        Some(error) => error.clone(),
                        None if self.traffic_loading => tr!("usage.loading"),
                        None => tr!("usage.empty"),
                    };
                    h_flex()
                        .h(px(120.0))
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(colors.muted_foreground)
                        .child(message)
                        .into_any_element()
                } else {
                    let primary = colors.chart_1;
                    let tick_count = if days == 1 {
                        6
                    } else if days > 30 {
                        8
                    } else {
                        days as usize
                    };
                    let chart = BarChart::new(bars)
                        .id("usage-daily")
                        .band(|bar: &DayBar| bar.label.clone())
                        .value(|bar: &DayBar| bar.tokens)
                        .fill_gradient(move |_, _, _| {
                            [
                                gpui_kit::linear_color_stop(primary.opacity(0.35), 0.0),
                                gpui_kit::linear_color_stop(primary, 1.0),
                            ]
                        })
                        .corner_radii(px(5.0))
                        .padding_inner(0.5)
                        .max_band_width(px(36.0))
                        .min_length(2.0)
                        .grid_dashed(true)
                        .value_tick_count(4)
                        .appear_key(window_key)
                        .value_axis(!self.trends_only)
                        .interactive(!self.trends_only)
                        .value_tick_format(compact_number)
                        .tooltip_value(|_, value| SharedString::from(compact_number(value)))
                        .band_tick_count(tick_count);
                    div().h(px(210.0)).w_full().child(chart).into_any_element()
                }
            }
        };

        card.when(mode == UsageChartMode::Traffic, |card| {
            card.child(
                h_flex()
                    .items_center()
                    .gap_4()
                    .child(legend_item(colors.chart_1, tr!("usage.traffic.requests")))
                    .child(legend_item(colors.success, tr!("usage.traffic.cached")))
                    .child(legend_item(colors.danger, tr!("usage.traffic.errors"))),
            )
        })
        .child(chart_body)
        .into_any_element()
    }

    fn build_provider_spend_and_mini<'a>(
        &'a self,
        rows: &'a [DailyUsage],
    ) -> (
        HashMap<&'a str, ProviderSpendSummary>,
        HashMap<&'a str, ProviderMiniSeries>,
    ) {
        let mut spend: HashMap<&str, ProviderSpendSummary> = HashMap::new();
        let mut mini: HashMap<&str, ProviderMiniSeries> = HashMap::new();

        // 24h spend & last-5-hours mini bars from hourly buckets.
        let now_ms = chrono::Utc::now().timestamp_millis();
        let hour_ms: i64 = 3_600_000;
        let current_hour_ms = now_ms - now_ms.rem_euclid(hour_ms);
        let start_5h_ms = current_hour_ms - 4 * hour_ms;
        let mut hourly_map: HashMap<&str, BTreeMap<i64, u64>> = HashMap::new();
        for bucket in &self.hourly_by_provider {
            let Some(provider_id) = bucket.provider_id.as_deref() else {
                continue;
            };
            let entry = spend.entry(provider_id).or_default();
            entry.cost_24h += bucket.estimated_cost_usd;
            entry.unpriced_24h += bucket.unpriced_request_count;
            entry.requests_24h += bucket.requests;
            if bucket.bucket_start_ms >= start_5h_ms && bucket.bucket_start_ms <= current_hour_ms {
                let slot = bucket.bucket_start_ms - bucket.bucket_start_ms.rem_euclid(hour_ms);
                *hourly_map
                    .entry(provider_id)
                    .or_default()
                    .entry(slot)
                    .or_default() += bucket.requests;
            }
        }
        for (provider_id, slots) in hourly_map {
            let bars: Vec<MiniActivityBar> = (0..5)
                .map(|offset| {
                    let slot_ms = start_5h_ms + offset * hour_ms;
                    let label = chrono::DateTime::from_timestamp_millis(slot_ms)
                        .map(|utc| format!("{:02}", utc.with_timezone(&chrono::Local).hour()))
                        .unwrap_or_default();
                    MiniActivityBar {
                        label: label.into(),
                        value: *slots.get(&slot_ms).unwrap_or(&0) as f64,
                        current: slot_ms == current_hour_ms,
                    }
                })
                .collect();
            mini.entry(provider_id).or_default().hourly_5h = bars;
        }

        // 7d / 30d spend & last-7-days mini bars from daily rows.
        let today_day = today();
        let start_7d = today_day - 6;
        let start_30d = today_day - 29;
        let mut daily_map: HashMap<&str, BTreeMap<i64, u64>> = HashMap::new();
        for row in rows {
            if row.day < start_30d {
                continue;
            }
            let entry = spend.entry(&row.provider_id).or_default();
            entry.unpriced_30d += row.unpriced_request_count;
            let cost = row.estimated_cost_usd.unwrap_or_default();
            entry.cost_30d += cost;
            entry.requests_30d += row.request_count;
            if row.day >= start_7d {
                entry.cost_7d += cost;
                entry.unpriced_7d += row.unpriced_request_count;
                entry.requests_7d += row.request_count;
                *daily_map
                    .entry(&row.provider_id)
                    .or_default()
                    .entry(row.day)
                    .or_default() += row.request_count;
            }
        }
        for (provider_id, days_map) in daily_map {
            let bars: Vec<MiniActivityBar> = (start_7d..=today_day)
                .map(|day| {
                    let label = chrono::DateTime::from_timestamp(day * SECONDS_PER_DAY, 0)
                        .map(|utc| weekday_initial(utc.with_timezone(&chrono::Local).weekday()))
                        .unwrap_or("");
                    MiniActivityBar {
                        label: label.into(),
                        value: *days_map.get(&day).unwrap_or(&0) as f64,
                        current: day == today_day,
                    }
                })
                .collect();
            mini.entry(provider_id).or_default().daily_7d = bars;
        }

        (spend, mini)
    }

    fn render_usage_limits(&self, rows: &[DailyUsage], cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let open = self.limits_open;
        let show_all = self.show_all_providers;
        let store = Store::global(cx);
        let store_ref = store.read(cx);
        let any_quota_loading = store_ref.quotas.values().any(|slot| slot.loading);

        let filter_tooltip = if show_all {
            tr!("usage.limits.filter_active")
        } else {
            tr!("usage.limits.filter_all")
        };

        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .id("usage-limits-toggle")
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.limits_open = !page.limits_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(colors.muted_foreground),
                    )
                    .child(
                        Icon::new(IconName::Gauge)
                            .small()
                            .text_color(colors.foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(colors.foreground)
                            .child(t!("usage.limits.title")),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("usage-limits-filter-wrap")
                            .tooltip(move |window, cx| {
                                Tooltip::new(filter_tooltip.clone()).build(window, cx)
                            })
                            .child(
                                Button::new("usage-limits-filter")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Settings2)
                                    .on_click(cx.listener(|page, _, _, cx| {
                                        page.show_all_providers = !page.show_all_providers;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        Button::new("usage-limits-refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .loading(any_quota_loading || self.hourly_loading)
                            .on_click(cx.listener(|page, _, _, cx| {
                                page.last_quota_refresh = Some(Instant::now());
                                page.refresh_all_quotas(true, cx);
                                page.reload_hourly_by_provider(cx);
                            })),
                    ),
            );

        v_flex()
            .gap_3()
            .child(header)
            .when_some(self.hourly_error.clone(), |section, error| {
                section.child(
                    div()
                        .text_xs()
                        .text_color(colors.danger)
                        .child(format!("{}: {error}", t!("usage.load_failed"))),
                )
            })
            .when(open, |section| {
                let store_ref = store.read(cx);
                let providers = store_ref
                    .providers
                    .value
                    .as_ref()
                    .map(|list| list.providers.as_slice())
                    .unwrap_or_default();
                let (spend_map, mini_map) = self.build_provider_spend_and_mini(rows);
                let mut quota_cards = Vec::new();
                for provider in providers.iter().filter(|provider| {
                    provider.enabled && self.remote.as_ref().is_none_or(|id| id == &provider.id)
                }) {
                    let slot = store_ref.quotas.get(&provider.id);
                    let entries = slot.and_then(|slot| slot.value.as_deref()).unwrap_or(&[]);
                    let loading = slot.is_some_and(|slot| slot.loading);
                    if entries
                        .first()
                        .is_some_and(|entry| entry.remote_window_label.is_some())
                    {
                        // Keep one query and one stored credential per gateway.
                        // Totals and quota windows use the same qualified owner.
                        for group in entries.chunk_by(|a, b| a.provider_id == b.provider_id) {
                            let Some(owner) = group.first() else { continue };
                            let Some(id) = owner.provider_id.as_deref() else {
                                continue;
                            };
                            let mut source = provider.clone();
                            source.id = id.to_owned();
                            if let Some(name) = &owner.provider_display_name {
                                source.display_name.clone_from(name);
                            }
                            let mut view = crate::store::Snapshot::default();
                            view.loading = loading;
                            view.error = slot.and_then(|s| s.error.clone());
                            view.value = Some(
                                group
                                    .iter()
                                    .cloned()
                                    .map(|mut row| {
                                        if let Some(label) = row.remote_window_label.take() {
                                            row.label = label;
                                        }
                                        row
                                    })
                                    .collect::<Vec<_>>(),
                            );
                            quota_cards.push(render_quota_card(
                                &source,
                                Some(&view),
                                QuotaCardDensity::Full,
                                mini_map.get(id),
                                spend_map.get(id),
                                cx,
                            ));
                        }
                        continue;
                    }
                    // The CLI addresses the primary account as `official` for quota
                    // commands, but its usage ledger records the serving instance ID.
                    let usage_id = provider.instance_id.as_deref().unwrap_or(&provider.id);
                    let spend = spend_map.get(usage_id);
                    let has_spend = spend.is_some_and(|summary| {
                        summary.cost_24h > 0.0 || summary.cost_30d > 0.0 || summary.requests_30d > 0
                    });
                    if !show_all && entries.is_empty() && !has_spend && !loading {
                        continue;
                    }
                    quota_cards.push(render_quota_card(
                        provider,
                        slot,
                        QuotaCardDensity::Full,
                        mini_map.get(usage_id),
                        spend,
                        cx,
                    ));
                }
                if quota_cards.is_empty() {
                    section.child(
                        div()
                            .p_5()
                            .rounded_xl()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.group_box)
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .child(t!("usage.limits.empty")),
                    )
                } else {
                    section.child(div().grid().grid_cols(2).gap_4().children(quota_cards))
                }
            })
            .into_any_element()
    }

    fn render_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let Some(rows) = self.rows.as_deref() else {
            return match self.error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("usage.load_failed"),
                    Some(error),
                    None,
                    cx,
                )
                .into_any_element(),
                None => placeholder(IconName::LoaderCircle, t!("usage.loading"), None, None, cx)
                    .into_any_element(),
            };
        };
        let days = RANGES[self.range] as i64;
        let today = today();
        let start = today - days + 1;
        let previous_start = start - days;
        let mut current = Totals::default();
        let mut previous = Totals::default();
        // One-day token bars use hourly buckets, not the daily ledger.
        let daily_tokens =
            self.traffic_open && self.chart_mode == UsageChartMode::Tokens && days > 1;
        let mut per_day = if daily_tokens {
            vec![0.0; days as usize]
        } else {
            Vec::new()
        };
        let mut per_model: BTreeMap<(&str, &str), (Totals, Option<f64>)> = BTreeMap::new();
        for row in rows {
            if row.day < start {
                if row.day >= previous_start {
                    previous.add(row);
                }
                continue;
            }
            current.add(row);
            if let Some(tokens) = per_day.get_mut((row.day - start) as usize) {
                *tokens += (row.input_tokens
                    + row.cache_read_tokens
                    + row.cache_creation_tokens
                    + row.output_tokens) as f64;
            }
            let entry = per_model
                .entry((&row.model_id, &row.provider_id))
                .or_default();
            entry.0.add(row);
            if row.output_tps.is_some() {
                entry.1 = row.output_tps;
            }
        }
        let bars: Vec<DayBar> = per_day
            .into_iter()
            .enumerate()
            .map(|(offset, tokens)| DayBar {
                label: day_label(start + offset as i64),
                tokens,
            })
            .collect();
        // Keep totals, provider names, quotas and per-model spend out of shared views.
        if self.trends_only {
            return div()
                .mx_auto()
                .w_full()
                .max_w(gpui_kit::rems(64.0))
                .px_6()
                .pt_4()
                .child(self.render_chart_card(days, bars, cx))
                .into_any_element();
        }
        let mut models: Vec<_> = per_model.into_iter().collect();
        models.sort_by_key(|(_, (totals, _))| std::cmp::Reverse(totals.requests));
        let head = |label: SharedString| {
            div()
                .w_24()
                .text_right()
                .text_xs()
                .font_medium()
                .text_color(colors.table_head_foreground)
                .child(label)
        };
        let rows_view =
            models
                .iter()
                .enumerate()
                .map(|(index, ((model, provider), (totals, tps)))| {
                    let cell = |text: String| div().w_24().text_right().text_sm().child(text);
                    h_flex()
                        .id(ElementId::Name(format!("usage-model-{index}").into()))
                        .px_5()
                        .h_11()
                        .when(index > 0, |row| {
                            row.border_t_1().border_color(colors.border)
                        })
                        .hover(|style| style.bg(colors.table_hover))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().truncate().child((*model).to_owned()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child((*provider).to_owned()),
                                ),
                        )
                        .child(cell(totals.requests.to_string()))
                        .child(cell(compact_number((totals.input + totals.output) as f64)))
                        .child(cell(
                            totals
                                .latency()
                                .map(super::models::format_latency)
                                .unwrap_or_default(),
                        ))
                        .child(cell(
                            tps.map(|tps| format!("{tps:.1}/s")).unwrap_or_default(),
                        ))
                        .child(cell(totals.cost_label()))
                });
        let table = v_flex()
            .child(
                h_flex()
                    .px_5()
                    .h_9()
                    .bg(colors.muted.opacity(0.5))
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_medium()
                            .text_color(colors.table_head_foreground)
                            .child(t!("usage.column.model")),
                    )
                    .child(head(tr!("usage.column.requests")))
                    .child(head(tr!("usage.column.tokens")))
                    .child(head(tr!("usage.column.ttft")))
                    .child(head(tr!("usage.column.speed")))
                    .child(head(tr!("usage.column.cost"))),
            )
            .children(rows_view);
        let cache_hit = current
            .cache
            .percent()
            .map_or_else(|| NO_VALUE.to_owned(), |hit| format!("{hit:.1}%"));
        let cards = h_flex()
            .gap_3()
            .flex_wrap()
            .child(Self::card(
                IconName::Activity,
                tr!("usage.requests"),
                current.requests.to_string(),
                Comparison::Relative(current.requests as f64, previous.requests as f64),
                false,
                cx,
            ))
            .child(Self::card(
                IconName::Coins,
                tr!("usage.tokens"),
                compact_number((current.input + current.output) as f64),
                Comparison::Relative(
                    (current.input + current.output) as f64,
                    (previous.input + previous.output) as f64,
                ),
                false,
                cx,
            ))
            .child(Self::card(
                IconName::DollarSign,
                tr!("usage.cost"),
                current.cost_label(),
                Comparison::Relative(
                    current.cost,
                    if previous.unpriced == 0 && current.unpriced == 0 {
                        previous.cost
                    } else {
                        0.0
                    },
                ),
                true,
                cx,
            ))
            .child(Self::card(
                IconName::Zap,
                tr!("usage.cache_hit"),
                cache_hit,
                Comparison::Rate(current.cache, previous.cache),
                false,
                cx,
            ));
        let chart_card = self.render_chart_card(days, bars, cx);
        let usage_limits = self.render_usage_limits(rows, cx);
        div()
            .id("usage-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(gpui_kit::rems(64.0))
                    .px_6()
                    .pt_4()
                    .pb_6()
                    .gap_4()
                    .child(cards)
                    .when(current.unpriced > 0, |body| {
                        body.child(
                            div()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(t!("usage.unpriced", count = current.unpriced)),
                        )
                    })
                    .child(chart_card)
                    .child(usage_limits)
                    .child(
                        v_flex()
                            .rounded_xl()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.group_box)
                            .shadow_xs()
                            .overflow_hidden()
                            .when(models.is_empty(), |list| {
                                list.child(
                                    div()
                                        .p_6()
                                        .text_sm()
                                        .text_color(colors.muted_foreground)
                                        .child(t!("usage.empty")),
                                )
                            })
                            .when(!models.is_empty(), |list| list.child(table)),
                    )
                    .when(current.errors > 0, |body| {
                        body.child(
                            div()
                                .text_xs()
                                .text_color(colors.warning)
                                .child(t!("usage.errors", count = current.errors)),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl UsagePage {
    fn render_turn_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let local_agents = local_usage_agents(cx);
        let supports_local = !local_agents.is_empty();
        let mut agents = self.known_agents.clone();
        agents.extend(local_agents.iter().map(|agent| agent.client.clone()));
        let options: Vec<_> = agents
            .into_iter()
            .map(|client| {
                let label = agent_label(&client);
                (client, label)
            })
            .collect();
        let follow = self.follow;
        h_flex()
            .gap_2()
            .flex_wrap()
            .flex_none()
            .child(
                div().flex_1().min_w_24().max_w_72().child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).small()),
                ),
            )
            .child(
                Segmented::new("turn-filter")
                    .items([
                        tr!("usage.turn.all"),
                        tr!("usage.turn.failed_only"),
                        tr!("usage.turn.unpriced"),
                    ])
                    .selected(self.turn_filter as usize)
                    .on_change(cx.listener(|page, index: &usize, _, cx| {
                        page.turn_filter = match *index {
                            1 => TurnFilter::Failed,
                            2 => TurnFilter::Unpriced,
                            _ => TurnFilter::All,
                        };
                        page.turn_list.reset(0);
                        cx.notify();
                    })),
            )
            .when(!options.is_empty(), |toolbar| {
                let page = cx.weak_entity();
                toolbar.child(choice_button(
                    "turn-agent",
                    self.agent_filter.clone(),
                    Some(tr!("usage.turn.all_agents")),
                    options,
                    move |agent, cx| {
                        let _ = page.update(cx, |page, cx| {
                            if page.agent_filter != agent {
                                page.agent_filter = agent;
                                page.change_turn_scope(cx);
                            }
                        });
                    },
                ))
            })
            .child(div().flex_1())
            .when(supports_local, |toolbar| {
                let page = cx.weak_entity();
                toolbar.child(
                    div()
                        .id("include-local-turns-wrap")
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tr!(
                                "usage.turn.local_detail"
                            ))
                            .build(window, cx)
                        })
                        .child(
                            Checkbox::new("include-local-turns")
                                .label(tr!("usage.turn.include_local"))
                                .checked(self.include_local)
                                .on_change(move |checked, _, cx| {
                                    let _ = page.update(cx, |page, cx| {
                                        page.include_local = *checked;
                                        page.change_turn_scope(cx);
                                    });
                                }),
                        ),
                )
            })
            .when(self.include_local, |toolbar| {
                toolbar.child(
                    Button::new("refresh-local-turns")
                        .ghost()
                        .small()
                        .icon(IconName::RefreshCw)
                        .tooltip(tr!("usage.turn.refresh"))
                        .loading(self.turns_loading)
                        .on_click(cx.listener(|page, _, _, cx| page.reload_turns(cx))),
                )
            })
            .when(!self.include_local, |toolbar| {
                toolbar.child(
                    Button::new("toggle-follow")
                        .ghost()
                        .small()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(status_dot(if follow {
                                    colors.success
                                } else {
                                    colors.muted_foreground
                                }))
                                .child(if follow {
                                    t!("usage.turn.following")
                                } else {
                                    t!("usage.turn.paused")
                                })
                                .child(
                                    Icon::new(if follow {
                                        IconName::Pause
                                    } else {
                                        IconName::Play
                                    })
                                    .size_3(),
                                ),
                        )
                        .tooltip(if follow {
                            t!("usage.turn.pause")
                        } else {
                            t!("usage.turn.resume")
                        })
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.follow = !page.follow;
                            if page.follow {
                                page.reload_turns(cx);
                            }
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

    fn render_turns(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors;
        let toolbar = self.render_turn_toolbar(cx);
        let Some(turns) = self.turns.as_deref() else {
            let message = match self.turns_error.clone() {
                Some(error) => placeholder(
                    IconName::TriangleAlert,
                    t!("usage.turn.load_failed"),
                    Some(error),
                    None,
                    cx,
                )
                .into_any_element(),
                None => placeholder(
                    IconName::LoaderCircle,
                    t!("usage.turn.loading"),
                    None,
                    None,
                    cx,
                )
                .into_any_element(),
            };
            return v_flex()
                .size_full()
                .px_6()
                .pt_3()
                .child(toolbar)
                .child(div().flex_1().min_h_0().child(message))
                .into_any_element();
        };
        let query = self.search.read(cx).value().trim().to_lowercase();
        let visible: Vec<usize> = turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| match self.turn_filter {
                TurnFilter::All => true,
                TurnFilter::Failed => turn.failed(),
                TurnFilter::Unpriced => turn.unpriced(),
            })
            .filter(|(_, turn)| {
                self.agent_filter.as_deref().is_none_or(|agent| {
                    turn.client
                        .as_deref()
                        .is_some_and(|client| client.eq_ignore_ascii_case(agent))
                })
            })
            .filter(|(_, turn)| turn.matches(&query))
            .map(|(index, _)| index)
            .collect();
        let head = |label: SharedString| {
            div()
                .text_xs()
                .font_medium()
                .text_color(colors.muted_foreground)
                .child(label)
        };
        let header = h_flex()
            .px_3()
            .h_9()
            .gap_2()
            .flex_none()
            .bg(colors.muted.opacity(0.65))
            .border_b_1()
            .border_color(colors.border)
            .child(div().w_4().flex_none())
            .child(
                head(tr!("usage.turn.column.time"))
                    .w(px(TURN_TIME_WIDTH))
                    .flex_none(),
            )
            .child(
                head(tr!("usage.turn.agent"))
                    .w(px(TURN_AGENT_WIDTH))
                    .flex_none(),
            )
            .child(head(tr!("usage.turn.column.session")).flex_1().min_w_0())
            .child(head(tr!("usage.turn.column.model")).flex_1().min_w_0())
            .child(
                head(tr!("usage.turn.column.tokens"))
                    .w(px(TURN_TOKEN_WIDTH))
                    .flex_none()
                    .text_right(),
            )
            .child(
                head(tr!("usage.turn.cache_hit"))
                    .w(px(TURN_CACHE_WIDTH))
                    .flex_none()
                    .text_right(),
            )
            .child(
                head(tr!("usage.turn.column.status"))
                    .w_12()
                    .flex_none()
                    .text_center(),
            );
        let visible_count = visible.len();
        let old_count = self.turn_list.item_count();
        if old_count != visible_count {
            // A follow refresh should not reset a scrolled list to the top.
            let retained = old_count.min(visible_count);
            self.turn_list
                .splice(retained..old_count, visible_count - retained);
        }
        let today = chrono::Local::now().date_naive();
        let cache_label = tr!("usage.turn.cache_hit");
        let agents = local_usage_agents(cx);
        if self.row_agents != agents || &self.row_theme != cx.theme().theme_name() {
            self.turn_rows.clear();
            self.row_agents = agents.to_vec();
            self.row_theme = cx.theme().theme_name().clone();
        }
        let rows = list(
            self.turn_list.clone(),
            cx.processor(move |page, index: usize, _, cx| {
                let turns = page.turns.as_deref().unwrap_or_default();
                let Some(&source) = visible.get(index) else {
                    return div().into_any_element();
                };
                let Some(turn) = turns.get(source) else {
                    return div().into_any_element();
                };
                let key = turn.key();
                let selected = page.selected_turn.as_deref() == Some(key.as_str());
                let fresh = page.fresh.contains(&key) && !cx.reduce_motion();
                // Source indices survive filtering and are scoped to one ledger snapshot.
                // Only the fixed-height summary is retained, never the expanded inspector.
                let cached = page.turn_rows.get(&source).filter(|row| {
                    let row = row.read(cx);
                    row.selected == selected && row.today == today && row.cache_label == cache_label
                });
                let row = match cached {
                    Some(row) => row.clone(),
                    None => {
                        let owner = cx.weak_entity();
                        let row = cx.new(|_| TurnRow {
                            owner,
                            source,
                            selected,
                            today,
                            cache_label: cache_label.clone(),
                        });
                        page.turn_rows.insert(source, row.clone());
                        row
                    }
                }
                .cached(gpui_kit::StyleRefinement::default().w_full().h_11());
                let row = if fresh {
                    div()
                        .w_full()
                        .child(row)
                        .with_animation(
                            ElementId::Name(format!("turn-enter-{key}").into()),
                            Animation::new(theme::ENTER_DURATION)
                                .with_easing(theme::curve(theme::ENTER_CURVE)),
                            |row, progress| {
                                row.opacity(progress)
                                    .relative()
                                    .top(px(-8.0 * (1.0 - progress)))
                            },
                        )
                        .into_any_element()
                } else {
                    row.into_any_element()
                };
                if selected {
                    v_flex()
                        .w_full()
                        .child(row)
                        .child(page.render_inspector(turn, turns, &cx.entity(), cx))
                        .into_any_element()
                } else {
                    row
                }
            }),
        );
        let list = v_flex()
            .flex_1()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .id("turn-rows")
                    .flex_1()
                    .min_h_0()
                    .when(visible_count == 0, |list| {
                        list.child(
                            div()
                                .p_6()
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(t!("usage.turn.empty")),
                        )
                    })
                    .when(visible_count != 0, |list| list.child(rows.size_full())),
            )
            .child(
                div()
                    .px_3()
                    .py_2()
                    .flex_none()
                    .border_t_1()
                    .border_color(colors.border)
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(if self.turn_filter == TurnFilter::Unpriced {
                        t!(
                            "usage.turn.unpriced_count",
                            visible = visible_count,
                            total = turns.len()
                        )
                    } else if visible_count == turns.len() {
                        t!("usage.turn.count", count = visible_count)
                    } else {
                        t!(
                            "usage.turn.result_count",
                            visible = visible_count,
                            total = turns.len()
                        )
                    }),
            );
        v_flex()
            .mx_auto()
            .w_full()
            .max_w(gpui_kit::rems(90.0))
            .h_full()
            .px_6()
            .pt_3()
            .pb_5()
            .gap_3()
            .child(toolbar)
            .when(!self.unreadable_agents.is_empty(), |view| {
                let agents = self
                    .unreadable_agents
                    .iter()
                    .map(|agent| agent_label(agent).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                view.child(
                    div()
                        .text_xs()
                        .text_color(colors.warning)
                        .child(tr!("usage.turn.local_unreadable", agents = agents)),
                )
            })
            .when_some(self.turns_error.clone(), |view, error| {
                view.child(
                    div()
                        .text_xs()
                        .text_color(colors.warning)
                        .truncate()
                        .child(error),
                )
            })
            .child(list.min_h_0())
            .into_any_element()
    }

    fn render_inspector(
        &self,
        turn: &Turn,
        turns: &[Turn],
        page: &Entity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors;
        let pair = |label: SharedString, value: String| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(colors.muted_foreground)
                        .child(label),
                )
                .child(div().text_sm().font_medium().truncate().child(value))
        };
        let optional = |value: Option<u64>| {
            value.map_or_else(|| NO_VALUE.to_owned(), crate::quota_card::format_count)
        };
        let (cost, cost_note) = turn.cost_detail();
        let reasoning = match turn.reasoning_tokens {
            None if turn.reasoning_chars > 0 => pair(
                tr!("usage.turn.reasoning_chars"),
                crate::quota_card::format_count(turn.reasoning_chars),
            ),
            tokens => pair(tr!("usage.turn.reasoning"), optional(tokens)),
        };
        let same_session =
            |other: &&Turn| other.session == turn.session && other.client == turn.client;
        let session_count = turns.iter().filter(same_session).count();
        let today = chrono::Local::now().date_naive();
        let current_key = turn.key();
        let timeline = turns
            .iter()
            .filter(same_session)
            .take(SESSION_TURNS)
            .filter(|other| other.key() != current_key)
            .enumerate()
            .map(|(index, other)| {
                let key = other.key();
                Button::new(("session-turn", index))
                    .small()
                    .ghost()
                    .label(other.time(today))
                    .tooltip(other.catalog_slug.clone())
                    .on_click({
                        let page = page.downgrade();
                        move |_, _, cx| {
                            let _ = page.update(cx, |page, cx| {
                                page.selected_turn = Some(key.clone());
                                page.turn_list
                                    .remeasure_items(0..page.turn_list.item_count());
                                cx.notify();
                            });
                        }
                    })
            });
        v_flex()
            .id("turn-inspector")
            .w_full()
            .pl_9()
            .pr_4()
            .py_3()
            .gap_3()
            .bg(colors.primary.opacity(0.035))
            .border_b_1()
            .border_color(colors.border)
            .child(div().text_xs().text_color(colors.muted_foreground).child(
                if turn.provider_id.contains('/') {
                    format!(
                        "{}  \u{2192}  {} / {}",
                        turn.catalog_slug, turn.provider_id, turn.upstream_model_id
                    )
                } else {
                    turn.catalog_slug.clone()
                },
            ))
            .child(
                h_flex()
                    .gap_3()
                    .child(pair(
                        tr!("usage.turn.ttft"),
                        turn.ttft_ms
                            .map_or_else(|| NO_VALUE.to_owned(), super::models::format_latency),
                    ))
                    .child(pair(
                        tr!("usage.turn.speed"),
                        turn.output_tps
                            .map_or_else(|| NO_VALUE.to_owned(), |tps| format!("{tps:.1}/s")),
                    ))
                    .child(reasoning)
                    .child(pair(tr!("usage.cost"), cost)),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(pair(tr!("usage.turn.input"), optional(turn.input_tokens)))
                    .child(pair(
                        tr!("usage.turn.cache"),
                        optional(turn.cache_read_tokens),
                    ))
                    .child(pair(
                        tr!("usage.turn.cache_write"),
                        optional(turn.cache_creation_tokens),
                    ))
                    .child(pair(tr!("usage.turn.output"), optional(turn.output_tokens))),
            )
            .when_some(
                turn.returned_model
                    .as_deref()
                    .filter(|model| turn.model_matches == Some(false) && !model.is_empty()),
                |panel, returned| {
                    panel.child(div().text_xs().text_color(colors.warning).child(t!(
                        "usage.turn.substitution",
                        requested = &turn.upstream_model_id,
                        returned = returned
                    )))
                },
            )
            .child(
                div()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(cost_note),
            )
            .when_some(turn.error.clone(), |panel, error| {
                panel.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(colors.warning.opacity(0.1))
                        .text_xs()
                        .text_color(colors.warning)
                        .child(error),
                )
            })
            .when(session_count > 1, |panel| {
                panel.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            div()
                                .pr_2()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(t!("usage.turn.session_requests", count = session_count)),
                        )
                        .children(timeline),
                )
            })
    }
}

struct TurnRow {
    owner: WeakEntity<UsagePage>,
    source: usize,
    selected: bool,
    today: chrono::NaiveDate,
    cache_label: SharedString,
}

impl Render for TurnRow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else {
            return div().into_any_element();
        };
        let Some(turn) = owner
            .read(cx)
            .turns
            .as_ref()
            .and_then(|turns| turns.get(self.source))
        else {
            return div().into_any_element();
        };
        let colors = cx.theme().colors;
        let selected = self.selected;
        let today = self.today;
        let cache_label = &self.cache_label;
        let key = turn.key();
        let status_color = if turn.failed() {
            colors.warning
        } else {
            colors.success
        };
        let row = h_flex()
            .id(ElementId::Name(format!("turn-{key}").into()))
            .w_full()
            .px_3()
            .h_11()
            .gap_2()
            .text_xs()
            .cursor_pointer()
            .border_b_1()
            .border_color(colors.border.opacity(0.5))
            .when(selected, |row| row.bg(colors.primary.opacity(0.08)))
            .when(!selected, |row| {
                row.hover(|style| style.bg(colors.list_hover))
            })
            .on_click({
                let owner = self.owner.clone();
                move |_, _, cx| {
                    let _ = owner.update(cx, |page, cx| {
                        page.selected_turn =
                            (page.selected_turn.as_ref() != Some(&key)).then(|| key.clone());
                        page.turn_list
                            .remeasure_items(0..page.turn_list.item_count());
                        cx.notify();
                    });
                }
            })
            .child(
                div().w_4().flex_none().child(
                    Icon::new(if selected {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_3()
                    .text_color(if selected {
                        colors.primary
                    } else {
                        colors.muted_foreground
                    }),
                ),
            )
            .child(
                div()
                    .w(px(TURN_TIME_WIDTH))
                    .flex_none()
                    .text_color(colors.muted_foreground)
                    .child(turn.time(today)),
            )
            .child(turn.render_agent(local_usage_agents(cx), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_medium()
                    .truncate()
                    .child(turn.title()),
            )
            .child(
                v_flex()
                    .id(("turn-model", self.source))
                    .flex_1()
                    .min_w_0()
                    .when(
                        turn.unpriced() && !turn.upstream_model_id.is_empty(),
                        |cell| {
                            let label = tr!(
                                "usage.turn.unpriced_model",
                                provider = turn.provider_id,
                                model = turn.upstream_model_id
                            );
                            cell.tooltip(move |window, cx| {
                                Tooltip::new(label.clone()).build(window, cx)
                            })
                        },
                    )
                    .child(div().truncate().child(if turn.catalog_slug.is_empty() {
                        NO_VALUE.to_owned()
                    } else {
                        turn.catalog_slug.clone()
                    }))
                    .child(
                        div()
                            .truncate()
                            .text_color(if turn.is_local() {
                                colors.primary
                            } else {
                                colors.muted_foreground
                            })
                            .child(if turn.is_local() {
                                tr!("usage.turn.local_session")
                            } else if turn.provider_id.contains('/') {
                                format!("{} / {}", turn.provider_id, turn.upstream_model_id).into()
                            } else {
                                turn.provider_id.clone().into()
                            }),
                    ),
            )
            .child(
                div()
                    .w(px(TURN_TOKEN_WIDTH))
                    .flex_none()
                    .text_right()
                    .child(turn.tokens().map_or_else(
                        || NO_VALUE.to_owned(),
                        |tokens| compact_number(tokens as f64),
                    )),
            )
            .child(
                h_flex()
                    .w(px(TURN_CACHE_WIDTH))
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .when_some(turn.cache_hit_percent, |cell, percent| {
                        // A historical percentage is static. Use the accessible
                        // base indicator without a transition per scrolled row.
                        cell.child(
                            Progress::new(("turn-cache", self.source))
                                .flex_1()
                                .ml_2()
                                .h(px(4.0))
                                .rounded_full()
                                .bg(colors.primary.opacity(0.2))
                                .value(percent as f32)
                                .accessibility_label(cache_label.clone())
                                .child(
                                    ProgressIndicator::new()
                                        .h_full()
                                        .w(gpui_kit::relative(
                                            (percent as f32 / 100.).clamp(0., 1.),
                                        ))
                                        .rounded_full()
                                        .bg(colors.primary),
                                ),
                        )
                    })
                    .child(
                        div()
                            .w_12()
                            .flex_none()
                            .text_right()
                            .text_color(if turn.cache_hit_percent.is_some() {
                                colors.foreground
                            } else {
                                colors.muted_foreground
                            })
                            .child(turn.cache_hit()),
                    ),
            )
            .child(
                h_flex().w_12().flex_none().justify_center().child(
                    Icon::new(if turn.failed() {
                        IconName::TriangleAlert
                    } else {
                        IconName::Check
                    })
                    .size_3p5()
                    .text_color(status_color),
                ),
            );
        row.into_any_element()
    }
}

impl Render for UsagePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.view;
        let mut limited = false;
        let gateways = Store::global(cx)
            .read(cx)
            .providers
            .value
            .iter()
            .flat_map(|list| &list.providers)
            .filter(|p| p.enabled && p.preset_id.as_deref() == Some("remote-mixin"))
            .map(|p| {
                let label = if p.remote_limited {
                    limited |= self.remote.as_ref() == Some(&p.id);
                    tr!("usage.grant", name = &p.display_name)
                } else {
                    tr!("usage.cloud", name = &p.display_name)
                };
                (p.id.clone(), label)
            })
            .collect::<Vec<_>>();
        let owner = cx.entity().downgrade();
        let body = match view {
            UsageView::Overview => self.render_overview(cx),
            UsageView::Turns => self.render_turns(cx),
        };
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(gpui_kit::rems(if view == UsageView::Turns {
                        90.0
                    } else {
                        64.0
                    }))
                    .px_6()
                    .pt_3()
                    .gap_3()
                    .child(page_header(
                        IconName::ChartColumn,
                        t!("console.page.usage"),
                        None,
                        div(),
                        cx,
                    ))
                    // Request records include private session and provider details.
                    // Require an explicit exit from the shared view before showing them.
                    .when_else(
                        self.trends_only,
                        |header| {
                            header.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().colors.muted_foreground)
                                    .child(t!("usage.trends_only")),
                            )
                        },
                        |header| {
                            header.child(
                                Segmented::new("usage-view")
                                    .items([tr!("usage.view_overview"), tr!("usage.view_turns")])
                                    .selected(usize::from(view == UsageView::Turns))
                                    .on_change(cx.listener(|page, index: &usize, _, cx| {
                                        let view = if *index == 1 {
                                            UsageView::Turns
                                        } else {
                                            UsageView::Overview
                                        };
                                        page.show(view, cx);
                                    })),
                            )
                        },
                    )
                    .child(div().flex_1())
                    .when(view == UsageView::Overview, |header| {
                        header
                            .child(
                                Button::new("usage-trends-only")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Shield)
                                    .toggled(self.trends_only)
                                    .tooltip(if self.trends_only {
                                        t!("usage.show_details")
                                    } else {
                                        t!("usage.trends_only")
                                    })
                                    .on_click(cx.listener(|page, _, _, cx| {
                                        page.trends_only = !page.trends_only;
                                        if page.trends_only {
                                            page.traffic_open = true;
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Segmented::new("usage-range")
                                    .items(RANGES.iter().map(|days| {
                                        if *days == 1 {
                                            tr!("usage.range_day")
                                        } else {
                                            tr!("usage.range", days = days)
                                        }
                                    }))
                                    .selected(self.range)
                                    .on_change(cx.listener(|page, index: &usize, _, cx| {
                                        if page.range != *index {
                                            page.range = *index;
                                            page.reload(cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("reload-usage")
                                    .ghost()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .loading(self.loading)
                                    .on_click(cx.listener(|page, _, _, cx| page.reload(cx))),
                            )
                    }),
            )
            .when(
                view == UsageView::Overview && !self.trends_only && !gateways.is_empty(),
                |page| {
                    page.child(
                        h_flex()
                            .mx_auto()
                            .w_full()
                            .max_w(gpui_kit::rems(64.0))
                            .px_6()
                            .pt_3()
                            .gap_3()
                            .child(choice_button(
                                "usage-source",
                                self.remote.clone(),
                                Some(tr!("usage.this_computer")),
                                gateways,
                                move |remote, cx| {
                                    let _ = owner.update(cx, |page, cx| {
                                        if page.remote == remote {
                                            return;
                                        }
                                        page.remote = remote;
                                        page.rows = None;
                                        page.error = None;
                                        page.reload(cx);
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(cx.theme().colors.muted_foreground)
                                    .child(if limited {
                                        tr!("usage.grant_detail")
                                    } else if self.remote.is_some() {
                                        tr!("usage.cloud_detail")
                                    } else {
                                        tr!("usage.local_detail")
                                    }),
                            ),
                    )
                },
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}
