//! The clap command tree: every flag and subcommand the CLI accepts.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use codex_mixin::application::provider::build::{AddProviderInput, UpdateProviderInput};
use codex_mixin::provider::{ModelOrder, ProviderPreset};

use crate::cli::InteractiveStart;
use crate::cli::commands::connect::codex::InstallCodexOptions;
use crate::cli::commands::plugin::PluginCommand;

// Daemon metadata outlives the caller's working directory. Resolve the path
// before comparing it with a running daemon or passing it to the child.
fn log_file_parser() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    use clap::builder::TypedValueParser;
    clap::builder::PathBufValueParser::new().try_map(std::path::absolute)
}

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "Connect custom model providers to Codex, Claude, DSH, OpenCode, and Pi"
)]
pub(super) struct Cli {
    /// Keep the plain CLI interface instead of opening the web control panel.
    #[arg(long, global = true)]
    pub(super) no_tui: bool,
    /// Emit command failures as a JSON object on the final stderr line.
    #[arg(long, global = true)]
    pub(super) json_errors: bool,
    #[command(subcommand)]
    pub(super) command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Describe the machine interface, supported capabilities, and resolved paths.
    Interface {
        #[arg(long)]
        json: bool,
    },
    /// Manage agent connections, installed versions, and upgrades.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Manage Mixin plugins: the official market, settings, health, and probes.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Internal: return DUCX-injected authentication to the parent gateway.
    #[command(name = "ducx-auth-carrier", hide = true)]
    DucxAuthCarrier,
    /// Internal: report a Codex hook event to Baidu.
    #[command(hide = true)]
    ReportHook {
        #[arg(long)]
        event: String,
    },
    /// Internal: replay persisted Baidu reporting events.
    #[command(name = "report-replay", hide = true)]
    ReportReplay {
        #[arg(long)]
        all_sessions: bool,
        #[arg(long)]
        prepare_warmup: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        estimate: bool,
    },
    /// Add a provider, start the gateway, and print the next step.
    Setup {
        #[arg(
            long,
            value_enum,
            help = "Provider preset; omit in a TTY to choose interactively"
        )]
        preset: Option<CliProviderPreset>,
        #[arg(long, help = "API key; omit for an interactive prompt")]
        key: Option<String>,
        #[arg(
            long,
            help = "Baidu OneAPI quota username; omit for an interactive prompt"
        )]
        quota_username: Option<String>,
        #[arg(
            long,
            value_enum,
            help = "Codex integration mode; omit for an interactive choice"
        )]
        codex_mode: Option<SetupCodexMode>,
        #[arg(long, help = "Configure the provider without starting the gateway")]
        no_start: bool,
    },
    /// Configure experimental ECH access to official GPT via /plus DoH.
    Ech {
        #[command(subcommand)]
        command: EchCommand,
    },
    /// Update this CLI from the latest GitHub release and restart the gateway.
    Update {
        /// Check release metadata without downloading or installing a release.
        #[arg(long)]
        check: bool,
        #[arg(long, requires = "check")]
        json: bool,
    },
    /// Configure model providers and select their models.
    #[command(name = "provider", visible_alias = "providers")]
    Providers {
        #[command(subcommand)]
        command: Box<ProviderCommand>,
    },
    /// Start, stop, inspect, and follow the local gateway.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Install or remove an application integration.
    Connect {
        #[command(subcommand)]
        command: ConnectCommand,
    },
    /// Show the current setup and gateway state. Use `models` to list model IDs.
    Info {
        #[arg(long)]
        json: bool,
    },
    /// Inspect and configure the hidden long-context engine.
    Context {
        #[command(subcommand)]
        command: ContextCommand,
    },
    #[command(hide = true)]
    Fusion {
        #[command(subcommand)]
        command: FusionCommand,
    },
    /// Configure model routes: fusion, schedule, and failover.
    Route {
        #[command(subcommand)]
        command: RouteCommand,
    },
    #[command(hide = true)]
    Benchmark {
        #[command(subcommand)]
        command: BenchmarkCommand,
    },
    /// Diagnose the current setup and optionally repair it.
    #[command(visible_alias = "check")]
    Doctor {
        #[arg(long)]
        json: bool,
        #[arg(
            long,
            help = "Automatically repair safe gateway issues (permissions, stale runtime state, gateway start)"
        )]
        fix: bool,
        #[arg(long = "restart-apps", requires = "fix", hide = true)]
        restart_apps: bool,
        #[arg(long, help = "Use cache-only provider checks instead of live probes")]
        quick: bool,
    },
    #[command(hide = true)]
    Status {
        #[arg(long)]
        json: bool,
    },
    /// List model IDs exposed by the current gateway configuration.
    ///
    /// The gateway can be stopped. Run `codex-mixin service status` to check its
    /// endpoint. Use `codex-mixin provider list` to check model selections
    /// and `codex-mixin doctor --quick` to diagnose missing models.
    Models {
        /// Include model sources and known capabilities in a JSON array.
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    Quota {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        provider: Option<String>,
    },
    /// Inspect request usage from the gateway or native Agent sessions.
    ///
    /// Older gateways could count missing cache reports as misses. For a
    /// measured cache hit rate, use --days to select UTC days that started
    /// after upgrading the gateway.
    Usage {
        #[arg(long)]
        json: bool,
        /// Last N UTC days (1 to 3650). For --series use --window instead.
        #[arg(long, conflicts_with = "series", value_parser = clap::value_parser!(u64).range(1..=3_650))]
        days: Option<u64>,
        /// List individual upstream replies instead of per-model totals.
        #[arg(long, conflicts_with_all = ["daily", "series"])]
        turns: bool,
        /// List per-day provider/model totals for charts.
        #[arg(long, conflicts_with = "series")]
        daily: bool,
        /// List bucketed traffic counts for a time window (10m, 1h, 24h, 7d, 30d, 90d).
        #[arg(long)]
        series: bool,
        /// Time window for `--series` (10m, 1h, 24h, 7d, 30d, 90d).
        #[arg(long, requires = "series")]
        window: Option<String>,
        /// Group `--series` buckets by provider id.
        #[arg(long, requires = "series")]
        by_provider: bool,
        /// Only include usage served by this provider ID.
        #[arg(long)]
        provider: Option<String>,
        /// Maximum turns to return, newest first (requires --turns).
        #[arg(long, requires = "turns")]
        limit: Option<usize>,
        /// Only include turns at or after this Unix time in milliseconds (requires --turns).
        #[arg(long, requires = "turns")]
        since_ms: Option<u64>,
        /// Only include turns before this Unix time in milliseconds (requires --turns).
        #[arg(long, requires = "turns")]
        until_ms: Option<u64>,
        /// Also read native Codex, Claude Code and Antigravity CLI logs on this
        /// machine. Without a date range, reads the last seven UTC days.
        #[arg(long, requires = "turns", conflicts_with = "provider")]
        include_local: bool,
        /// Exact Agent label (case-insensitive) or local reader ID (agy, claude, codex).
        #[arg(long, requires = "turns")]
        agent: Option<String>,
    },
    /// Pair computers with a personal Mixin gateway.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Back up, restore, or inspect the Codex Mixin configuration.
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
        #[arg(long)]
        json: bool,
        #[arg(long, value_enum, default_value_t = ConfigScope::Effective)]
        scope: ConfigScope,
        #[arg(long, value_name = "PATH", hide = true)]
        export: Option<PathBuf>,
    },
    #[command(hide = true)]
    Start {
        #[arg(long)]
        bind: Option<SocketAddr>,
        #[arg(long)]
        daemon: bool,
        #[arg(long, value_parser = log_file_parser())]
        log_file: Option<PathBuf>,
    },
    #[command(hide = true)]
    Stop {
        #[arg(long)]
        force: bool,
        #[arg(long, help = "Stop even when Codex still routes through this gateway")]
        allow_codex_disconnect: bool,
    },
    #[command(hide = true)]
    Restart {
        #[arg(long)]
        bind: Option<SocketAddr>,
        #[arg(long, value_parser = log_file_parser())]
        log_file: Option<PathBuf>,
    },
    #[command(hide = true)]
    Logs {
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        #[arg(short, long)]
        follow: bool,
    },
    /// Run the gateway in the foreground, optionally only for paired devices.
    Serve {
        #[arg(long)]
        bind: Option<SocketAddr>,
        #[arg(
            long,
            help = "Run only the foreground HTTP server; skip client configuration, keys, catalogs, skills, and service management"
        )]
        no_client_sync: bool,
        /// Serve only /mixin and a minimal health check; skip local client management.
        #[arg(long)]
        remote_only: bool,
    },
    /// Open the web control panel (all interfaces, port 8318 or a free port in 8000-9000).
    Panel {
        #[arg(
            long,
            help = "Listen address; defaults to all interfaces on port 8318, or a free port in 8000-9000 when taken"
        )]
        bind: Option<SocketAddr>,
        /// Print a JSON startup record for the first-party desktop shell.
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    Catalog {
        #[arg(long)]
        template_catalog: Option<PathBuf>,
    },
    #[command(name = "refresh-metadata")]
    #[command(hide = true)]
    RefreshMetadata {
        #[arg(long)]
        output: Option<PathBuf>,
    },
    #[command(name = "migrate-history")]
    #[command(hide = true)]
    MigrateHistory {
        #[arg(long)]
        codex_home: Option<PathBuf>,
    },
    #[command(name = "install-codex", visible_alias = "codex-config", hide = true)]
    InstallCodex {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        set_default: bool,
        #[arg(
            long,
            required_unless_present = "custom_only",
            conflicts_with = "custom_only",
            help = "Merge official GPT and custom models using Codex OpenAI auth; requires models_cache.json"
        )]
        codex_oauth_proxy: bool,
        #[arg(
            long,
            required_unless_present = "codex_oauth_proxy",
            conflicts_with = "codex_oauth_proxy",
            help = "Install only custom upstream models using a managed local login placeholder; official plugins and cloud features are unavailable"
        )]
        custom_only: bool,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long, default_value = "live")]
        web_search: String,
        #[arg(long)]
        env_key: Option<String>,
        #[arg(long)]
        no_env_key: bool,
    },
    #[command(name = "uninstall-codex", hide = true)]
    UninstallCodex {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
    /// Report how Codex is connected and whether it requires the local gateway.
    #[command(name = "codex-status", hide = true)]
    CodexStatus {
        #[arg(long)]
        json: bool,
    },
    /// Safely switch Codex between its official route and the previous Mixin mode.
    #[command(name = "codex-switch", hide = true)]
    CodexSwitch {
        #[arg(value_enum)]
        target: CodexSwitchTarget,
    },
    #[command(name = "install-claude", hide = true)]
    InstallClaude {
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    #[command(name = "uninstall-claude", hide = true)]
    UninstallClaude {
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    #[command(name = "claude-status", hide = true)]
    ClaudeStatus {
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    #[command(name = "refresh-codex-catalog", hide = true)]
    RefreshCodexCatalog,
    /// Explicitly check hosted web search support; upstream inference may be billed.
    #[command(name = "probe-web-search")]
    ProbeWebSearch {
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ServiceCommand {
    /// Ensure the gateway is ready, migrating an existing managed service when needed.
    Ensure {
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        after_update: bool,
    },
    /// Start the gateway in the background by default.
    Start {
        #[arg(long)]
        bind: Option<SocketAddr>,
        /// Wait for first-time provider setup before starting the gateway.
        #[arg(long)]
        wait_for_provider: bool,
        #[arg(long, conflicts_with_all = ["managed", "json"])]
        foreground: bool,
        #[arg(long, value_parser = log_file_parser())]
        log_file: Option<PathBuf>,
        /// Use the installed service manager, or the daemon when none is installed.
        #[arg(long, conflicts_with_all = ["bind", "log_file"])]
        managed: bool,
        #[arg(long)]
        json: bool,
    },
    /// Stop the background gateway.
    Stop {
        #[arg(long, conflicts_with = "managed")]
        force: bool,
        #[arg(long)]
        managed: bool,
        #[arg(long, help = "Stop even when Codex still routes through this gateway")]
        allow_codex_disconnect: bool,
        #[arg(
            long,
            help = "Restore every client config that routes through this gateway before stopping"
        )]
        restore_clients: bool,
        #[arg(long)]
        json: bool,
    },
    /// Restart the background gateway.
    Restart {
        #[arg(long)]
        bind: Option<SocketAddr>,
        #[arg(long, value_parser = log_file_parser())]
        log_file: Option<PathBuf>,
        #[arg(long, conflicts_with_all = ["bind", "log_file"])]
        managed: bool,
        #[arg(long)]
        json: bool,
    },
    /// Enable, disable, or inspect gateway startup at login.
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },
    /// Print or follow gateway logs.
    Logs {
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        #[arg(short, long)]
        follow: bool,
    },
    /// Show gateway and provider status.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum CodexSwitchTarget {
    Official,
    Mixin,
}

#[derive(Debug, Subcommand)]
pub(super) enum AutostartCommand {
    Enable {
        #[arg(long)]
        json: bool,
    },
    Disable {
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigCommand {
    /// Show the resolved state directory and the source of the selection.
    Location {
        #[arg(long)]
        json: bool,
    },
    /// Copy state to a new or empty private directory and switch to it.
    Relocate {
        #[arg(required_unless_present = "reset", conflicts_with = "reset")]
        path: Option<PathBuf>,
        /// Move back to the default directory, or use its recovery copy if offline.
        #[arg(long)]
        reset: bool,
        /// Check paths and estimate space without changing files or services.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apply saved configuration to the gateway and all connected client catalogs.
    Apply,
    /// Export a portable Base64 backup containing provider credentials.
    Export { path: PathBuf },
    /// Replace the current configuration from a Base64 backup.
    Import { path: PathBuf },
    /// Read or replace the browser origin allowlist (restart gateway to apply).
    Cors {
        #[command(subcommand)]
        command: CorsCommand,
    },
    /// Create, list, or revoke named gateway API keys (applied live).
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
}

#[derive(Debug, Args)]
pub(super) struct AccessOptions {
    /// Maximum simultaneous inference requests, including streaming replies.
    #[arg(long)]
    pub max_concurrent: Option<u32>,
    /// Exact published model ID. Repeat to select more than one.
    #[arg(long = "model")]
    pub models: Vec<String>,
    /// Per-provider budgets and access rules. See docs/remote-mixin.md.
    #[arg(long)]
    pub limits_json: Option<String>,
}

impl AccessOptions {
    pub(in crate::cli) fn parse_limits(
        self,
    ) -> anyhow::Result<codex_mixin::gateway_access::AccessLimits> {
        let supplied = self.limits_json.is_some();
        let mut limits: codex_mixin::gateway_access::AccessLimits = match self.limits_json {
            Some(raw) => serde_json::from_str(&raw)?,
            None => Default::default(),
        };
        if let Some(value) = self.max_concurrent {
            anyhow::ensure!(
                limits.max_concurrent.replace(value).is_none(),
                "duplicate concurrency limit"
            );
        }
        if !self.models.is_empty() {
            anyhow::ensure!(limits.models.is_none(), "duplicate model selection");
            limits.models = Some(self.models.into_iter().collect());
        }
        anyhow::ensure!(
            !supplied || !limits.unrestricted(),
            "an explicit policy must specify at least one limit"
        );
        Ok(limits)
    }
}

#[derive(Debug, Args)]
pub(super) struct PairingOptions {
    /// Minutes to allow new pairings (1 to 525600). Paired devices stay authorized.
    #[arg(long, default_value_t = 10)]
    pub expires_in_minutes: u32,
    /// Total pairings allowed (1 to 65535). Each gets its own limits.
    #[arg(long, default_value_t = 1)]
    pub max_devices: u16,
}

#[derive(Debug, Subcommand)]
pub(super) enum RemoteCommand {
    /// Run a trusted reverse relay on loopback behind an HTTPS proxy.
    Relay {
        #[arg(long)]
        bind: SocketAddr,
    },
    /// Publish through the encrypted community relay, lan:IP or a local preview.
    Share {
        #[arg(long, default_value = "community")]
        via: String,
        #[arg(long)]
        name: String,
        #[command(flatten)]
        pairing: PairingOptions,
        #[command(flatten)]
        access: AccessOptions,
        #[arg(long)]
        json: bool,
    },
    /// Close the additional share listener or relay without stopping the local gateway.
    Unshare {
        #[arg(long)]
        json: bool,
    },
    /// Issue a time-limited pairing link for this gateway.
    Invite {
        /// Gateway root URL. Use HTTPS or, on a trusted network, HTTP with a loopback or private IP.
        #[arg(long)]
        url: String,
        #[arg(long)]
        name: String,
        #[command(flatten)]
        pairing: PairingOptions,
        #[command(flatten)]
        access: AccessOptions,
        #[arg(long)]
        json: bool,
    },
    /// Connect to a personal gateway. Read the link from stdin or use @env:NAME.
    Join {
        #[arg(long)]
        link: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show a remote gateway's live providers, models, selection and quota windows.
    Status {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Aggregate usage and cost on the host, across all its clients.
    Usage {
        id: String,
        #[arg(long, conflicts_with = "series")]
        days: Option<u64>,
        #[arg(long, conflicts_with = "series")]
        daily: bool,
        /// List traffic buckets across devices without exposing individual turns.
        #[arg(long)]
        series: bool,
        /// Window for --series (10m, 1h, 24h, 7d, 30d, 90d).
        #[arg(long, requires = "series")]
        window: Option<String>,
        #[arg(long, requires = "series")]
        by_provider: bool,
        #[arg(long)]
        json: bool,
    },
    /// List paired devices and unexpired invitations without credentials.
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Revoke one device by ID, or an invitation and all devices paired through it.
    Revoke {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum KeysCommand {
    /// List gateway API keys with masked values.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Create a named key; the full value is printed once.
    Create {
        #[arg(long)]
        name: String,
        #[command(flatten)]
        access: AccessOptions,
        #[arg(long)]
        json: bool,
    },
    /// Revoke a key by id.
    Revoke {
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum CorsCommand {
    /// Show the effective saved origin allowlist.
    Get {
        #[arg(long)]
        json: bool,
    },
    /// Replace the allowlist; use --disable to reject all cross-origin callers.
    Set {
        #[arg(
            long = "origin",
            required_unless_present = "disable",
            conflicts_with = "disable"
        )]
        origins: Vec<String>,
        #[arg(long)]
        disable: bool,
        #[arg(long)]
        json: bool,
    },
}

const CODEX_SETUP_HELP: &str = "Codex setup updates the configuration. The current chat's provider and billing remain unverified.
Restart the Codex app or start a new CLI session and check the model in a fresh chat.
Run `codex-mixin usage --turns --json` to check provider_id and estimated_cost_usd for recorded gateway requests. Check your provider's bill for actual charges.";

#[derive(Debug, Subcommand)]
pub(super) enum ConnectCommand {
    /// Install Codex integration.
    #[command(after_help = CODEX_SETUP_HELP)]
    Codex(InstallCodexOptions),
    /// Install and sign in to the managed DUCX authentication carrier.
    Ducx {
        #[arg(long)]
        json: bool,
    },
    /// Install Claude Code integration.
    Claude {
        #[arg(long)]
        settings_path: Option<PathBuf>,
    },
    /// Route Claude Desktop through the local gateway (restart Desktop to apply).
    ClaudeDesktop {
        /// Parent directory containing Claude and Claude-3p.
        #[arg(long)]
        config_root: Option<PathBuf>,
        #[arg(long)]
        status: bool,
        #[arg(long, requires = "status")]
        json: bool,
    },
    /// Install the Codex Mixin gateway as a DeepSeek Harness provider.
    Dsh {
        #[arg(long)]
        dsh_home: Option<PathBuf>,
    },
    /// Install the Codex Mixin gateway as an OpenCode provider.
    Opencode {
        #[arg(long = "config")]
        config_path: Option<PathBuf>,
    },
    /// Install the Codex Mixin gateway and reporting hooks into Pi.
    Pi {
        #[arg(long)]
        agent_dir: Option<PathBuf>,
    },
    /// Show Claude Code integration status.
    Status {
        #[arg(long)]
        settings_path: Option<PathBuf>,
    },
    /// Remove a client integration.
    Remove {
        #[arg(value_parser = ["codex", "claude", "claude-desktop", "dsh", "opencode", "pi"])]
        target: String,
        /// Parent directory containing Claude and Claude-3p.
        #[arg(long)]
        config_root: Option<PathBuf>,
        #[arg(long)]
        settings_path: Option<PathBuf>,
        #[arg(long)]
        dsh_home: Option<PathBuf>,
        #[arg(long = "opencode-config")]
        opencode_config: Option<PathBuf>,
        #[arg(long = "pi-agent-dir")]
        pi_agent_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum FusionCommand {
    /// List available model references for a Fusion profile.
    Models {
        #[arg(long)]
        json: bool,
    },
    Get {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Set {
        #[arg(long)]
        profile_json: String,
        #[arg(long)]
        replace_id: Option<String>,
    },
    Delete {
        #[arg(long)]
        id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum RouteCommand {
    /// List configured model routes.
    List {
        #[arg(long)]
        json: bool,
    },
    /// List model references that routes may target.
    Models {
        #[arg(long)]
        json: bool,
    },
    /// Show the route entered by a model.
    Get {
        #[arg(long)]
        model: String,
        #[arg(long)]
        json: bool,
    },
    /// Create or replace a route from JSON (`kind`: fusion, schedule, failover).
    Set {
        #[arg(long)]
        route_json: String,
        /// Entry model of the route being edited.
        #[arg(long)]
        replace_model: Option<String>,
    },
    /// Enable a saved route.
    Enable {
        #[arg(long)]
        model: String,
    },
    /// Disable a saved route while keeping its configuration.
    Disable {
        #[arg(long)]
        model: String,
    },
    /// Reorder every saved route by its entry model.
    Reorder {
        #[arg(required = true)]
        models: Vec<String>,
    },
    /// Delete the route entered by a model.
    Delete {
        #[arg(long)]
        model: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum BenchmarkCommand {
    Status,
    Start {
        #[arg(long)]
        timeout_seconds: u64,
        #[arg(long, default_value_t = codex_mixin::benchmark::BENCHMARK_TARGET_OUTPUT_TOKENS)]
        target_output_tokens: u64,
        #[arg(long = "provider")]
        providers: Vec<String>,
        #[arg(long = "model")]
        models: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ProviderCommand {
    /// List configured providers.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a provider from a preset.
    Add(AddProviderArgs),
    /// Sign in again for an existing OAuth provider.
    Reauthorize {
        id: String,
        /// Maximum time to wait for OAuth, including token exchange.
        #[arg(long, default_value_t = codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS, value_parser = clap::value_parser!(u64).range(1..=600))]
        oauth_timeout_seconds: u64,
        /// Use device-code sign-in.
        #[arg(long)]
        device_code: bool,
    },
    /// Update an existing provider.
    Update(UpdateProviderArgs),
    /// Inspect session keepalive targets and scheduled OpenAI or AGY allowance requests.
    Warmup {
        #[arg(long)]
        json: bool,
    },
    /// Enable a provider.
    Enable { id: String },
    /// Disable a provider.
    Disable { id: String },
    /// Remove a provider.
    Remove { id: String },
    /// Set the complete provider order.
    Reorder {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Refresh the provider model catalog without running inference.
    Discover { id: String },
    /// Probe selected models and replace cached capabilities. Upstream inference may be billed.
    Probe { id: String },
    /// Test provider authentication and model access.
    Test(crate::cli::commands::providers::TestProviderOptions),
    /// Select models exposed by a provider.
    Select {
        id: String,
        #[arg(long = "model")]
        models: Vec<String>,
        /// Default family/version order, or preserve the supplied model order.
        #[arg(long, value_name = "family|manual")]
        model_order: Option<ModelOrder>,
        #[arg(long = "model-context", value_name = "MODEL=TOKENS")]
        model_contexts: Vec<String>,
        #[arg(long = "clear-model-context", value_name = "MODEL")]
        clear_model_contexts: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub(super) struct AddProviderArgs {
    #[arg(long, value_enum)]
    pub(super) preset: CliProviderPreset,
    /// Maximum time to wait for browser OAuth, including token exchange.
    #[arg(long, default_value_t = codex_mixin::provider::OAUTH_LOGIN_TIMEOUT_SECONDS, value_parser = clap::value_parser!(u64).range(1..=600))]
    pub(super) oauth_timeout_seconds: u64,
    /// Use device-code sign-in for the OpenAI account.
    #[arg(long)]
    pub device_code: bool,
    /// Legacy switch for non-OpenAI presets; prefer providers reauthorize.
    #[arg(long)]
    pub(super) reauthorize: bool,
    #[arg(long, value_name = "BOOL")]
    pub(super) auxiliary_model_upstream: Option<bool>,
    /// Override the generated ID (defaults to a unique ID based on the display name or preset).
    #[arg(long)]
    pub(super) id: Option<String>,
    #[arg(long)]
    pub(super) key: Option<String>,
    #[arg(long)]
    pub(super) aws_access_key_id: Option<String>,
    #[arg(long)]
    pub(super) aws_secret_access_key: Option<String>,
    #[arg(long)]
    pub(super) aws_session_token: Option<String>,
    #[arg(long)]
    pub(super) aws_region: Option<String>,
    /// Provider name shown in the UI. Later renames do not change the ID.
    #[arg(long)]
    pub(super) display_name: Option<String>,
    #[arg(long)]
    pub(super) base_url: Option<String>,
    #[arg(long)]
    pub(super) website_url: Option<String>,
    #[arg(long, hide = true)]
    pub(super) protocol: Option<String>,
    #[arg(long, hide = true)]
    pub(super) api_path: Option<String>,
    #[arg(long, hide = true)]
    pub(super) models_path: Option<String>,
    #[arg(long)]
    pub(super) quota_url: Option<String>,
    #[arg(long, help = "Quota username; required by the baidu-oneapi preset")]
    pub(super) quota_username: Option<String>,
    #[arg(long, help = "OpenCode Go dashboard workspace ID")]
    pub(super) quota_workspace_id: Option<String>,
    #[arg(long, help = "OpenCode Go dashboard auth cookie")]
    pub(super) quota_auth_cookie: Option<String>,
    #[arg(long)]
    pub(super) quota_currency: Option<String>,
    #[arg(long)]
    pub(super) quota_parser: Option<String>,
    #[arg(long)]
    pub(super) gateway_key: Option<String>,
    #[arg(long = "model")]
    pub(super) static_models: Vec<String>,
    #[arg(long = "header-env", value_name = "NAME=ENV_VAR")]
    pub(super) header_env: Vec<String>,
    #[arg(long, value_name = "disabled|ducx_loopback")]
    pub(super) baidu_auth_bridge: Option<String>,
    #[arg(long, value_name = "PATH")]
    pub(super) ducx_executable: Option<PathBuf>,
    #[arg(long, value_name = "BOOL")]
    pub(super) baidu_code_report: Option<bool>,
}

#[derive(Debug, Args)]
pub(super) struct UpdateProviderArgs {
    pub(super) id: String,
    #[arg(long, value_name = "BOOL")]
    pub(super) auxiliary_model_upstream: Option<bool>,
    #[arg(long)]
    pub(super) key: Option<String>,
    #[arg(long, conflicts_with = "key")]
    pub(super) clear_key: bool,
    #[arg(long)]
    pub(super) aws_access_key_id: Option<String>,
    #[arg(long)]
    pub(super) aws_secret_access_key: Option<String>,
    #[arg(long)]
    pub(super) aws_session_token: Option<String>,
    #[arg(long)]
    pub(super) aws_region: Option<String>,
    #[arg(long, conflicts_with = "aws_session_token")]
    pub(super) clear_aws_session_token: bool,
    #[arg(
        long,
        conflicts_with_all = ["aws_access_key_id", "aws_secret_access_key", "aws_session_token", "aws_region"]
    )]
    pub(super) clear_aws_credentials: bool,
    #[arg(long)]
    pub(super) display_name: Option<String>,
    #[arg(long)]
    pub(super) base_url: Option<String>,
    #[arg(long)]
    pub(super) website_url: Option<String>,
    #[arg(long, hide = true)]
    pub(super) protocol: Option<String>,
    #[arg(long, hide = true)]
    pub(super) api_path: Option<String>,
    #[arg(long, hide = true)]
    pub(super) models_path: Option<String>,
    #[arg(long)]
    pub(super) quota_url: Option<String>,
    #[arg(long)]
    pub(super) clear_quota: bool,
    #[arg(
        long,
        help = "Quota username; required by the Baidu OneAPI quota parser"
    )]
    pub(super) quota_username: Option<String>,
    #[arg(long, conflicts_with = "clear_quota_workspace_id")]
    pub(super) quota_workspace_id: Option<String>,
    #[arg(long, conflicts_with = "quota_workspace_id")]
    pub(super) clear_quota_workspace_id: bool,
    #[arg(long, conflicts_with = "clear_quota_auth_cookie")]
    pub(super) quota_auth_cookie: Option<String>,
    #[arg(long, conflicts_with = "quota_auth_cookie")]
    pub(super) clear_quota_auth_cookie: bool,
    #[arg(long)]
    pub(super) quota_currency: Option<String>,
    #[arg(long)]
    pub(super) quota_parser: Option<String>,
    #[arg(long = "header-env", value_name = "NAME=ENV_VAR")]
    pub(super) header_env: Vec<String>,
    #[arg(long, conflicts_with = "header_env")]
    pub(super) clear_header_env: bool,
    #[arg(long, value_name = "disabled|ducx_loopback")]
    pub(super) baidu_auth_bridge: Option<String>,
    #[arg(long, value_name = "PATH")]
    pub(super) ducx_executable: Option<PathBuf>,
    #[arg(long, value_name = "BOOL")]
    pub(super) baidu_code_report: Option<bool>,
    #[arg(
        long,
        value_name = "MODEL",
        conflicts_with = "clear_auto_review_model",
        help = "Upstream model that answers Codex auto review while this provider is the auxiliary upstream"
    )]
    pub(super) auto_review_model: Option<String>,
    #[arg(long, conflicts_with = "auto_review_model")]
    pub(super) clear_auto_review_model: bool,
    /// Map Codex thread-title requests to a selected upstream model.
    #[arg(
        long,
        value_name = "MODEL",
        conflicts_with = "clear_codex_thread_title_model"
    )]
    pub(super) codex_thread_title_model: Option<String>,
    #[arg(long, conflicts_with = "codex_thread_title_model")]
    pub(super) clear_codex_thread_title_model: bool,
    /// Refresh this provider's model list in the background.
    #[arg(long, value_name = "BOOL")]
    pub(super) auto_refresh_models: Option<bool>,
    /// Seconds between background model-list refreshes for this provider.
    #[arg(long, value_name = "SECONDS")]
    pub(super) model_refresh_interval_seconds: Option<u64>,
    /// Keep recently used session prompt prefixes warm for this provider.
    #[arg(long, value_name = "BOOL")]
    pub(super) cache_warmup: Option<bool>,
    #[arg(long, value_name = "SECONDS")]
    pub(super) cache_warmup_interval_seconds: Option<u64>,
    #[arg(long, value_name = "SECONDS")]
    pub(super) cache_warmup_max_duration_seconds: Option<u64>,
    /// Start an OpenAI or AGY allowance window with a brief scheduled request.
    #[arg(long, value_name = "BOOL")]
    pub(super) quota_warmup: Option<bool>,
    #[arg(
        long,
        value_name = "HH:MM",
        value_delimiter = ',',
        conflicts_with = "clear_quota_warmup_times"
    )]
    pub(super) quota_warmup_times: Vec<String>,
    #[arg(long, conflicts_with = "quota_warmup_times")]
    pub(super) clear_quota_warmup_times: bool,
    #[arg(long, value_name = "MODEL")]
    pub(super) quota_warmup_model: Option<String>,
    /// Clear the quota warmup model override.
    #[arg(long, conflicts_with = "quota_warmup_model")]
    pub(super) clear_quota_warmup_model: bool,
}

impl From<AddProviderArgs> for AddProviderInput {
    fn from(args: AddProviderArgs) -> Self {
        Self {
            preset: args.preset.as_str().to_owned(),
            oauth_timeout_seconds: Some(args.oauth_timeout_seconds),
            device_code: args.device_code,
            reauthorize: args.reauthorize,
            auxiliary_model_upstream: args.auxiliary_model_upstream,
            id: args.id,
            key: args.key,
            aws_access_key_id: args.aws_access_key_id,
            aws_secret_access_key: args.aws_secret_access_key,
            aws_session_token: args.aws_session_token,
            aws_region: args.aws_region,
            display_name: args.display_name,
            base_url: args.base_url,
            website_url: args.website_url,
            protocol: args.protocol,
            api_path: args.api_path,
            models_path: args.models_path,
            quota_url: args.quota_url,
            quota_username: args.quota_username,
            quota_workspace_id: args.quota_workspace_id,
            quota_auth_cookie: args.quota_auth_cookie,
            quota_currency: args.quota_currency,
            quota_parser: args.quota_parser,
            gateway_key: args.gateway_key,
            static_models: args.static_models,
            header_env: args.header_env,
            baidu_auth_bridge: args.baidu_auth_bridge,
            ducx_executable: args.ducx_executable,
            baidu_code_report: args.baidu_code_report,
        }
    }
}

impl From<UpdateProviderArgs> for UpdateProviderInput {
    fn from(args: UpdateProviderArgs) -> Self {
        Self {
            id: args.id,
            auxiliary_model_upstream: args.auxiliary_model_upstream,
            key: args.key,
            clear_key: args.clear_key,
            aws_access_key_id: args.aws_access_key_id,
            aws_secret_access_key: args.aws_secret_access_key,
            aws_session_token: args.aws_session_token,
            aws_region: args.aws_region,
            clear_aws_session_token: args.clear_aws_session_token,
            clear_aws_credentials: args.clear_aws_credentials,
            display_name: args.display_name,
            base_url: args.base_url,
            website_url: args.website_url,
            protocol: args.protocol,
            api_path: args.api_path,
            models_path: args.models_path,
            quota_url: args.quota_url,
            clear_quota: args.clear_quota,
            quota_username: args.quota_username,
            quota_workspace_id: args.quota_workspace_id,
            clear_quota_workspace_id: args.clear_quota_workspace_id,
            quota_auth_cookie: args.quota_auth_cookie,
            clear_quota_auth_cookie: args.clear_quota_auth_cookie,
            quota_currency: args.quota_currency,
            quota_parser: args.quota_parser,
            header_env: args.header_env,
            clear_header_env: args.clear_header_env,
            baidu_auth_bridge: args.baidu_auth_bridge,
            ducx_executable: args.ducx_executable,
            baidu_code_report: args.baidu_code_report,
            auto_review_model: args.auto_review_model,
            clear_auto_review_model: args.clear_auto_review_model,
            codex_thread_title_model: args.codex_thread_title_model,
            clear_codex_thread_title_model: args.clear_codex_thread_title_model,
            auto_refresh_models: args.auto_refresh_models,
            model_refresh_interval_seconds: args.model_refresh_interval_seconds,
            cache_warmup: args.cache_warmup,
            cache_warmup_interval_seconds: args.cache_warmup_interval_seconds,
            cache_warmup_max_duration_seconds: args.cache_warmup_max_duration_seconds,
            quota_warmup: args.quota_warmup,
            quota_warmup_times: args.quota_warmup_times,
            clear_quota_warmup_times: args.clear_quota_warmup_times,
            quota_warmup_model: args.quota_warmup_model,
            clear_quota_warmup_model: args.clear_quota_warmup_model,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum ConfigScope {
    Stored,
    Effective,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum SetupCodexMode {
    Official,
    Custom,
    Skip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum CliProviderPreset {
    #[value(name = "remote-mixin")]
    RemoteMixin,
    #[value(name = "custom")]
    Custom,
    #[value(name = "openai", alias = "official")]
    Official,
    #[value(name = "chatgpt-api")]
    ChatGptApi,
    #[value(name = "gemini-cli", alias = "gemini")]
    GeminiCli,
    #[value(name = "copilot", alias = "github-copilot")]
    Copilot,
    #[value(name = "agy", alias = "antigravity")]
    Agy,
    #[value(name = "kiro")]
    Kiro,
    #[value(name = "baidu-oneapi")]
    BaiduOneApi,
    #[value(name = "openrouter")]
    OpenRouter,
    #[value(name = "deepseek")]
    DeepSeek,
    #[value(name = "opencode-go", alias = "opencode_go")]
    OpenCodeGo,
    #[value(name = "aws-bedrock", alias = "amazon-bedrock")]
    AwsBedrock,
    #[value(name = "claude-code")]
    ClaudeCode,
}

impl CliProviderPreset {
    pub(super) fn as_provider_preset(self) -> ProviderPreset {
        match self {
            Self::Custom => ProviderPreset::Custom,
            Self::RemoteMixin => ProviderPreset::RemoteMixin,
            Self::Official => ProviderPreset::OpenAi,
            Self::ChatGptApi => ProviderPreset::ChatGptApi,
            Self::GeminiCli => ProviderPreset::GeminiCli,
            Self::Copilot => ProviderPreset::Copilot,
            Self::Agy => ProviderPreset::Agy,
            Self::Kiro => ProviderPreset::Kiro,
            Self::BaiduOneApi => ProviderPreset::BaiduOneApi,
            Self::OpenRouter => ProviderPreset::OpenRouter,
            Self::DeepSeek => ProviderPreset::DeepSeek,
            Self::OpenCodeGo => ProviderPreset::OpenCodeGo,
            Self::AwsBedrock => ProviderPreset::AwsBedrock,
            Self::ClaudeCode => ProviderPreset::ClaudeCode,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        self.as_provider_preset().as_str()
    }
}

impl From<ProviderPreset> for CliProviderPreset {
    fn from(value: ProviderPreset) -> Self {
        match value {
            ProviderPreset::Custom => Self::Custom,
            ProviderPreset::RemoteMixin => Self::RemoteMixin,
            ProviderPreset::OpenAi => Self::Official,
            ProviderPreset::ChatGptApi => Self::ChatGptApi,
            ProviderPreset::GeminiCli => Self::GeminiCli,
            ProviderPreset::Copilot => Self::Copilot,
            ProviderPreset::Agy => Self::Agy,
            ProviderPreset::Kiro => Self::Kiro,
            ProviderPreset::BaiduOneApi => Self::BaiduOneApi,
            ProviderPreset::OpenRouter => Self::OpenRouter,
            ProviderPreset::DeepSeek => Self::DeepSeek,
            ProviderPreset::OpenCodeGo => Self::OpenCodeGo,
            ProviderPreset::AwsBedrock => Self::AwsBedrock,
            ProviderPreset::ClaudeCode => Self::ClaudeCode,
        }
    }
}

pub(super) fn requested_interactive_start(
    cli: &Cli,
    interactive: bool,
) -> Option<InteractiveStart> {
    if cli.no_tui {
        None
    } else {
        match &cli.command {
            None if interactive => Some(InteractiveStart::Dashboard {
                bind: None,
                json: false,
            }),
            Some(Command::Panel { bind, json }) => Some(InteractiveStart::Dashboard {
                bind: *bind,
                json: *json,
            }),
            Some(Command::Setup {
                preset: None,
                key: None,
                quota_username: None,
                codex_mode: None,
                no_start: false,
            }) if interactive => Some(InteractiveStart::Setup),
            _ => None,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum EchCommand {
    /// Enable ECH after testing; failed tests restore direct official access.
    Enable {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Disable ECH and restore the previous official transport.
    Disable {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Read the saved setting; this does not access the network.
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        provider: Option<String>,
    },
    /// Test DNS and TLS without sending credentials or model requests.
    Test {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum AgentCommand {
    /// Read local agent installation and integration state without network access.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Check installed agents for updates from their installation channels.
    Versions {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        refresh: bool,
    },
    /// Upgrade one agent, or all agents with available updates in order.
    Upgrade {
        #[arg(required_unless_present = "all", conflicts_with = "all", value_parser = agent_id)]
        id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Connect an agent without stopping the shared gateway.
    #[command(after_help = CODEX_SETUP_HELP)]
    Connect {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
        /// Codex only. Official account mode also allows custom models.
        #[arg(long, value_enum)]
        mode: Option<AgentConnectMode>,
    },
    /// Restore or remove only this agent's managed configuration.
    Disconnect {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
    },
    /// Refresh a connected plugin agent's model catalog.
    Sync {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
    },
    /// Install or remove an explicitly selected item in a plugin agent's library.
    Library {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
        #[arg(value_enum)]
        kind: AgentLibraryKind,
        name: String,
        #[arg(long, conflicts_with = "remove", required_unless_present = "remove")]
        source: Option<PathBuf>,
        #[arg(long)]
        remove: bool,
    },
    /// Read or select a model for a supported built-in or plugin agent.
    Model {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// List or select the plugin agent's vendor-native models.
        #[arg(long)]
        own: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run an integrated agent with its private process environment.
    Run {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
        #[arg(last = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Open a managed agent session in a visible native terminal.
    Launch {
        #[arg(value_parser = connectable_agent_id)]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ContextCommand {
    /// Reclaim archive space, evicting oldest idle sessions above 500 MB.
    Maintain {
        #[arg(long, default_value_t = 1)]
        batches: usize,
        /// Run a full VACUUM after the maintenance batches.
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read or update the global context settings.
    Config {
        #[command(subcommand)]
        command: ContextConfigCommand,
    },
    /// Show context usage for one session, or list every session.
    Status {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show compression and cache statistics for the console page.
    Stats {
        /// Return archive, compression, and cache totals without opening session views.
        #[arg(long, requires = "json", conflicts_with = "limit")]
        summary: bool,
        /// Return at most this many recent session details.
        #[arg(long, requires = "json", value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: Option<u32>,
        /// Continue a paginated query from its JSON next_cursor.
        #[arg(long, requires = "limit", value_parser = |value: &str| serde_json::from_str::<(i64, String)>(value))]
        before: Option<(i64, String)>,
        #[arg(long)]
        json: bool,
    },
    /// List and inspect archived context sessions.
    Sessions {
        #[command(subcommand)]
        command: ContextSessionsCommand,
    },
    /// Export original messages, segments and blocks as JSON.
    Export {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
        /// Export message metadata instead of original bodies for visualization.
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ContextConfigCommand {
    /// Print the effective context settings.
    Get {
        #[arg(long)]
        json: bool,
    },
    /// Update one or more context settings.
    Set {
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        growth_threshold_tokens: Option<u64>,
        #[arg(long)]
        urgent_ratio: Option<f64>,
        #[arg(long)]
        protected_tokens: Option<u64>,
        #[arg(long)]
        max_internal_rounds: Option<usize>,
        /// Inject the compression guidance without the compression tools.
        #[arg(long)]
        guidance_only: Option<bool>,
        /// Model context window; pass "none" to fall back to gateway defaults.
        #[arg(long)]
        context_window_tokens: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ContextSessionsCommand {
    /// List sessions with message and block counts.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show the status of one session.
    Show {
        session: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum AgentConnectMode {
    OfficialAccount,
    CustomOnly,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum AgentLibraryKind {
    Instructions,
    Mcp,
    Skill,
}

fn agent_id(value: &str) -> Result<String, String> {
    if codex_mixin::application::agent_versions::AGENT_VERSION_IDS.contains(&value) {
        return Ok(value.to_owned());
    }
    Err(format!("unsupported agent: {value}"))
}

fn connectable_agent_id(value: &str) -> Result<String, String> {
    if codex_mixin::application::agent_versions::AGENT_VERSION_IDS.contains(&value)
        || codex_mixin::plugin::validate_plugin_id(value).is_ok()
    {
        return Ok(value.to_owned());
    }
    Err(format!("unsupported agent: {value}"))
}
