//! HTTP surface of the web control panel.
//!
//! Contract (all `/api/*` routes require `Authorization: Bearer <token>`):
//! - `GET /api/snapshot?usage=1d|7d|30d|all` -> `{status, provider_catalog, providers,
//!   codex_install_mode, fusion_profile, gateway_bind, gateway_auth_configured,
//!   benchmark, usage, models, panel, refreshed_at_ms}`; mirrors `info`,
//!   `providers list`, `benchmark status`,
//!   `usage` and `fusion models` JSON.
//! - `GET /api/usage?days=1|7|30` -> `{daily, turns}` from
//!   `usage --daily --json` and `usage --turns --json` (newest 500 turns).
//!   `daily` covers twice the range so the page can compare against the
//!   previous period of equal length. Optional `since_ms`/`until_ms` (both
//!   or neither) narrow `turns` to one chart bucket.
//!   With `remote=<id>` this returns `remote`, `daily` and, for one day,
//!   `hourly` counters by provider. Turn queries stay on the local gateway.
//! - `GET /api/routes` -> `{routes, models}` from `route list --json` and
//!   `route models --json`.
//! - `GET /api/quota?provider=<id>` -> `quota --json` with an optional provider filter; `GET /api/doctor` ->
//!   `doctor --quick --json`; `GET /api/logs?lines=N` -> `{text}`.
//! - `GET /api/agents` -> `agent list --json` plus `template_icons`;
//!   `GET /api/agents/versions` -> `agent versions --json` (network).
//! - `GET /api/native-plugins` -> installed plugins and local health;
//!   `/api/native-plugins/market` -> marketplace metadata and update status.
//! - `GET /api/native-plugins/{id}/page` -> `plugin page <id> --json` (page
//!   document: html/styles/scripts source, options, revision, permissions);
//!   `GET /api/native-plugins/{id}/page-read?name=usage:summary&period=...&revision=...`
//!   -> `plugin page-read`; `GET` and `POST /api/native-plugins/{id}/page/options`
//!   -> `plugin page-options`; `GET /api/native-plugins/{id}/page/asset`
//!   -> `plugin page-asset`. The panel serves the
//!   sandboxed page shell at `/plugin-page.html`, which embeds its static SDK
//!   and style under content-hash CSP; the shell is loaded in an opaque-origin
//!   iframe (`sandbox="allow-scripts"`) and receives page data only over a
//!   MessagePort, never the panel token.
//! - `GET /api/context` -> `{settings, database_path, totals, sessions}` from
//!   `context stats --json` and `context config get --json`; with `?session=key`,
//!   returns `context export --compact --session=key` metadata on demand.
//! - `GET /api/ech` -> `ech status --json`.
//! - `GET /api/config/export` downloads a Base64 backup (not encrypted);
//!   `POST /api/config/import` takes the backup bytes, imports them and
//!   restarts the gateway.
//! - `POST /api/actions` with `{action, params?}` (see `actions.rs`) ->
//!   `{ok: true, stdout, json}`. One action runs at a time; a concurrent
//!   request gets HTTP 409 with code `busy`.
//! - Errors: `{error: {code, reason, message, diagnostic, stage, committed}}` copied from the
//!   CLI `--json-errors` envelope; `committed: true` means the change was
//!   saved but a later step failed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::actions::{PanelAction, native_plugin_source};
use super::agent_icons::{AGENT_ICONS, PROVIDER_ICONS, TEMPLATE_AGENT_ICONS};
use super::cli::{ChildSecret, CliFailure, run_cli, run_cli_stream, run_json};
use super::favicon::load_provider_favicon;

const MAX_BODY_BYTES: usize = 64 * 1024;
/// Backups carry every provider's cached model catalog.
const MAX_BACKUP_BYTES: usize = 16 * 1024 * 1024;
const BACKUP_FILE_NAME: &str = "codex-mixin-config.backup";
const MAX_LOG_LINES: u32 = 2_000;
const DEFAULT_LOG_LINES: u32 = 200;
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
     img-src 'self' data: blob:; connect-src 'self'; font-src 'self'; object-src 'none'; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const INDEX_HTML: &str = include_str!("assets/index.html");
const APP_CSS: &str = include_str!("assets/app.css");
const APP_JS: &str = include_str!("assets/app.js");
const PLUGIN_PAGE_SHELL: &str = include_str!("assets/plugin_page.html");
const PLUGIN_PAGE_STYLE: &str = include_str!("assets/plugin_page.css");
const PLUGIN_PAGE_SDK: &str = include_str!("assets/plugin_page_sdk.js");
/// Strict policy for the sandboxed plugin page shell: only the hashed static
/// bootstrap/style and in-memory blob: assets may load, and no nested frames
/// are allowed. CSP cannot prevent an iframe from navigating itself; the
/// parent panel revokes the page channel when a second document load appears.
const PLUGIN_PAGE_CSP_TEMPLATE: &str = "default-src 'none'; script-src 'sha256-{script_hash}' blob:; \
     style-src 'sha256-{style_hash}' blob:; img-src data: blob:; font-src data: blob:; \
     media-src data: blob:; connect-src 'none'; frame-src 'none'; worker-src 'none'; \
     object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";
