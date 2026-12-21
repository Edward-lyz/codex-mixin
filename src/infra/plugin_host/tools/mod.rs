use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::{Host, Url};

use crate::plugin::PluginRuntimeKind;
use crate::plugin_host::{LoadedPlugin, SHARED_SIDECAR_POOL, load_installed_plugins, root};

pub mod mcp;
mod web;
pub use web::WebRoutes;
use web::WebTool;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum HttpAccess {
    #[default]
    Off,
    Loopback,
    GatewayKey,
}

impl HttpAccess {
    pub(super) fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

const TOOL_TIMEOUT: Duration = Duration::from_secs(600);
// Search is usually on an agent's interactive path, where long timeouts stall a turn.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ENTRIES: usize = 64;
// Bound aggregate discovery when a client provides no plugin allowlist.
const MAX_CATALOG_ENTRIES: usize = 256;
const MAX_QUERY_BYTES: usize = 8192;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const MAX_SEARCH_RESULTS: usize = 6;
// A bounded default for tools opted into HTTP, adjustable per installed plugin.
pub(crate) const DEFAULT_HTTP_DAILY_CALLS: u32 = 500;

#[derive(Debug, Deserialize, Serialize)]
struct Tool {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

#[derive(Debug, Deserialize, Serialize)]
struct Search {
    id: String,
    name: String,
    #[serde(default)]
    reads: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct Page {
    #[serde(default)]
    title: String,
    url: String,
    text: String,
}

enum Operation {
    Tool(String),
    Search(String),
    Read(String),
}

struct Entry {
    plugin: usize,
    tool: Tool,
    operation: Operation,
}

struct Catalog {
    plugins: Vec<LoadedPlugin>,
    entries: Vec<Entry>,
}

/// Native plugin tools with an optional caller label and plugin allowlist.
pub struct PluginTools {
    root: PathBuf,
    selected: BTreeSet<String>,
    agent: Option<String>,
    http: Option<(bool, bool)>,
    search_only: bool,
    system_web: bool,
}

impl PluginTools {
    pub fn new(selected: Vec<String>, agent: Option<String>) -> anyhow::Result<Self> {
        for plugin in &selected {
            crate::plugin::validate_plugin_id(plugin)?;
        }
        if let Some(agent) = &agent {
            ensure!(
                !agent.is_empty() && agent.len() <= 128 && !agent.chars().any(char::is_control),
                "invalid agent label"
            );
        }
        Ok(Self {
            root: root()?,
            selected: selected.into_iter().collect(),
            agent,
            http: None,
            search_only: false,
            system_web: false,
        })
    }

    pub(crate) fn for_http(
        root: PathBuf,
        selected: Option<String>,
        agent: Option<String>,
        loopback: bool,
        gateway_key: bool,
        search_only: bool,
        system_web: bool,
    ) -> Self {
        Self {
            root,
            selected: selected.into_iter().collect(),
            agent,
            http: Some((loopback, gateway_key)),
            search_only,
            system_web,
        }
    }

    /// Use the system's explicitly configured web search and fetch routes.
    pub fn with_system_web(mut self, enabled: bool) -> Self {
        self.system_web = enabled;
        self
    }

