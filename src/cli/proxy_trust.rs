//! Effective proxy policy for the configured upstream hosts.
//!
//! Gateway clients resolve proxies through `platform::proxy::ProxySelection`;
//! this module reads that same policy and labels where it came from, so
//! `doctor` and `interface --json` can describe the route an upstream request
//! takes. It never resolves a proxy of its own.
//!
//! A proxy URL may carry credentials, and a report can be shared verbatim, so
//! only the validated scheme, host and port are ever exposed. Anything that
//! does not parse as a supported proxy endpoint is reported as a fixed
//! placeholder instead of the original text.

use codex_mixin::platform::proxy::ProxySelection;
use codex_mixin::provider::ProviderDefinition;

/// Which layer of the proxy policy answered for the upstream hosts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProxySource {
    None,
    Environment,
    System,
}

impl ProxySource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Environment => "environment",
            Self::System => "system",
        }
    }
}

/// One upstream host that reaches the network through a proxy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProxiedHost {
    pub(super) host: String,
    pub(super) proxy: String,
    /// Whether the environment supplied this exact proxy URL. Compared before
    /// redaction: a credential in `HTTPS_PROXY` must not be mistaken for a
    /// different, system-configured proxy.
    pub(super) from_environment: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ProxyReport {
    pub(super) in_effect: bool,
    pub(super) source: ProxySource,
    pub(super) targets: Vec<ProxiedHost>,
}

/// Resolves the proxy policy for every enabled provider's base URL.
pub(super) fn report(providers: &[ProviderDefinition]) -> ProxyReport {
    let selection = ProxySelection::from_process();
    let environment = environment_proxies();
    let mut targets: Vec<ProxiedHost> = Vec::new();
    for provider in providers.iter().filter(|provider| provider.enabled) {
        let Ok(url) = reqwest::Url::parse(&provider.base_url) else {
            continue;
        };
        let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
            continue;
        };
        let Some(proxy) = selection.select(url.scheme(), host, port) else {
            continue;
        };
        let target = ProxiedHost {
            host: host.to_owned(),
            proxy: proxy_endpoint(&proxy),
            from_environment: environment.contains(&proxy),
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let source = if targets.is_empty() {
        ProxySource::None
    } else if targets.iter().all(|target| target.from_environment) {
        ProxySource::Environment
    } else {
        ProxySource::System
    };
    ProxyReport {
        in_effect: !targets.is_empty(),
        source,
        targets,
    }
}

/// The proxy endpoint without credentials, path or query. `HTTPS_PROXY` and
/// the OS settings commonly embed `user:password@`, which must not reach a
/// diagnostic report.
fn proxy_endpoint(proxy: &str) -> String {
    const UNPARSEABLE: &str = "(unrecognized proxy endpoint)";
    // Match reqwest's `IntoUrl`: a value without a scheme is retried with an
    // `http://` prefix, so `host:port` and an OS `proxy=host:port` setting
    // describe the same endpoint as `http://host:port`.
    let parsed = url::Url::parse(proxy)
        .or_else(|_| url::Url::parse(&format!("http://{proxy}")))
        .ok();
    let Some(url) = parsed.filter(url::Url::has_host) else {
        return UNPARSEABLE.to_owned();
    };
    let Some(host) = url.host_str() else {
        return UNPARSEABLE.to_owned();
    };
    if !matches!(
        url.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return UNPARSEABLE.to_owned();
    }
    // Explicit only: never print a path, query, username or password.
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    format!("{}://{host}{port}", url.scheme())
}

/// The proxy endpoints the environment can answer with, already redacted.
/// Used only to label a proxy the policy already resolved, never to resolve
/// one.
fn environment_proxies() -> Vec<String> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok())
    .filter(|value| !value.trim().is_empty())
    .map(|value| proxy_endpoint(&value))
    .collect()
}