const PLUGIN_PAGE_FALLBACK_CSP: &str = "default-src 'none'; frame-ancestors 'self'";
const I18N_JS: &str = concat!(
    "\"use strict\";\nconst PLUGIN_TEXT_ZH = ",
    include_str!("assets/plugin_text_zh.json"),
    ";\nconst ERROR_TEXT = ",
    include_str!("../shared/locales/errors.json"),
    ";\nconst PLUGIN_GRANTS = ",
    include_str!("assets/plugin_grants.json"),
    ";\n",
    include_str!("assets/i18n.js"),
);
const LOGO_PNG: &[u8] = include_bytes!("assets/logo.png");
const MONO_FONT: &[u8] = include_bytes!("assets/fonts/GitLabMono.woff2");
/// Immutable binary assets (logo, font, agent icons) may be cached.
const STATIC_CACHE: &str = "public, max-age=86400";

pub(super) struct PanelState {
    pub(super) token: String,
    pub(super) start_page: &'static str,
    pub(super) installed_cli_path: Option<String>,
    /// Serializes CLI mutations; config commits must not interleave.
    pub(super) action_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) cancel_action: tokio::sync::watch::Sender<u64>,
}

type Shared = Arc<PanelState>;

struct ApiError {
    status: StatusCode,
    failure: CliFailure,
}

impl ApiError {
    fn invalid(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            failure: CliFailure::panel("invalid_arguments", message, Value::Bool(false)),
        }
    }
}

impl From<CliFailure> for ApiError {
    fn from(failure: CliFailure) -> Self {
        let status = match failure.code.as_str() {
            "invalid_arguments" => StatusCode::BAD_REQUEST,
            "stale_revision" => StatusCode::CONFLICT,
            "options_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            "capability_denied" => StatusCode::FORBIDDEN,
            "timeout" => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::BAD_GATEWAY,
        };
        Self { status, failure }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.failure.to_json())).into_response()
    }
}

pub(super) fn router(state: Shared) -> Router {
    let api = Router::new()
        .route("/api/snapshot", get(snapshot))
        .route("/api/usage", get(usage_details))
        .route("/api/routes", get(routes))
        .route("/api/keys", get(keys))
        .route("/api/quota", get(quota))
        .route("/api/doctor", get(doctor))
        .route("/api/logs", get(logs))
        .route("/api/agents", get(agents))
        .route("/api/agents/versions", get(agent_versions))
        .route("/api/native-plugins", get(native_plugins_status))
        .route("/api/native-plugins/market", get(native_plugins_market))
        .route("/api/native-plugins/plan", post(native_plugin_plan))
        .route("/api/native-plugins/{id}/view", get(native_plugin_view))
        .route("/api/native-plugins/{id}/config", get(native_plugin_config))
        .route(
            "/api/native-plugins/{id}/accounts",
            get(native_plugin_accounts),
        )
        .route(
            "/api/native-plugins/{id}/account-actions",
            get(native_plugin_account_actions),
        )
        .route(
            "/api/native-plugins/{id}/vendor-cli",
            get(native_plugin_vendor_cli),
        )
        .route(
            "/api/native-plugins/{id}/checkins",
            get(native_plugin_checkins),
        )
        .route("/api/native-plugins/{id}/page", get(native_plugin_page))
        .route("/api/plugin-pages", get(native_plugin_page_list))
        .route(
            "/api/native-plugins/{id}/page/panel",
            get(native_plugin_page_panel),
        )
        .route(
            "/api/native-plugins/{id}/page/service",
            post(native_plugin_page_service),
        )
        .route(
            "/api/native-plugins/{id}/page/asset",
            get(native_plugin_page_asset),
        )
        .route(
            "/api/native-plugins/{id}/page-read",
            get(native_plugin_page_read),
        )
        .route(
            "/api/native-plugins/{id}/page/options",
            get(native_plugin_page_options_read).post(native_plugin_page_options),
        )
        .route("/api/context", get(context_stats))
        .route("/api/ech", get(ech_status))
        .route("/api/config/export", get(export_config))
        .route(
            "/api/config/import",
            post(import_config).layer(DefaultBodyLimit::max(MAX_BACKUP_BYTES)),
        )
        .route("/api/actions", post(action))
        .route("/api/actions/stream", post(action_stream))
        .route("/api/actions/cancel", post(cancel_action))
        .route("/api/provider-favicons/{id}", get(provider_favicon))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new()
        .route(
            "/",
            get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }),
        )
        .route(
            "/app.css",
            get(|| async { asset("text/css; charset=utf-8", APP_CSS) }),
        )
        .route(
            "/i18n.js",
            get(|| async { asset("text/javascript; charset=utf-8", I18N_JS) }),
        )
        .route(
            "/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }),
        )
        .route("/plugin-page.html", get(plugin_page_shell))
        .route(
            "/plugin-page-sdk.js",
            get(|| async { asset("text/javascript; charset=utf-8", PLUGIN_PAGE_SDK) }),
        )
        .route("/logo.png", get(|| async { binary("image/png", LOGO_PNG) }))
        .route(
            "/fonts/GitLabMono.woff2",
            get(|| async { binary("font/woff2", MONO_FONT) }),
        )
        .route("/agent-icons/{id}", get(agent_icon))
        .route("/provider-icons/{id}", get(provider_icon))
        .merge(api)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

fn binary(content_type: &'static str, body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, STATIC_CACHE),
        ],
        body,
    )
        .into_response()
}

