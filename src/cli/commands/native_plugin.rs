use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use clap::{Args, Subcommand};
use codex_mixin::application::error::OperationError;
use codex_mixin::application::native_plugins;
use serde::Serialize;
use serde_json::{Value, json};

#[path = "native_plugin_accounts.rs"]
mod plugin_accounts;
#[path = "native_plugin_tools.rs"]
mod plugin_tools;

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum NativePluginCommand {
    /// Discover and run plugin tools, web search, and page readers.
    Tools(plugin_tools::ToolsArgs),
    /// Manage named subscription accounts in an approved credential slot.
    Account(plugin_accounts::AccountArgs),
    /// Show installed plugins, missing disabled packages, available runtimes and health.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Search the official Mixin plugin market.
    Market {
        #[arg(value_name = "QUERY", conflicts_with = "query")]
        query_positional: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show or configure the Mixin plugin market index URL.
    MarketUrl {
        #[arg(value_name = "URL")]
        url: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Preview a package and its approval scopes without running plugin code.
    Plan {
        #[arg(
            value_name = "SOURCE",
            conflicts_with = "update",
            required_unless_present = "update"
        )]
        source: Option<String>,
        /// Preview the candidate from an installed plugin's recorded source.
        #[arg(long, value_name = "ID")]
        update: Option<String>,
        /// Use a new exact npm/GitHub pin for the installed plugin.
        #[arg(long = "source", value_name = "SOURCE", requires = "update")]
        new_source: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Install a native plugin by market ID, local directory or ZIP, bundle URL, npm pin, or GitHub commit.
    Install {
        #[arg(
            value_name = "SOURCE",
            conflicts_with = "source",
            required_unless_present = "source"
        )]
        source_positional: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[command(flatten)]
        approval: ApprovalArg,
        /// Replace an existing negotiated installation with the legacy package and v1 permissions.
        #[arg(long)]
        allow_legacy_downgrade: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check a local manifest's API and required capabilities against this host.
    ///
    /// Reads only mixin-plugin.json in the package directory. No download, execution or grants.
    Validate {
        path: std::path::PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Update from the recorded source. Expanding a plan requires fresh approval.
    ///
    /// If the installed directory is missing, use only the ID to restore the exact
    /// approved package and keep the existing settings, grants and enabled state.
    Update {
        #[command(flatten)]
        plugin: PluginIdArg,
        #[command(flatten)]
        approval: ApprovalArg,
        /// Update a pinned npm/GitHub plugin to this exact source.
        #[arg(long)]
        source: Option<String>,
    },
    /// Check for an update without running plugin code.
    UpdateCheck {
        #[command(flatten)]
        plugin: PluginIdArg,
        /// Preview this exact npm or GitHub candidate.
        #[arg(long)]
        source: Option<String>,
    },
    /// Show the installed source and approval pin without contacting it.
    Source(PluginIdArg),
    /// Read bounded host lifecycle events; plugin output and credentials are never included.
    Logs(PluginIdArg),
    /// Remove an installed native plugin and clean up its managed provider and secrets.
    Remove(PluginIdArg),
    /// Enable an installed native plugin.
    Enable(PluginIdArg),
    /// Disable an installed native plugin without deleting its configuration.
    Disable(PluginIdArg),
    /// Synchronize models for a native provider plugin.
    Sync(PluginIdArg),
    /// Fetch the current account's model capabilities and prices without saving them.
    Models(PluginIdArg),
    /// Inspect or update a native plugin's settings and encrypted secrets.
    Config {
        #[command(subcommand)]
        command: NativePluginConfigCommand,
    },
    /// Read this installation's counters and derived values.
    Query {
        #[command(flatten)]
        plugin: PluginIdArg,
        #[arg(long)]
        metric: Option<String>,
        /// Mark older samples as stale, without discarding accumulated totals.
        #[arg(long)]
        max_age_secs: Option<u64>,
    },
    /// Explain policy and event selection for a target, without sending a request.
    Explain {
        #[command(flatten)]
        plugin: PluginIdArg,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: String,
    },
    /// Render a plugin's declarative UI view as structured JSON or plain text.
    View {
        #[arg(
            value_name = "ID",
            conflicts_with = "id",
            required_unless_present = "id"
        )]
        id_positional: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        slot: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        locale: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Execute a declared plugin action.
    Action {
        #[arg(long)]
        id: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        params_json: Option<String>,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a budget-capped active probe (e.g. model fingerprint detection) on a target model.
    Probe {
        #[arg(long)]
        id: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        json: bool,
    },
    /// Show persisted model health signals produced by native observer/probe plugins.
    Health {
        #[arg(long)]
        json: bool,
    },
    /// Read a plugin's packaged static page sources and effective non-secret options.
    Page(PluginIdArg),
    /// List currently active plugin pages and embedded panels.
    PageList {
        #[arg(long)]
        json: bool,
    },
    /// Read a plugin's embedded panel sources and options.
    PagePanel {
        id: String,
        #[arg(long)]
        panel: String,
        #[arg(long)]
        json: bool,
    },
    /// Read one asset explicitly listed by a plugin page.
    PageAsset {
        id: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        panel: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Call a declared plugin page service method using the current page revision.
    PageService {
        id: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        method: String,
        #[arg(long, default_value = "{}")]
        params_json: String,
        #[arg(long)]
        json: bool,
    },
    /// Read host data approved for a plugin page (for example usage:summary).
    PageRead {
        #[arg(
            value_name = "ID",
            conflicts_with = "id",
            required_unless_present = "id"
        )]
        id_positional: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        name: String,
        #[arg(long, conflicts_with = "params_json")]
        period: Option<String>,
        #[arg(long)]
        params_json: Option<String>,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        json: bool,
    },
    /// Read or update declared non-secret option values for an approved plugin page.
    PageOptions {
        #[arg(
            value_name = "ID",
            conflicts_with = "id",
            required_unless_present = "id"
        )]
        id_positional: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        values_json: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub(in crate::cli) struct ApprovalArg {
    /// Approve the exact digest printed by plugin plan.
    #[arg(long, value_name = "DIGEST")]
    approve_plan: Option<String>,
    /// Approve one named extension scope from the plan (repeatable).
    #[arg(long, value_name = "SCOPE_ID", requires = "approve_plan")]
    grant_scope: Vec<String>,
    /// Approve one declared schema-2 capability (repeatable).
    #[arg(long)]
    grant: Vec<String>,
    /// Approve one declared provider origin (repeatable).
    #[arg(long)]
    grant_origin: Vec<String>,
    /// Approve a declared HTTPS login origin (repeatable).
    #[arg(long)]
    grant_auth_origin: Vec<String>,
    /// Grant a declared method read/write scope on one credential, METHOD:KEY.
    #[arg(long)]
    grant_credential: Vec<String>,
}