    async fn catalog(&self, target: Option<(&str, &str)>) -> anyhow::Result<Catalog> {
        let root = self.root.clone();
        let plugins = tokio::task::spawn_blocking(move || load_installed_plugins(&root)).await??;
        let mut catalog = Catalog {
            plugins: Vec::new(),
            entries: Vec::new(),
        };
        for plugin in plugins {
            if !plugin.record.enabled
                || plugin.manifest.runtime.kind != PluginRuntimeKind::NodeStdio
                || !plugin.activation().is_ok_and(|a| a.api.minor >= 1)
                || (!self.selected.is_empty() && !self.selected.contains(&plugin.manifest.id))
                || target.is_some_and(|(_, target)| target != plugin.manifest.id)
                || !self.can_use_http(plugin.record.tools_http_access)
            {
                continue;
            }
            let index = catalog.plugins.len();
            let id = &plugin.manifest.id;
            if !self.search_only
                && target.is_none_or(|(kind, _)| kind == "tool")
                && plugin.allows("tool.list@1")
                && plugin.allows("tool.call@1")
            {
                let reply = discover(&self.root, &plugin, "tool.list").await?;
                let tools: Vec<Tool> = serde_json::from_value(reply["tools"].clone())
                    .context("invalid tool.list response")?;
                ensure!(tools.len() <= MAX_ENTRIES, "plugin returned too many tools");
                let mut local_names = BTreeSet::new();
                for mut tool in tools {
                    ensure!(
                        valid_tool_name(&tool.name) && local_names.insert(tool.name.clone()),
                        "invalid or duplicate plugin tool name"
                    );
                    ensure!(
                        !tool.description.trim().is_empty()
                            && tool.description.len() <= 4096
                            && tool.input_schema["type"] == "object",
                        "invalid plugin tool descriptor"
                    );
                    let qualified = qualified_name("tool", id, &tool.name);
                    let original = std::mem::replace(&mut tool.name, qualified);
                    catalog.push(index, tool, Operation::Tool(original))?;
                }
            }
            if target.is_none_or(|(kind, _)| kind != "tool")
                && plugin.allows("search.list@1")
                && (plugin.allows("search.query@1") || plugin.allows("search.read@1"))
            {
                let reply = discover(&self.root, &plugin, "search.list").await?;
                let searches: Vec<Search> = serde_json::from_value(reply["searches"].clone())
                    .context("invalid search.list response")?;
                ensure!(
                    searches.len() <= MAX_ENTRIES,
                    "plugin returned too many search providers"
                );
                let mut local_ids = BTreeSet::new();
                for search in searches {
                    ensure!(
                        valid_search_id(&search.id) && local_ids.insert(search.id.clone()),
                        "invalid or duplicate search provider id"
                    );
                    ensure!(
                        !search.name.trim().is_empty() && search.name.len() <= 128,
                        "invalid search provider name"
                    );
                    if plugin.allows("search.query@1") {
                        let tool = Tool {
                            name: qualified_name("search", id, &search.id),
                            description: format!("Search the web with {}", search.name),
                            input_schema: WebTool::Search.descriptor().input_schema,
                        };
                        catalog.push(index, tool, Operation::Search(search.id.clone()))?;
                    }
                    if plugin.allows("search.read@1") && search.reads {
                        let tool = Tool {
                            name: qualified_name("read", id, &search.id),
                            description: format!("Read a public web page with {}", search.name),
                            input_schema: WebTool::Fetch.descriptor().input_schema,
                        };
                        catalog.push(index, tool, Operation::Read(search.id))?;
                    }
                }
            }
            catalog.plugins.push(plugin);
        }
        Ok(catalog)
    }

    /// Return MCP tool descriptors, including the independently granted search APIs.
    pub async fn list(&self) -> anyhow::Result<Value> {
        if self.system_web {
            return self.list_system_web().await;
        }
        let tools: Vec<Tool> = self
            .catalog(None)
            .await?
            .entries
            .into_iter()
            .map(|e| e.tool)
            .collect();
        Ok(json!({"tools":tools}))
    }

    /// Return None for an unknown or currently disabled tool.
    pub async fn call(&self, name: &str, arguments: Value) -> anyhow::Result<Option<Value>> {
        if self.system_web {
            return self.call_system_web(name, arguments).await;
        }
        self.call_named(name, arguments).await
    }