async fn agent_icon(Path(id): Path<String>) -> Response {
    match AGENT_ICONS.iter().find(|(icon_id, _, _)| *icon_id == id) {
        Some((_, content_type, body)) => binary(content_type, body),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn provider_icon(Path(id): Path<String>) -> Response {
    if id == "mixin" {
        return binary("image/png", LOGO_PNG);
    }
    match PROVIDER_ICONS.iter().find(|(icon_id, _)| *icon_id == id) {
        Some((_, body)) => binary("image/svg+xml", body),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct FaviconQuery {
    v: Option<String>,
}

async fn provider_favicon(Path(id): Path<String>, Query(query): Query<FaviconQuery>) -> Response {
    match load_provider_favicon(&id, query.v.as_deref()).await {
        Some(body) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "private, no-store"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; sandbox",
                ),
            ],
            body,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(CONTENT_SECURITY_POLICY));
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    // The plugin page shell is framed by the panel itself (still sandboxed
    // without allow-same-origin); every other response stays DENY.
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

fn plugin_page_csp_hash(source: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(digest(&SHA256, source.as_bytes()).as_ref())
}

async fn plugin_page_shell() -> Response {
    let csp = PLUGIN_PAGE_CSP_TEMPLATE
        .replace("{script_hash}", &plugin_page_csp_hash(PLUGIN_PAGE_SDK))
        .replace("{style_hash}", &plugin_page_csp_hash(PLUGIN_PAGE_STYLE));
    let body = PLUGIN_PAGE_SHELL
        .replace("__PLUGIN_PAGE_STYLE__", PLUGIN_PAGE_STYLE)
        .replace("__PLUGIN_PAGE_SDK__", PLUGIN_PAGE_SDK);
    let mut response = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response();
    let headers = response.headers_mut();
    let csp_value = HeaderValue::from_str(&csp)
        .unwrap_or_else(|_| HeaderValue::from_static(PLUGIN_PAGE_FALLBACK_CSP));
    headers.insert(header::CONTENT_SECURITY_POLICY, csp_value);
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    response
}

pub(super) fn token_matches(expected: &str, authorization: Option<&str>) -> bool {
    authorization
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| bool::from(presented.as_bytes().ct_eq(expected.as_bytes())))
}

async fn require_token(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !token_matches(&state.token, authorization) {
        return ApiError {
            status: StatusCode::UNAUTHORIZED,
            failure: CliFailure::panel(
                "unauthorized",
                "missing or invalid panel access token".to_owned(),
                Value::Bool(false),
            ),
        }
        .into_response();
    }
    next.run(request).await
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
enum UsageRange {
    #[serde(rename = "1d")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[default]
    #[serde(rename = "all")]
    All,
}

impl UsageRange {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Day => &["usage", "--json", "--days", "1"],
            Self::Week => &["usage", "--json", "--days", "7"],
            Self::Month => &["usage", "--json", "--days", "30"],
            Self::All => &["usage", "--json"],
        }
    }
}

#[derive(Debug, Deserialize)]
struct SnapshotQuery {
    #[serde(default)]
    usage: UsageRange,
}

static PROVIDER_CATALOG: tokio::sync::OnceCell<Value> = tokio::sync::OnceCell::const_new();

async fn cached_provider_catalog() -> Result<&'static Value, CliFailure> {
    PROVIDER_CATALOG
        .get_or_try_init(|| async {
            run_json(&["interface", "--json"])
                .await?
                .get_mut("provider_catalog")
                .map(Value::take)
                .ok_or_else(|| {
                    CliFailure::panel(
                        "invalid_contract",
                        "CLI interface is missing provider_catalog".to_owned(),
                        Value::Bool(false),
                    )
                })
        })
        .await
}

async fn snapshot(
    State(state): State<Shared>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Response, ApiError> {
    let (status, providers, benchmark, usage, models, catalog) = tokio::join!(
        run_json(&["info", "--json"]),
        run_json(&["providers", "list", "--json"]),
        run_json(&["benchmark", "status"]),
        run_json(query.usage.args()),
        run_json(&["fusion", "models", "--json"]),
        cached_provider_catalog(),
    );
    let status = status?;
    let providers = providers?;
    let catalog = catalog?;
    let configured = status
        .get("configured")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let running = status.get("gateway").and_then(Value::as_str) == Some("running");
    let benchmark = if running {
        benchmark?
            .get_mut("snapshot")
            .map(Value::take)
            .unwrap_or_default()
    } else {
        Value::Null
    };
    let usage = if running { usage? } else { json!([]) };
    let models = if configured {
        models?
            .get_mut("models")
            .map(Value::take)
            .unwrap_or_else(|| json!([]))
    } else {
        json!([])
    };
    let refreshed_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let panel = json!({
        "version": env!("CARGO_PKG_VERSION"),
        // Without this build feature the gateway accepts every client.
        "client_auth_build": cfg!(feature = "client-auth"),
        "start_page": state.start_page,
        "installed_cli_path": state.installed_cli_path,
    });
    // Serialize while the CLI values are alive, borrowing the cached catalog
    // instead of cloning its entire tree on every refresh.
    Ok(Json(BTreeMap::from([
        ("status", &status),
        ("provider_catalog", catalog),
        (
            "providers",
            providers.get("providers").unwrap_or(&json!([])),
        ),
        ("codex_install_mode", &providers["codex_install_mode"]),
        ("fusion_profile", &providers["fusion_profile"]),
        ("gateway_bind", &providers["gateway_bind"]),
        (
            "gateway_auth_configured",
            &providers["gateway_auth_configured"],
        ),
        ("benchmark", &benchmark),
        ("usage", &usage),
        ("models", &models),
        ("panel", &panel),
        ("refreshed_at_ms", &json!(refreshed_at_ms)),
    ]))
    .into_response())
}

/// Day ranges the usage page offers; the CLI accepts any 1..=3650.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
enum UsageDays {
    #[serde(rename = "1")]
    Day,
    #[serde(rename = "7")]
    Week,
    #[default]
    #[serde(rename = "30")]
    Month,
}

impl UsageDays {
    fn arg(self) -> &'static str {
        match self {
            Self::Day => "1",
            Self::Week => "7",
            Self::Month => "30",
        }
    }

    /// Current range plus the previous period of the same length.
    fn comparison_arg(self) -> &'static str {
        match self {
            Self::Day => "2",
            Self::Week => "14",
            Self::Month => "60",
        }
    }
}