impl From<ApprovalArg> for native_plugins::PluginApproval {
    fn from(arg: ApprovalArg) -> Self {
        Self {
            approve_plan: arg.approve_plan,
            grant_scope: arg.grant_scope,
            grant: arg.grant,
            grant_origin: arg.grant_origin,
            grant_auth_origin: arg.grant_auth_origin,
            grant_credential: arg.grant_credential,
        }
    }
}

#[derive(Debug, Args)]
pub(in crate::cli) struct PluginIdArg {
    #[arg(
        value_name = "ID",
        conflicts_with = "id",
        required_unless_present = "id"
    )]
    id_positional: Option<String>,
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum NativePluginConfigCommand {
    /// Read a plugin's effective non-secret settings and configured secret keys.
    Get(PluginIdArg),
    /// Update a plugin's settings and/or encrypted secrets.
    Set {
        #[arg(long)]
        id: String,
        /// JSON object of non-secret setting values.
        #[arg(long)]
        values_json: Option<String>,
        /// JSON object of secret key -> string (or null to clear). Supports `@env:VAR`.
        #[arg(long)]
        secrets_json: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn run_health(json: bool) -> anyhow::Result<()> {
    let health = native_plugins::health_snapshot()?;
    if json {
        print_json(&health)
    } else if health.is_empty() {
        println!("No plugin health signals recorded.");
        Ok(())
    } else {
        for item in health {
            println!(
                "{}/{}\t{}\t{}\t{}",
                item.provider_id,
                item.model_id,
                item.status.as_str(),
                item.plugin_id,
                item.summary
            );
        }
        Ok(())
    }
}

async fn run_models(arg: PluginIdArg) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    let models = native_plugins::plugin_models(&id).await?;
    if arg.json {
        print_json(&json!({"id":id,"models":models}))
    } else {
        for model in models {
            println!("{}\t{}", model.id, model.display_name.unwrap_or_default());
        }
        Ok(())
    }
}

async fn sync_plugin(arg: PluginIdArg) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    let count = native_plugins::sync_provider_plugin(&id).await?;
    if arg.json {
        print_json(&json!({ "id": id, "synced_models": count }))
    } else {
        println!("Synced {count} model(s) from native plugin {id}");
        Ok(())
    }
}