    async fn call_named(&self, name: &str, arguments: Value) -> anyhow::Result<Option<Value>> {
        ensure!(arguments.is_object(), "tool arguments must be an object");
        let Some(target) = qualified_target(name) else {
            return Ok(None);
        };
        let catalog = self.catalog(Some(target)).await?;
        let Some(entry) = catalog.entries.iter().find(|e| e.tool.name == name) else {
            return Ok(None);
        };
        let plugin = &catalog.plugins[entry.plugin];
        let context = match &self.agent {
            Some(agent) => json!({"agent":agent}),
            None => json!({}),
        };
        let (method, input, timeout) = match &entry.operation {
            Operation::Tool(name) => (
                "tool.call",
                json!({"name":name,"arguments":arguments,"context":context}),
                TOOL_TIMEOUT,
            ),
            Operation::Search(id) => {
                WebTool::Search.validate_arguments(&arguments)?;
                let query = &arguments["query"];
                let count = arguments["count"]
                    .as_u64()
                    .unwrap_or(MAX_SEARCH_RESULTS as u64);
                (
                    "search.query",
                    json!({"id":id,"query":query,"count":count,"context":context}),
                    SEARCH_TIMEOUT,
                )
            }
            Operation::Read(id) => {
                WebTool::Fetch.validate_arguments(&arguments)?;
                let requested = arguments["url"].as_str().context("url is required")?;
                let url = web_url(requested)?;
                check_public(&url).await?;
                (
                    "search.read",
                    json!({"id":id,"url":url.as_str(),"context":context}),
                    SEARCH_TIMEOUT,
                )
            }
        };
        let count = input["count"].as_u64().unwrap_or_default() as usize;
        let requested = input["url"].as_str().unwrap_or_default().to_owned();
        if self.http.is_some() {
            let root = self.root.clone();
            let plugin = plugin.clone();
            let reserved = tokio::task::spawn_blocking(move || {
                plugin.check_current(&root)?;
                super::store::consume_http_tools_budget(
                    &root,
                    &plugin.manifest.id,
                    plugin
                        .record
                        .tools_http_daily_calls
                        .unwrap_or(DEFAULT_HTTP_DAILY_CALLS),
                )
            })
            .await??;
            if !reserved {
                return Ok(Some(json!({"isError":true,"content":[
                    {"type":"text","text":"Plugin HTTP call budget exhausted"}
                ]})));
            }
        }
        let reply = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(&self.root, plugin, method, input, timeout)
            .await?;
        match entry.operation {
            Operation::Tool(_) => validate_tool_result(reply).map(Some),
            Operation::Search(_) => {
                let pages: Vec<Page> = serde_json::from_value(reply["results"].clone())
                    .context("invalid search.query response")?;
                let results = pages
                    .into_iter()
                    .take(count)
                    .map(normalize_page)
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(Some(text_result(json!({"results":results}))))
            }
            Operation::Read(_) => {
                let page = if let Some(text) = reply.as_str() {
                    Page {
                        title: String::new(),
                        url: requested,
                        text: text.to_owned(),
                    }
                } else {
                    let mut reply = reply;
                    if let Some(page) = reply.as_object_mut() {
                        page.entry("url").or_insert_with(|| json!(requested));
                    }
                    serde_json::from_value::<Page>(reply).context("invalid search.read response")?
                };
                Ok(Some(text_result(serde_json::to_value(normalize_page(
                    page,
                )?)?)))
            }
        }
    }
}

async fn discover(root: &Path, plugin: &LoadedPlugin, method: &str) -> anyhow::Result<Value> {
    SHARED_SIDECAR_POOL
        .call_plugin(root, plugin, method, json!({}))
        .await
        .with_context(|| format!("discover {} via {method}", plugin.manifest.id))
}

// Length-prefix the plugin id so underscores can occur in either component without collisions.
fn qualified_name(kind: &str, plugin: &str, local: &str) -> String {
    format!("{kind}_{}_{plugin}_{local}", plugin.len())
}

fn qualified_target(name: &str) -> Option<(&str, &str)> {
    let (kind, rest) = name.split_once('_')?;
    if !matches!(kind, "tool" | "search" | "read") {
        return None;
    }
    let (length, rest) = rest.split_once('_')?;
    let (plugin, local) = rest.split_at_checked(length.parse().ok()?)?;
    local.strip_prefix('_')?;
    Some((kind, plugin))
}

impl Catalog {
    fn push(&mut self, plugin: usize, tool: Tool, operation: Operation) -> anyhow::Result<()> {
        ensure!(
            self.entries.len() < MAX_CATALOG_ENTRIES,
            "too many enabled plugin tools; select fewer plugins"
        );
        self.entries.push(Entry {
            plugin,
            tool,
            operation,
        });
        Ok(())
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_search_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn validate_tool_result(reply: Value) -> anyhow::Result<Value> {
    if let Some(text) = reply.as_str() {
        return Ok(json!({"content":[{"type":"text","text":text}]}));
    }
    let content = reply["content"]
        .as_array()
        .context("invalid tool.call content")?;
    ensure!(
        reply.get("isError").is_none_or(Value::is_boolean),
        "invalid tool.call isError"
    );
    for item in content {
        let valid = match item["type"].as_str() {
            Some("text") => item["text"].is_string(),
            Some("image" | "audio") => item["data"].is_string() && item["mimeType"].is_string(),
            Some("resource") => {
                item["resource"]["uri"].is_string()
                    && (item["resource"]["text"].is_string()
                        || item["resource"]["blob"].is_string())
            }
            Some("resource_link") => item["uri"].is_string() && item["name"].is_string(),
            _ => false,
        };
        ensure!(valid, "invalid plugin tool content part");
    }
    Ok(reply)
}

fn text_result(data: Value) -> Value {
    json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":data})
}

fn normalize_page(mut page: Page) -> anyhow::Result<Page> {
    page.url = web_url(&page.url)?.to_string();
    page.title.truncate(page.title.floor_char_boundary(4096));
    page.text
        .truncate(page.text.floor_char_boundary(MAX_PAGE_BYTES));
    Ok(page)
}

fn web_url(raw: &str) -> anyhow::Result<Url> {
    ensure!(raw.len() <= 8192, "page URL exceeds size limit");
    let mut url = Url::parse(raw).context("invalid page URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "page URL must use HTTP or HTTPS without user info"
    );
    url.set_fragment(None);
    Ok(url)
}

async fn check_public(url: &Url) -> anyhow::Result<()> {
    use std::net::IpAddr;
    let public = |ip: IpAddr| match ip {
        IpAddr::V4(v4) => {
            let [first, second, third, _] = v4.octets();
            !(first == 0
                || first == 10
                || first == 127
                || first >= 224
                || (first == 100 && (64..=127).contains(&second))
                || (first == 169 && second == 254)
                || (first == 172 && (16..=31).contains(&second))
                || (first == 192 && matches!(second, 0 | 168))
                || (first == 192 && second == 88 && third == 99)
                || (first == 198 && matches!(second, 18 | 19))
                || (first == 198 && second == 51 && third == 100)
                || (first == 203 && second == 0 && third == 113))
        }
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            // Global unicast allocation, excluding IANA protocol and documentation space.
            (0x2000..=0x3fff).contains(&first)
                && !(first == 0x2001 && (second < 0x200 || second == 0x0db8))
                && first != 0x2002
                && first != 0x3fff
        }
    };
    let allowed = match url.host().context("page URL must have a host")? {
        Host::Ipv4(ip) => public(IpAddr::V4(ip)),
        Host::Ipv6(ip) => public(IpAddr::V6(ip)),
        Host::Domain(host) => {
            let dotted = host.trim_end_matches('.');
            ensure!(
                dotted.contains('.')
                    && !dotted.ends_with(".localhost")
                    && !dotted.ends_with(".local")
                    && !dotted.ends_with(".internal"),
                "page URL must name a public address"
            );
            let port = url
                .port_or_known_default()
                .context("page URL must have a port")?;
            let mut addresses =
                tokio::time::timeout(SEARCH_TIMEOUT, tokio::net::lookup_host((host, port)))
                    .await
                    .context("page URL resolution timed out")?
                    .context("could not resolve page URL")?
                    .peekable();
            addresses.peek().is_some() && addresses.all(|addr| public(addr.ip()))
        }
    };
    ensure!(allowed, "page URL must name a public address");
    Ok(())
}