#[derive(Debug, Deserialize)]
struct UsageDetailsQuery {
    #[serde(default)]
    days: UsageDays,
    remote: Option<String>,
    /// Optional chart bucket `[since_ms, until_ms)`; narrows `turns` only.
    since_ms: Option<u64>,
    until_ms: Option<u64>,
}

// The turn ledger keeps 5000 rows; the page lists the newest 500 so one
// response stays small on slow links.
const PANEL_TURN_LIMIT: &str = "500";

#[derive(Deserialize)]
struct ContextQuery {
    session: Option<String>,
}

async fn context_stats(Query(query): Query<ContextQuery>) -> Result<Json<Value>, ApiError> {
    if let Some(session) = query.session {
        if session.is_empty() || session.len() > 4096 || session.contains('\0') {
            return Err(ApiError::invalid("Invalid context session".to_owned()));
        }
        return Ok(Json(
            run_json(&[
                "context",
                "export",
                "--compact",
                &format!("--session={session}"),
            ])
            .await?,
        ));
    }
    let (mut stats, mut config) = tokio::try_join!(
        run_json(&["context", "stats", "--json"]),
        run_json(&["context", "config", "get", "--json"])
    )?;
    Ok(Json(Value::from_iter([
        (
            "settings",
            config
                .get_mut("context")
                .map(Value::take)
                .unwrap_or_default(),
        ),
        (
            "config_path",
            config
                .get_mut("config_path")
                .map(Value::take)
                .unwrap_or_default(),
        ),
        (
            "database_path",
            stats
                .get_mut("database_path")
                .map(Value::take)
                .unwrap_or_default(),
        ),
        (
            "totals",
            stats.get_mut("totals").map(Value::take).unwrap_or_default(),
        ),
        (
            "sessions",
            stats
                .get_mut("sessions")
                .map(Value::take)
                .unwrap_or_else(|| json!([])),
        ),
    ])))
}

async fn usage_details(Query(query): Query<UsageDetailsQuery>) -> Result<Json<Value>, ApiError> {
    if let Some(remote) = query.remote.as_deref() {
        if remote.is_empty()
            || remote.len() > 64
            || !remote.as_bytes()[0].is_ascii_alphanumeric()
            || !remote
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || query.since_ms.is_some()
            || query.until_ms.is_some()
        {
            return Err(ApiError::invalid("invalid remote usage query".to_owned()));
        }
        let daily_args = [
            "remote",
            "usage",
            remote,
            "--daily",
            "--json",
            "--days",
            query.days.comparison_arg(),
        ];
        if matches!(query.days, UsageDays::Day) {
            let hourly_args = [
                "remote",
                "usage",
                remote,
                "--series",
                "--window",
                "24h",
                "--by-provider",
                "--json",
            ];
            let (daily, hourly) = tokio::try_join!(run_json(&daily_args), run_json(&hourly_args))?;
            return Ok(Json(
                json!({"remote":remote, "daily":daily, "hourly":hourly}),
            ));
        }
        let daily = run_json(&daily_args).await?;
        return Ok(Json(json!({"remote":remote, "daily":daily})));
    }
    let days = query.days.arg();
    let daily_args = [
        "usage",
        "--daily",
        "--json",
        "--days",
        query.days.comparison_arg(),
    ];
    let mut turn_args = vec![
        "usage".to_owned(),
        "--turns".to_owned(),
        "--json".to_owned(),
        "--limit".to_owned(),
        PANEL_TURN_LIMIT.to_owned(),
    ];
    match (query.since_ms, query.until_ms) {
        (Some(since), Some(until)) if since < until => {
            turn_args.push(format!("--since-ms={since}"));
            turn_args.push(format!("--until-ms={until}"));
        }
        (None, None) => turn_args.extend(["--days".to_owned(), days.to_owned()]),
        _ => return Err(ApiError::invalid("invalid usage time window".to_owned())),
    }
    let turn_args: Vec<&str> = turn_args.iter().map(String::as_str).collect();
    let (daily, turns) = tokio::try_join!(run_json(&daily_args), run_json(&turn_args))?;
    Ok(Json(Value::from_iter([("daily", daily), ("turns", turns)])))
}

async fn routes() -> Result<Json<Value>, ApiError> {
    let (mut routes, mut models) = tokio::try_join!(
        run_json(&["route", "list", "--json"]),
        run_json(&["route", "models", "--json"])
    )?;
    Ok(Json(Value::from_iter([
        (
            "routes",
            routes
                .get_mut("routes")
                .map(Value::take)
                .unwrap_or_else(|| json!([])),
        ),
        (
            "models",
            models
                .get_mut("models")
                .map(Value::take)
                .unwrap_or_else(|| json!([])),
        ),
    ])))
}