pub(in crate::cli) async fn run(command: NativePluginCommand) -> anyhow::Result<()> {
    match command {
        NativePluginCommand::Tools(args) => plugin_tools::run(args).await,
        NativePluginCommand::Account(args) => plugin_accounts::run(args).await,
        NativePluginCommand::Status { json } => run_status(json).await,
        NativePluginCommand::Market {
            query_positional,
            query,
            limit,
            json,
        } => {
            let query = query.or(query_positional).unwrap_or_default();
            run_market(&query, limit, json).await
        }
        NativePluginCommand::MarketUrl { url, json } => run_market_url(url, json),
        NativePluginCommand::Plan {
            source,
            update,
            new_source,
            json,
        } => {
            run_plan(
                source.as_deref(),
                update.as_deref(),
                new_source.as_deref(),
                json,
            )
            .await
        }
        NativePluginCommand::Validate { path, json } => validate_plugin(path, json).await,
        NativePluginCommand::Install {
            approval,
            allow_legacy_downgrade,
            source_positional,
            source,
            json,
        } => {
            let source = source.or(source_positional).unwrap_or_default();
            let installed = native_plugins::install_with_approval(
                &source,
                &approval.into(),
                allow_legacy_downgrade,
            )
            .await?;
            if json {
                print_json(&installed)
            } else {
                println!(
                    "Installed native plugin {} {} ({})",
                    installed.id, installed.version, installed.source
                );
                Ok(())
            }
        }
        NativePluginCommand::Update {
            plugin,
            approval,
            source,
        } => update_plugin(plugin, approval, source.as_deref()).await,
        NativePluginCommand::UpdateCheck { plugin, source } => {
            let id = plugin.id.or(plugin.id_positional).unwrap_or_default();
            print_json(&native_plugins::check_update(&id, source.as_deref()).await?)
        }
        NativePluginCommand::Source(plugin) => {
            let id = plugin.id.or(plugin.id_positional).unwrap_or_default();
            print_json(&native_plugins::source_diagnostics(&id)?)
        }
        NativePluginCommand::Logs(arg) => plugin_logs(arg),
        NativePluginCommand::Remove(arg) => remove_plugin(arg).await,
        NativePluginCommand::Enable(arg) => toggle_plugin(arg, true).await,
        NativePluginCommand::Disable(arg) => toggle_plugin(arg, false).await,
        NativePluginCommand::Models(arg) => run_models(arg).await,
        NativePluginCommand::Sync(arg) => sync_plugin(arg).await,
        NativePluginCommand::Config { command } => run_config(command).await,
        NativePluginCommand::Query {
            plugin,
            metric,
            max_age_secs,
        } => {
            let id = plugin.id.or(plugin.id_positional).unwrap_or_default();
            print_json(&native_plugins::query_with_age(
                &id,
                metric.as_deref(),
                max_age_secs,
            )?)
        }
        NativePluginCommand::Explain {
            plugin,
            provider,
            model,
        } => {
            let id = plugin.id.or(plugin.id_positional).unwrap_or_default();
            print_json(&native_plugins::explain(&id, &provider, &model)?)
        }
        NativePluginCommand::View {
            id_positional,
            id,
            slot,
            provider,
            model,
            locale,
            json,
        } => {
            let id = id.or(id_positional).unwrap_or_default();
            let view = native_plugins::render_view_for(
                &id,
                slot.as_deref(),
                provider.as_deref(),
                model.as_deref(),
                locale.as_deref(),
            )
            .await?;
            if json {
                print_json(&view)
            } else {
                print_view(&view);
                Ok(())
            }
        }
        NativePluginCommand::Action {
            id,
            action,
            params_json,
            confirm,
            json,
        } => plugin_action(&id, &action, params_json, confirm, json).await,
        NativePluginCommand::Probe {
            id,
            provider,
            model,
            json,
        } => {
            let result = native_plugins::run_probe(&id, &provider, &model).await?;
            if json {
                print_json(&result)
            } else {
                println!("Probe {}: {}", result.action_id, result.message);
                Ok(())
            }
        }
        NativePluginCommand::Health { json } => run_health(json),
        NativePluginCommand::Page(arg) => {
            let id = arg.id.or(arg.id_positional).unwrap_or_default();
            print_json(&native_plugins::page(&id)?)
        }
        NativePluginCommand::PageList { json: _ } => print_json(&native_plugins::page_list()?),
        NativePluginCommand::PagePanel { id, panel, json: _ } => {
            print_json(&native_plugins::page_panel(&id, &panel)?)
        }
        NativePluginCommand::PageAsset {
            id,
            revision,
            path,
            panel,
            json: _,
        } => print_json(&native_plugins::page_asset(
            &id,
            &revision,
            &path,
            panel.as_deref(),
        )?),
        NativePluginCommand::PageService {
            id,
            revision,
            method,
            params_json,
            json: _,
        } => run_page_service(id, revision, method, params_json).await,
        NativePluginCommand::PageRead {
            id_positional,
            id,
            name,
            period,
            params_json,
            revision,
            json: _,
        } => {
            let id = id.or(id_positional).unwrap_or_default();
            let params = if let Some(raw) = params_json {
                anyhow::ensure!(raw.len() <= 4096, "page read params exceed 4096 bytes");
                serde_json::from_str(&raw).context("parse --params-json object")?
            } else {
                period.map_or_else(
                    || serde_json::json!({}),
                    |period| serde_json::json!({"period": period}),
                )
            };
            print_json(&native_plugins::page_read(&id, &name, &params, &revision)?)
        }
        NativePluginCommand::PageOptions {
            id_positional,
            id,
            revision,
            values_json,
            json: _,
        } => {
            let id = id.or(id_positional).unwrap_or_default();
            print_json(&native_plugins::page_options(
                &id,
                &revision,
                values_json.as_deref(),
            )?)
        }
    }
}

