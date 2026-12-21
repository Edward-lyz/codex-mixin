use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    HttpAccess, MAX_QUERY_BYTES, MAX_SEARCH_RESULTS, PluginTools, Tool, qualified_name,
    text_result, valid_search_id, web_url,
};
use crate::plugin::validate_plugin_id;
use crate::plugin_host::{load_state, mutate_state};

const SEARCH_NAME: &str = "web_search";
const FETCH_NAME: &str = "web_fetch";
// Bound both option size and the full duration of a fallback walk.
const MAX_WEB_ROUTES: usize = 8;
const WEB_TIMEOUT: Duration = Duration::from_secs(30);
const WEB_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);

/// Ordered user-selected routing for gateway-managed search and page reads.
#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebRoutes {
    #[serde(default)]
    pub search: Vec<String>,
    #[serde(default)]
    pub reader: Vec<String>,
}

impl WebRoutes {
    pub(crate) fn is_empty(&self) -> bool {
        self.search.is_empty() && self.reader.is_empty()
    }

    fn validate(&self) -> anyhow::Result<()> {
        for bindings in [&self.search, &self.reader] {
            ensure!(bindings.len() <= MAX_WEB_ROUTES, "too many web routes");
            let mut unique = BTreeSet::new();
            for binding in bindings {
                let (plugin, id) = binding
                    .split_once(':')
                    .context("expected web route as PLUGIN:SEARCH_ID")?;
                validate_plugin_id(plugin)?;
                ensure!(valid_search_id(id), "invalid search API id");
                ensure!(unique.insert(binding), "duplicate web route");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum WebTool {
    Search,
    Fetch,
}

impl WebTool {
    fn bindings(self, routes: &WebRoutes) -> &[String] {
        match self {
            Self::Search => &routes.search,
            Self::Fetch => &routes.reader,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Fetch => "read",
        }
    }

    pub(super) fn descriptor(self) -> Tool {
        let (name, description, input_schema) = match self {
            Self::Search => (
                SEARCH_NAME,
                "Search the public web with the gateway's selected search services",
                json!({"type":"object","properties":{
                    "query":{"type":"string","minLength":1,"maxLength":MAX_QUERY_BYTES},
                    "count":{"type":"integer","minimum":1,"maximum":MAX_SEARCH_RESULTS,"default":MAX_SEARCH_RESULTS}
                },"required":["query"],"additionalProperties":false}),
            ),
            Self::Fetch => (
                FETCH_NAME,
                "Read a public web page with the gateway's selected readers",
                json!({"type":"object","properties":{"url":{"type":"string","format":"uri"}},
                    "required":["url"],"additionalProperties":false}),
            ),
        };
        Tool {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema,
        }
    }

    pub(super) fn validate_arguments(self, arguments: &Value) -> anyhow::Result<()> {
        let args = arguments
            .as_object()
            .context("expected tool arguments object")?;
        match self {
            Self::Search => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .context("query is required")?;
                ensure!(
                    !query.trim().is_empty() && query.len() <= MAX_QUERY_BYTES,
                    "invalid search query"
                );
                ensure!(
                    args.keys()
                        .all(|key| matches!(key.as_str(), "query" | "count")),
                    "invalid search arguments"
                );
                ensure!(
                    args.get("count").is_none_or(|count| count
                        .as_u64()
                        .is_some_and(|n| (1..=MAX_SEARCH_RESULTS as u64).contains(&n))),
                    "invalid search count"
                );
            }
            Self::Fetch => {
                ensure!(args.len() == 1, "expected one URL");
                web_url(
                    args.get("url")
                        .and_then(Value::as_str)
                        .context("url is required")?,
                )?;
            }
        }
        Ok(())
    }
}

impl PluginTools {
    /// Read the persisted web defaults without running any sidecar.
    pub async fn web_routes(&self) -> anyhow::Result<WebRoutes> {
        let root = self.root.clone();
        let routes =
            tokio::task::spawn_blocking(move || load_state(&root).map(|state| state.web_routes))
                .await??;
        routes.validate()?;
        Ok(routes)
    }

    /// Select only installed, enabled search/reader APIs that are granted for local calls.
    pub async fn set_web_routes(&self, routes: WebRoutes) -> anyhow::Result<WebRoutes> {
        routes.validate()?;
        for kind in [WebTool::Search, WebTool::Fetch] {
            for binding in kind.bindings(&routes) {
                let (plugin, id) = binding
                    .split_once(':')
                    .context("invalid selected web route")?;
                let name = qualified_name(kind.kind(), plugin, id);
                let catalog = self.catalog(Some((kind.kind(), plugin))).await?;
                ensure!(
                    catalog.entries.iter().any(|entry| entry.tool.name == name),
                    "selected web route `{binding}` is unavailable or not granted"
                );
            }
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            mutate_state(&root, |state| {
                state.web_routes = routes.clone();
                Ok(routes)
            })
        })
        .await?
    }

    pub(super) async fn list_system_web(&self) -> anyhow::Result<Value> {
        let root = self.root.clone();
        let state = tokio::task::spawn_blocking(move || load_state(&root)).await??;
        state.web_routes.validate()?;
        let mut tools = Vec::new();
        for kind in [WebTool::Search, WebTool::Fetch] {
            if kind.bindings(&state.web_routes).iter().any(|route| {
                let Some((plugin, _)) = route.split_once(':') else {
                    return false;
                };
                state.plugins.get(plugin).is_some_and(|p| {
                    p.enabled
                        && self.can_use_http(p.tools_http_access)
                        && (self.selected.is_empty() || self.selected.contains(plugin))
                        && p.activation.as_ref().is_some_and(|a| {
                            a.accepted.contains("search.list@1")
                                && a.accepted.contains(match kind {
                                    WebTool::Search => "search.query@1",
                                    WebTool::Fetch => "search.read@1",
                                })
                        })
                })
            }) {
                tools.push(kind.descriptor());
            }
        }
        Ok(json!({"tools":tools}))
    }

    pub(super) async fn call_system_web(
        &self,
        name: &str,
        arguments: Value,
    ) -> anyhow::Result<Option<Value>> {
        let kind = match name {
            SEARCH_NAME => WebTool::Search,
            FETCH_NAME => WebTool::Fetch,
            _ => return Ok(None),
        };
        kind.validate_arguments(&arguments)
            .map_err(|_| crate::plugin::negotiation::RpcFault {
                jsonrpc_code: -32602,
                code: "invalid_input".into(),
                retryable: false,
                committed: None,
                stage: None,
            })?;
        let routes = self.web_routes().await?;
        let result =
            tokio::time::timeout(WEB_TIMEOUT, self.try_web_routes(kind, &routes, arguments))
                .await
                .context("system web tool timed out")??;
        Ok(result)
    }

    async fn try_web_routes(
        &self,
        kind: WebTool,
        routes: &WebRoutes,
        arguments: Value,
    ) -> anyhow::Result<Option<Value>> {
        let mut empty = None;
        let mut failed = false;
        for binding in kind.bindings(routes) {
            ensure!(
                &self.web_routes().await? == routes,
                "web routes changed while resolving a fallback"
            );
            let (plugin, id) = binding
                .split_once(':')
                .context("invalid selected web route")?;
            let name = qualified_name(kind.kind(), plugin, id);
            let attempt = tokio::time::timeout(
                WEB_ATTEMPT_TIMEOUT,
                self.call_named(&name, arguments.clone()),
            )
            .await;
            match attempt {
                Ok(Ok(None)) => continue,
                Ok(Ok(Some(result))) if result["isError"] != true => {
                    let data = &result["structuredContent"];
                    let available = match kind {
                        WebTool::Search => data["results"]
                            .as_array()
                            .is_some_and(|items| !items.is_empty()),
                        WebTool::Fetch => data["text"]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty()),
                    };
                    if available {
                        ensure!(
                            &self.web_routes().await? == routes,
                            "web routes changed during the call"
                        );
                        let mut data = data.clone();
                        data["vendor"] = json!(binding);
                        return Ok(Some(text_result(data)));
                    }
                    if matches!(kind, WebTool::Search) {
                        empty = Some(result);
                    } else {
                        failed = true;
                    }
                }
                _ => failed = true,
            }
        }
        if empty.is_some() {
            return Ok(empty);
        }
        ensure!(!failed, "all selected web routes failed");
        Ok(None)
    }

    pub(super) fn can_use_http(&self, access: HttpAccess) -> bool {
        self.http
            .is_none_or(|(loopback, gateway_key)| match access {
                HttpAccess::Off => false,
                HttpAccess::Loopback => loopback,
                HttpAccess::GatewayKey => gateway_key,
            })
    }
}