async fn keys() -> Result<Json<Value>, ApiError> {
    let (keys, devices, models) = tokio::join!(
        run_json(&["config", "keys", "list", "--json"]),
        run_json(&["remote", "devices", "--json"]),
        run_json(&["models", "--json"])
    );
    let mut keys = keys?;
    let devices = devices?;
    keys["devices"] = devices["devices"].clone();
    keys["gateway_urls"] = devices["gateway_urls"].clone();
    keys["sharing"] = devices["sharing"].clone();
    // Revocation must remain available even when discovery needs repair.
    match models {
        Ok(models) => keys["models"] = models,
        Err(_) => keys["models_unavailable"] = json!(true),
    }
    Ok(Json(keys))
}

#[derive(Deserialize)]
struct QuotaQuery {
    provider: Option<String>,
}

async fn quota(Query(query): Query<QuotaQuery>) -> Result<Json<Value>, ApiError> {
    let Some(provider) = query.provider else {
        return Ok(Json(run_json(&["quota", "--json"]).await?));
    };
    if provider.is_empty()
        || provider.len() > 256
        || provider.split('/').count() > 2
        || !provider.split('/').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
    {
        return Err(ApiError::invalid("invalid quota provider id".to_owned()));
    }
    Ok(Json(
        run_json(&["quota", "--json", &format!("--provider={provider}")]).await?,
    ))
}

async fn doctor() -> Result<Json<Value>, ApiError> {
    Ok(Json(run_json(&["doctor", "--quick", "--json"]).await?))
}

async fn agents() -> Result<Json<Value>, ApiError> {
    let mut document = run_json(&["agent", "list", "--json"]).await?;
    if let Some(object) = document.as_object_mut() {
        object.insert("template_icons".to_owned(), json!(TEMPLATE_AGENT_ICONS));
    }
    Ok(Json(document))
}

async fn agent_versions() -> Result<Json<Value>, ApiError> {
    Ok(Json(run_json(&["agent", "versions", "--json"]).await?))
}

#[derive(Debug, Deserialize)]
struct PluginMarketQuery {
    q: Option<String>,
    limit: Option<usize>,
}

async fn native_plugins_status() -> Result<Json<Value>, ApiError> {
    Ok(Json(run_json(&["plugin", "status", "--json"]).await?))
}

async fn native_plugins_market(
    Query(query): Query<PluginMarketQuery>,
) -> Result<Json<Value>, ApiError> {
    let q = query.q.as_deref().unwrap_or_default();
    if q.len() > 256 || q.chars().any(char::is_control) || q.trim_start().starts_with("@env:") {
        return Err(ApiError::invalid(
            "invalid native plugin search query".to_owned(),
        ));
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::invalid(
            "native plugin search limit must be 1 to 100".to_owned(),
        ));
    }
    let mut plugins = run_json(&[
        "plugin",
        "market",
        &format!("--query={}", q.trim()),
        &format!("--limit={limit}"),
        "--json",
    ])
    .await?;
    if let Some(entries) = plugins.as_array_mut() {
        for entry in entries {
            let available = entry["negotiated"]["version"]
                .as_str()
                .or_else(|| entry["version"].as_str())
                .and_then(|version| semver::Version::parse(version).ok());
            let installed = entry["installed_version"]
                .as_str()
                .and_then(|version| semver::Version::parse(version).ok());
            if available
                .zip(installed)
                .is_some_and(|(market, local)| market.cmp_precedence(&local).is_gt())
            {
                entry["update_available"] = json!(true);
            }
        }
    }
    Ok(Json(json!({ "plugins": plugins })))
}

#[derive(Debug, Deserialize)]
struct NativePluginViewQuery {
    slot: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    locale: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NativePluginPlanQuery {
    source: String,
    #[serde(default)]
    update: bool,
}

async fn native_plugin_plan(
    Json(query): Json<NativePluginPlanQuery>,
) -> Result<Json<Value>, ApiError> {
    let source = native_plugin_source(&query.source).map_err(ApiError::invalid)?;
    let mut args = vec!["plugin", "plan", "--json"];
    if query.update {
        validate_native_plugin_id(source)?;
        args.extend(["--update", source]);
    } else {
        args.extend(["--", source]);
    }
    Ok(Json(run_json(&args).await?))
}

fn validate_native_plugin_id(id: &str) -> Result<(), ApiError> {
    if id.is_empty()
        || id.len() > 64
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return Err(ApiError::invalid("invalid native plugin id".to_owned()));
    }
    Ok(())
}