async fn run_page_service(
    id: String,
    revision: String,
    method: String,
    params_json: String,
) -> anyhow::Result<()> {
    let params_json = if params_json == "@env:CODEX_MIXIN_PAGE_SERVICE_PARAMS" {
        std::env::var("CODEX_MIXIN_PAGE_SERVICE_PARAMS").context("missing page service params")?
    } else {
        params_json
    };
    anyhow::ensure!(
        params_json.len() <= 16 * 1024,
        "page service params exceed 16 KiB"
    );
    let params: Value = serde_json::from_str(&params_json).context("invalid page service JSON")?;
    anyhow::ensure!(params.is_object(), "page service params must be an object");
    print_json(&native_plugins::page_service(&id, &revision, &method, params).await?)
}

async fn remove_plugin(arg: PluginIdArg) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    native_plugins::remove(&id).await?;
    if arg.json {
        print_json(&json!({ "id": id, "removed": true }))
    } else {
        println!("Removed native plugin {id}");
        Ok(())
    }
}

async fn validate_plugin(path: std::path::PathBuf, json: bool) -> anyhow::Result<()> {
    let m = tokio::task::spawn_blocking(move || codex_mixin::plugin_host::load_manifest(&path))
        .await?
        .map_err(|source| OperationError::BeforeCommit { source })?;
    if json {
        print_json(
            &serde_json::json!({"id":m.id,"manifest_schema":m.schema_version,"plugin_api":m.plugin_api,"requires":m.requires,"optional":m.optional,"permissions":m.permissions,"executed":false}),
        )
    } else {
        println!("Valid manifest: {} ({})", m.id, m.version);
        Ok(())
    }
}

