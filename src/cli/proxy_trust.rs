//! Effective proxy policy for the configured upstream hosts.
//!
//! Gateway clients resolve proxies through `platform::proxy::ProxySelection`;
//! this module reads that same policy and labels where it came from, so
//! `doctor` and `interface --json` can explain why upstream requests fail.
//! It never resolves a proxy of its own.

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
            proxy,
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    let source = if targets.is_empty() {
        ProxySource::None
    } else if targets
        .iter()
        .all(|target| environment.contains(&target.proxy))
    {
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

/// The proxy URLs the environment can answer with. Used only to label a proxy
/// the policy already resolved, never to resolve one.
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
    .collect()
}