async fn native_plugin_view(
    Path(id): Path<String>,
    Query(query): Query<NativePluginViewQuery>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    let mut args = vec![
        "plugin".to_owned(),
        "view".to_owned(),
        format!("--id={id}"),
        "--json".to_owned(),
    ];
    if let Some(slot) = query
        .slot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if slot.len() > 32
            || !slot
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
            return Err(ApiError::invalid(
                "invalid native plugin UI slot".to_owned(),
            ));
        }
        args.push(format!("--slot={slot}"));
    }
    for (flag, value) in [("provider", query.provider), ("model", query.model)] {
        if let Some(value) = value {
            if value.is_empty()
                || value.chars().any(char::is_control)
                || value.trim_start().starts_with("@env:")
            {
                return Err(ApiError::invalid(format!("invalid plugin {flag}")));
            }
            args.push(format!("--{flag}={value}"));
        }
    }
    if let Some(locale) = query.locale {
        if !matches!(locale.as_str(), "en" | "zh-CN") {
            return Err(ApiError::invalid("invalid plugin locale".to_owned()));
        }
        args.push(format!("--locale={locale}"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(Json(run_json(&refs).await?))
}

async fn native_plugin_config(Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    Ok(Json(
        run_json(&["plugin", "config", "get", &format!("--id={id}"), "--json"]).await?,
    ))
}

#[derive(Deserialize)]
struct PluginAccountsQuery {
    purpose: Option<String>,
}

async fn native_plugin_accounts(
    Path(id): Path<String>,
    Query(query): Query<PluginAccountsQuery>,
) -> Result<Json<Value>, ApiError> {
    native_plugin_account_read(id, query, "list").await
}

async fn native_plugin_account_actions(
    Path(id): Path<String>,
    Query(query): Query<PluginAccountsQuery>,
) -> Result<Json<Value>, ApiError> {
    native_plugin_account_read(id, query, "actions").await
}

async fn native_plugin_account_read(
    id: String,
    query: PluginAccountsQuery,
    operation: &str,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    let mut args = vec![
        "plugin".into(),
        "account".into(),
        operation.into(),
        format!("--id={id}"),
        "--json".into(),
    ];
    if let Some(purpose) = query.purpose {
        validate_native_plugin_id(&purpose)?;
        args.push(format!("--purpose={purpose}"));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(Json(run_json(&args).await?))
}

async fn native_plugin_vendor_cli(Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    Ok(Json(
        run_json(&[
            "plugin",
            "account",
            "vendor-cli",
            "status",
            &format!("--id={id}"),
            "--json",
        ])
        .await?,
    ))
}

async fn native_plugin_checkins(Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    Ok(Json(
        run_json(&[
            "plugin",
            "account",
            "checkin",
            "status",
            &format!("--id={id}"),
            "--json",
        ])
        .await?,
    ))
}

fn validate_plugin_page_revision(revision: &str) -> Result<(), ApiError> {
    if revision.is_empty()
        || revision.len() > 128
        || !revision
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_'))
    {
        return Err(ApiError::invalid("invalid plugin page revision".to_owned()));
    }
    Ok(())
}

async fn native_plugin_page(Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    Ok(Json(run_json(&["plugin", "page", &id, "--json"]).await?))
}

async fn native_plugin_page_list() -> Result<Json<Value>, ApiError> {
    Ok(Json(run_json(&["plugin", "page-list", "--json"]).await?))
}

#[derive(Debug, Deserialize)]
struct NativePluginPanelQuery {
    panel: String,
}

async fn native_plugin_page_panel(
    Path(id): Path<String>,
    Query(query): Query<NativePluginPanelQuery>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    validate_native_plugin_id(&query.panel)?;
    Ok(Json(
        run_json(&[
            "plugin",
            "page-panel",
            &id,
            &format!("--panel={}", query.panel),
            "--json",
        ])
        .await?,
    ))
}

#[derive(Debug, Deserialize)]
struct NativePluginServiceBody {
    revision: String,
    method: String,
    params: serde_json::Map<String, Value>,
}

async fn native_plugin_page_service(
    Path(id): Path<String>,
    Json(body): Json<NativePluginServiceBody>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    validate_native_plugin_id(&body.method)?;
    validate_plugin_page_revision(&body.revision)?;
    let params = Value::Object(body.params).to_string();
    if params.len() > 16 * 1024 {
        return Err(ApiError::invalid(
            "page service params exceed 16 KiB".to_owned(),
        ));
    }
    let args = [
        "plugin",
        "page-service",
        &id,
        &format!("--revision={}", body.revision),
        &format!("--method={}", body.method),
        "--params-json=@env:CODEX_MIXIN_PAGE_SERVICE_PARAMS",
        "--json",
    ]
    .map(str::to_owned);
    let output = run_cli(
        &args,
        &[ChildSecret {
            env_name: "CODEX_MIXIN_PAGE_SERVICE_PARAMS".to_owned(),
            value: params,
        }],
    )
    .await?;
    let result = serde_json::from_str(&output).map_err(|_| {
        CliFailure::panel(
            "invalid_response",
            "invalid page service response".to_owned(),
            Value::Bool(false),
        )
    })?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct NativePluginPageReadQuery {
    name: Option<String>,
    period: Option<String>,
    date: Option<String>,
    from: Option<String>,
    tz: Option<String>,
    currency: Option<String>,
    rate: Option<f64>,
    revision: Option<String>,
}

async fn native_plugin_page_read(
    Path(id): Path<String>,
    Query(query): Query<NativePluginPageReadQuery>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    let name = query.name.as_deref().unwrap_or("");
    let mut params = serde_json::Map::new();
    match name {
        "usage:summary" => {
            let period = query.period.as_deref().unwrap_or("today");
            if !matches!(period, "today" | "7d" | "30d") {
                return Err(ApiError::invalid(
                    "invalid plugin page read period".to_owned(),
                ));
            }
            params.insert("period".to_owned(), json!(period));
        }
        "usage:day" => {
            for (name, value) in [
                ("date", query.date),
                ("from", query.from),
                ("tz", query.tz),
                ("currency", query.currency),
            ] {
                if let Some(value) = value {
                    if value.len() > 128 || value.chars().any(char::is_control) {
                        return Err(ApiError::invalid(format!(
                            "invalid plugin page read {name}"
                        )));
                    }
                    params.insert(name.to_owned(), json!(value));
                }
            }
            if let Some(rate) = query.rate {
                let rate = serde_json::Number::from_f64(rate).ok_or_else(|| {
                    ApiError::invalid("invalid plugin page exchange rate".to_owned())
                })?;
                params.insert("rate".to_owned(), Value::Number(rate));
            }
        }
        "providers:list" => {}
        _ => return Err(ApiError::invalid("unsupported plugin page read".to_owned())),
    }
    let revision = query.revision.as_deref().unwrap_or("");
    validate_plugin_page_revision(revision)?;
    let encoded = format!("--params-json={}", Value::Object(params));
    let args = [
        "plugin",
        "page-read",
        &id,
        "--name",
        name,
        &encoded,
        "--revision",
        revision,
        "--json",
    ];
    Ok(Json(run_json(&args).await?))
}

#[derive(Debug, Deserialize)]
struct NativePluginPageRevision {
    revision: String,
}

#[derive(Debug, Deserialize)]
struct NativePluginPageAsset {
    revision: String,
    path: String,
    panel: Option<String>,
}

async fn native_plugin_page_asset(
    Path(id): Path<String>,
    Query(query): Query<NativePluginPageAsset>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    validate_plugin_page_revision(&query.revision)?;
    if query.path.len() > 256 || query.path.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "invalid plugin page asset path".to_owned(),
        ));
    }
    let panel_flag = query
        .panel
        .as_deref()
        .map(|panel| {
            validate_native_plugin_id(panel)?;
            Ok::<_, ApiError>(format!("--panel={panel}"))
        })
        .transpose()?;
    let revision = format!("--revision={}", query.revision);
    let path = format!("--path={}", query.path);
    let mut args = vec!["plugin", "page-asset", &id, &revision, &path, "--json"];
    if let Some(panel) = &panel_flag {
        args.push(panel);
    }
    Ok(Json(run_json(&args).await?))
}

async fn native_plugin_page_options_read(
    Path(id): Path<String>,
    Query(query): Query<NativePluginPageRevision>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    validate_plugin_page_revision(&query.revision)?;
    Ok(Json(
        run_json(&[
            "plugin",
            "page-options",
            &id,
            &format!("--revision={}", query.revision),
            "--json",
        ])
        .await?,
    ))
}

#[derive(Debug, Deserialize)]
struct NativePluginPageOptionsBody {
    revision: Option<String>,
    values: Option<Value>,
}

async fn native_plugin_page_options(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<NativePluginPageOptionsBody>,
) -> Result<Json<Value>, ApiError> {
    validate_native_plugin_id(&id)?;
    let revision = body.revision.as_deref().unwrap_or("");
    validate_plugin_page_revision(revision)?;
    let values = match body.values {
        Some(Value::Object(map)) => Value::Object(map),
        _ => {
            return Err(ApiError::invalid(
                "plugin page options must be an object".to_owned(),
            ));
        }
    };
    let encoded = serde_json::to_string(&values)
        .map_err(|error| ApiError::invalid(format!("invalid plugin page options: {error}")))?;
    if encoded.len() > MAX_BODY_BYTES {
        return Err(CliFailure::panel(
            "options_too_large",
            "plugin page options are too large".to_owned(),
            Value::Bool(false),
        )
        .into());
    }
    let args = vec![
        "plugin".to_owned(),
        "page-options".to_owned(),
        id,
        "--revision".to_owned(),
        revision.to_owned(),
        "--values-json".to_owned(),
        encoded,
        "--json".to_owned(),
    ];
    let Ok(_guard) = state.action_lock.try_lock() else {
        return Err(busy());
    };
    let mut cancellation = state.cancel_action.subscribe();
    let output = tokio::select! {
        result = run_cli(&args, &[]) => result?,
        _ = cancellation.changed() => return Err(ApiError {
            status: StatusCode::REQUEST_TIMEOUT,
            failure: CliFailure::panel(
                "cancelled",
                "Operation cancelled; refresh to check any completed steps".to_owned(),
                Value::Null,
            ),
        }),
    };
    let parsed: Value = serde_json::from_str(&output).map_err(|_| {
        // Do not echo CLI args or stdout here: `--values-json` carries user
        // option values.
        CliFailure::panel(
            "invalid_response",
            "parse plugin page-options output failed".to_owned(),
            Value::Bool(false),
        )
    })?;
    Ok(Json(parsed))
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    lines: Option<u32>,
}

async fn logs(Query(query): Query<LogsQuery>) -> Result<Json<Value>, ApiError> {
    let lines = query
        .lines
        .unwrap_or(DEFAULT_LOG_LINES)
        .clamp(1, MAX_LOG_LINES);
    let args = vec![
        "service".to_owned(),
        "logs".to_owned(),
        "-n".to_owned(),
        lines.to_string(),
    ];
    let text = run_cli(&args, &[]).await?;
    Ok(Json(json!({ "text": text })))
}

fn busy() -> ApiError {
    ApiError {
        status: StatusCode::CONFLICT,
        failure: CliFailure::panel(
            "busy",
            "another panel action is still running".to_owned(),
            Value::Bool(false),
        ),
    }
}

async fn action(
    State(state): State<Shared>,
    Json(action): Json<PanelAction>,
) -> Result<Json<Value>, ApiError> {
    let invocations = action.invocations().map_err(ApiError::invalid)?;
    let Ok(_guard) = state.action_lock.try_lock() else {
        return Err(busy());
    };
    let mut stdout = String::new();
    let mut cancellation = state.cancel_action.subscribe();
    for invocation in &invocations {
        stdout = tokio::select! {
            result = run_cli(&invocation.args, &invocation.secrets) => result?,
            _ = cancellation.changed() => return Err(ApiError {
                status: StatusCode::REQUEST_TIMEOUT,
                failure: CliFailure::panel(
                    "cancelled",
                    "Operation cancelled; refresh to check any completed steps".to_owned(),
                    Value::Null,
                ),
            }),
        };
    }
    let parsed = if action.prints_json() {
        serde_json::from_str(&stdout).map_err(|error| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            failure: CliFailure::panel(
                "invalid_output",
                format!("parse action output: {error}"),
                Value::Null,
            ),
        })?
    } else {
        Value::Null
    };
    if matches!(
        action,
        PanelAction::RemoteInvite { .. } | PanelAction::KeyCreate { .. }
    ) {
        stdout.clear();
    }
    Ok(Json(
        json!({ "ok": true, "stdout": stdout, "json": parsed }),
    ))
}