async fn run_plan(
    source: Option<&str>,
    update: Option<&str>,
    new_source: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let plan = if let Some(id) = update {
        native_plugins::plan_update_with_source(id, new_source).await?
    } else {
        native_plugins::plan(source.context("missing plugin source")?).await?
    };
    if json {
        return print_json(&plan);
    }
    println!(
        "Plan for {} {} ({})",
        plan["id"], plan["version"], plan["source"]
    );
    println!(
        "Digest: {}",
        plan["plan_digest"].as_str().unwrap_or_default()
    );
    println!("Required capabilities: {}", plan["requires"]);
    println!("Additional scopes: {}", plan["added"]);
    println!("Retained scopes: {}", plan["retained"]);
    println!("Removed scopes: {}", plan["removed"]);
    if plan["requires_extension_host"] == true {
        println!("Use a gateway that supports extensions.plan@1 before enabling this plugin.");
    }
    Ok(())
}

async fn run_status(json: bool) -> anyhow::Result<()> {
    use codex_mixin::plugin::contract::MissingPluginAction;

    let status = native_plugins::status().await?;
    if json {
        return print_json(&status);
    }
    println!("Mixin native plugin market: {}", status.market_url);
    println!(
        "Node.js: {}",
        status
            .node_version
            .as_deref()
            .unwrap_or("not available (declarative plugins still work)")
    );
    if status.plugins.is_empty() && status.missing_disabled_plugins.is_empty() {
        println!("Installed plugins: none");
    } else {
        for plugin in &status.plugins {
            let state = if plugin.enabled {
                "enabled"
            } else {
                "disabled"
            };
            println!(
                "  {} {} [{}] - {}",
                plugin.id, plugin.version, state, plugin.description
            );
        }
        for (id, action) in &status.missing_disabled_plugins {
            println!("  {id} [disabled, package missing]");
            match action {
                MissingPluginAction::Update => {
                    println!("    Restore with `codex-mixin --no-tui plugin update {id}`");
                }
                MissingPluginAction::ReviewSource => {
                    println!(
                        "    No approval receipt. Review the original source with `codex-mixin --no-tui plugin plan SOURCE` before reinstalling."
                    );
                }
            }
        }
    }
    Ok(())
}

async fn run_market(query: &str, limit: usize, json: bool) -> anyhow::Result<()> {
    let entries = native_plugins::search_market(query, limit).await?;
    if json {
        return print_json(&entries);
    }
    for entry in entries {
        let tag = if entry.installed { " (installed)" } else { "" };
        println!(
            "{} {}{tag}\n  {}",
            entry.id, entry.version, entry.description
        );
    }
    Ok(())
}

fn run_market_url(url: Option<String>, json: bool) -> anyhow::Result<()> {
    let resolved = match url {
        Some(url) => native_plugins::set_market_url(&url)?,
        None => codex_mixin::plugin_host::market_url()?,
    };
    if json {
        print_json(&json!({ "market_url": resolved }))
    } else {
        println!("Mixin plugin market URL: {resolved}");
        Ok(())
    }
}

async fn toggle_plugin(arg: PluginIdArg, enabled: bool) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    let updated = native_plugins::set_enabled(&id, enabled).await?;
    if arg.json {
        print_json(&updated)
    } else {
        let verb = if enabled { "Enabled" } else { "Disabled" };
        println!("{verb} native plugin {}", updated.id);
        Ok(())
    }
}

async fn run_config(command: NativePluginConfigCommand) -> anyhow::Result<()> {
    match command {
        NativePluginConfigCommand::Get(arg) => {
            let id = arg.id.or(arg.id_positional).unwrap_or_default();
            let view = native_plugins::get_config(&id)?;
            if arg.json {
                print_json(&view)
            } else {
                println!("{}", serde_json::to_string_pretty(&view)?);
                Ok(())
            }
        }
        NativePluginConfigCommand::Set {
            id,
            values_json,
            secrets_json,
            json,
        } => {
            let values = match values_json {
                Some(raw) if !raw.trim().is_empty() => {
                    serde_json::from_str::<BTreeMap<String, Value>>(&raw)
                        .context("parse --values-json object")?
                }
                _ => BTreeMap::new(),
            };
            let secrets = match secrets_json {
                Some(raw) if !raw.trim().is_empty() => parse_secret_updates(&raw)?,
                _ => BTreeMap::new(),
            };
            let updated = native_plugins::set_config(&id, values, secrets).await?;
            if json {
                print_json(&updated)
            } else {
                println!(
                    "Updated configuration for native plugin {}",
                    updated.plugin_id
                );
                Ok(())
            }
        }
    }
}