async fn cancel_action(State(state): State<Shared>) -> Json<Value> {
    state
        .cancel_action
        .send_modify(|revision| *revision = revision.wrapping_add(1));
    Json(json!({"ok": true}))
}

/// Authenticated POST streaming preserves the existing JSON action contract.
/// NDJSON records are output/heartbeat followed by exactly one result/error.
async fn action_stream(
    State(state): State<Shared>,
    Json(action): Json<PanelAction>,
) -> Result<Response, ApiError> {
    if matches!(
        action,
        PanelAction::RemoteInvite { .. } | PanelAction::KeyCreate { .. }
    ) {
        return Err(ApiError::invalid(
            "pairing links and keys cannot be streamed to the operation log".to_owned(),
        ));
    }
    let invocations = action.invocations().map_err(ApiError::invalid)?;
    let guard = state
        .action_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| busy())?;
    let mut cancellation = state.cancel_action.subscribe();
    let (events, mut receiver) = tokio::sync::mpsc::channel::<Value>(32);
    tokio::spawn(async move {
        let _guard = guard;
        let mut stdout = String::new();
        for (index, invocation) in invocations.iter().enumerate() {
            if events
                .send(json!({"type": "step", "index": index + 1, "total": invocations.len()}))
                .await
                .is_err()
            {
                return;
            }
            match run_cli_stream(
                &invocation.args,
                &invocation.secrets,
                &events,
                &mut cancellation,
            )
            .await
            {
                Ok(output) => stdout = output,
                Err(failure) => {
                    let mut event = failure.to_json();
                    event["type"] = json!("error");
                    // Release before completion is visible to the next caller.
                    drop(_guard);
                    let _ = events.send(event).await;
                    return;
                }
            }
        }
        let parsed = if action.prints_json() {
            match serde_json::from_str(&stdout) {
                Ok(value) => value,
                Err(error) => {
                    let mut event = CliFailure::panel(
                        "invalid_output",
                        format!("parse action output: {error}"),
                        Value::Null,
                    )
                    .to_json();
                    event["type"] = json!("error");
                    drop(_guard);
                    let _ = events.send(event).await;
                    return;
                }
            }
        } else {
            Value::Null
        };
        drop(_guard);
        let _ = events
            .send(json!({"type": "result", "ok": true, "stdout": stdout, "json": parsed}))
            .await;
    });
    let stream = async_stream::stream! {
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            let event = tokio::select! {
                event = receiver.recv() => match event { Some(event) => event, None => break },
                _ = heartbeat.tick() => json!({"type": "heartbeat"}),
            };
            let terminal = matches!(event["type"].as_str(), Some("result" | "error"));
            yield Ok::<_, std::convert::Infallible>(format!("{event}\n"));
            if terminal { break; }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

async fn ech_status() -> Result<Json<Value>, ApiError> {
    Ok(Json(run_json(&["ech", "status", "--json"]).await?))
}

fn backup_workspace() -> Result<tempfile::TempDir, ApiError> {
    // A fresh private directory keeps the plaintext backup away from other
    // users; it is removed when the handle drops.
    tempfile::tempdir().map_err(|error| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        failure: CliFailure::panel(
            "panel_internal",
            format!("create backup workspace: {error}"),
            Value::Bool(false),
        ),
    })
}

fn path_arg(path: &std::path::Path) -> String {
    path.display().to_string()
}

async fn export_config(State(state): State<Shared>) -> Result<Response, ApiError> {
    let Ok(_guard) = state.action_lock.try_lock() else {
        return Err(busy());
    };
    let workspace = backup_workspace()?;
    let path = workspace.path().join(BACKUP_FILE_NAME);
    run_cli(
        &["config".to_owned(), "export".to_owned(), path_arg(&path)],
        &[],
    )
    .await?;
    let body = tokio::fs::read(&path).await.map_err(|error| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        failure: CliFailure::panel(
            "panel_internal",
            format!("read exported backup: {error}"),
            Value::Bool(true),
        ),
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{BACKUP_FILE_NAME}\""),
            ),
        ],
        body,
    )
        .into_response())
}

async fn import_config(
    State(state): State<Shared>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    if body.is_empty() {
        return Err(ApiError::invalid("backup file is empty".to_owned()));
    }
    let Ok(_guard) = state.action_lock.try_lock() else {
        return Err(busy());
    };
    let workspace = backup_workspace()?;
    let path = workspace.path().join(BACKUP_FILE_NAME);
    tokio::fs::write(&path, &body)
        .await
        .map_err(|error| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            failure: CliFailure::panel(
                "panel_internal",
                format!("stage uploaded backup: {error}"),
                Value::Bool(false),
            ),
        })?;
    run_cli(
        &["config".to_owned(), "import".to_owned(), path_arg(&path)],
        &[],
    )
    .await?;
    // The import is committed; a restart failure must say so.
    run_cli(&["service".to_owned(), "restart".to_owned()], &[])
        .await
        .map_err(|mut failure| {
            failure.committed = Value::Bool(true);
            failure.stage = Some("gateway restart".into());
            ApiError::from(failure)
        })?;
    Ok(Json(json!({ "ok": true })))
}