fn parse_secret_updates(raw: &str) -> anyhow::Result<BTreeMap<String, Option<String>>> {
    let map = serde_json::from_str::<BTreeMap<String, Value>>(raw)
        .context("parse --secrets-json object")?;
    let mut out = BTreeMap::new();
    for (key, value) in map {
        match value {
            Value::Null => {
                out.insert(key, None);
            }
            Value::String(text) => {
                out.insert(key, Some(text));
            }
            _ => {
                ensure!(false, "secret value for `{key}` must be a string or null");
            }
        }
    }
    Ok(out)
}

fn print_view(view: &codex_mixin::plugin::UiView) {
    println!("{}", view.title);
    if let Some(subtitle) = &view.subtitle {
        println!("{subtitle}");
    }
    for block in &view.blocks {
        match block {
            codex_mixin::plugin::UiBlock::Notice { title, message, .. } => {
                println!("[{title}] {message}");
            }
            codex_mixin::plugin::UiBlock::SummaryCards { cards } => {
                for card in cards {
                    println!("  {}: {}", card.label, card.value);
                }
            }
            codex_mixin::plugin::UiBlock::ProgressList { title, items } => {
                println!("{title}:");
                for item in items {
                    println!("  {} - {}", item.label, item.value_text);
                }
            }
            codex_mixin::plugin::UiBlock::Table {
                title,
                columns,
                rows,
            } => {
                println!("{title}:");
                println!("  {}", columns.join(" | "));
                for row in rows {
                    println!("  {}", row.join(" | "));
                }
            }
            codex_mixin::plugin::UiBlock::KeyValues { title, items } => {
                println!("{title}:");
                for kv in items {
                    println!("  {}: {}", kv.key, kv.value);
                }
            }
            codex_mixin::plugin::UiBlock::Badges { title, items } => {
                let labels: Vec<&str> = items.iter().map(|b| b.label.as_str()).collect();
                println!("{title}: {}", labels.join(", "));
            }
            codex_mixin::plugin::UiBlock::Text { title, body } => {
                if let Some(title) = title {
                    println!("{title}:");
                }
                println!("{body}");
            }
        }
    }
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn update_plugin(
    arg: PluginIdArg,
    approval: ApprovalArg,
    source: Option<&str>,
) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    let p = native_plugins::update_with_source(&id, source, &approval.into()).await?;
    if arg.json {
        print_json(&p)
    } else {
        println!("Updated {} {}", p.id, p.version);
        Ok(())
    }
}
fn plugin_logs(arg: PluginIdArg) -> anyhow::Result<()> {
    let id = arg.id.or(arg.id_positional).unwrap_or_default();
    let events =
        codex_mixin::plugin_host::store::lifecycle_events(&codex_mixin::plugin_host::root()?, &id)?;
    if arg.json {
        print_json(&events)
    } else {
        for event in events {
            println!("{} {}", event.timestamp_ms, event.stage);
        }
        Ok(())
    }
}

async fn plugin_action(
    id: &str,
    action: &str,
    params_json: Option<String>,
    confirm: bool,
    json: bool,
) -> anyhow::Result<()> {
    let params = match params_json {
        Some(raw) if !raw.trim().is_empty() => {
            serde_json::from_str::<Value>(&raw).context("parse --params-json")?
        }
        _ => json!({}),
    };
    let result = native_plugins::run_confirmed_action(id, action, params, confirm).await?;
    if json {
        print_json(&result)
    } else {
        println!("{}: {}", result.action_id, result.message);
        Ok(())
    }
}
