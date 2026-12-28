use std::borrow::Cow;

use axum::http::{HeaderMap, header};
use base64::Engine;
use ring::rand;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

pub const CODEX_CLIENT_KEY_HEADER: &str = "x-codex-mixin-client-key";
// Set only by the inbound adapter after stripping client-supplied copies.
pub(crate) const LOOPBACK_PEER_HEADER: &str = "x-codex-mixin-internal-loopback-peer";
// Set only by the inbound adapter for peers outside loopback and private LAN
// ranges; those requests must carry the gateway API key.
pub(crate) const PUBLIC_PEER_HEADER: &str = "x-codex-mixin-internal-public-peer";
// Only a successfully authenticated /mixin request carries this marker.
pub(crate) const DEVICE_HEADER: &str = "x-codex-mixin-internal-device";
/// Scoped credentials must be recognizable even after revocation, so a
/// rejected credential cannot fall through to the trusted-LAN default.
pub(crate) const SCOPED_KEY_PREFIX: &str = "sk-mixin-";

/// A missing selection follows the host's published catalog. An explicit
/// selection is exact, including the provider suffix and virtual route ID.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccessLimits {
    pub max_concurrent: Option<u32>,
    pub models: Option<std::collections::BTreeSet<String>>,
    pub budgets: Vec<ProviderBudget>,
}

impl AccessLimits {
    pub fn unrestricted(&self) -> bool {
        self.max_concurrent.is_none() && self.models.is_none() && self.budgets.is_empty()
    }

    pub(crate) fn allows(&self, model: &str) -> bool {
        self.models
            .as_ref()
            .is_none_or(|models| models.contains(model))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSource {
    #[default]
    Auto,
    Official,
    Custom,
    /// Measured change in a provider's named quota window, attributed by spend.
    Sampled,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetUnit {
    #[default]
    Requests,
    Tokens,
    Percent,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPeriod {
    #[default]
    Day,
    Month,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBudget {
    /// None means a shared ceiling for all providers on this grant.
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_id: Option<String>,
    #[serde(default)]
    pub source: BudgetSource,
    pub percent: u8,
    pub total: Option<u64>,
    #[serde(default)]
    pub unit: BudgetUnit,
    #[serde(default)]
    pub period: BudgetPeriod,
}

/// Loopback and private-LAN peers may use the gateway without a key.
pub(crate) fn is_trusted_peer(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
    }
}

/// `sk-` prefixed key required from public peers when listening beyond loopback.
pub fn generate_gateway_api_key() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 24];
    rand::SecureRandom::fill(&rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("generate gateway API key"))?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("sk-{hex}"))
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
        })
}

/// Framework-agent ids that can hold a `GatewayClient::Framework` client key.
///
/// The roster lives here because client-key authentication is the lowest layer
/// that needs it. The Agents page enumerates the same ids in this order.
pub const AGENT_VERSION_IDS: [&str; 53] = [
    "codex",
    "claude",
    "claude-desktop",
    "dsh",
    "opencode",
    "pi",
    "gemini",
    "agy",
    "antigravity",
    "openchamber",
    "mimocode",
    "aside",
    "omo",
    "goose",
    "cursor-local",
    "zed",
    "vscode",
    "vscode-insiders",
    "vscodium",
    "copilot-jetbrains",
    "air",
    "copilot",
    "crush",
    "reasonix",
    "commandcode",
    "fx",
    "omp",
    "devin",
    "hermes",
    "morph",
    "kimi",
    "qwen",
    "muse",
    "empryo",
    "ante",
    "minimax-code",
    "freehand",
    "droid",
    "cline",
    "qoder",
    "qoder-cn",
    "grok",
    "zcode",
    "workbuddy",
    "codebuddy",
    "pencil",
    "piroam",
    "t3code",
    "hanako",
    "atomcode",
    "alma",
    "cindy",
    "crommacode",
];

/// The retired Cursor id is still reserved for explicit undo, not registration.
pub fn agent_id_reserved(id: &str) -> bool {
    id == "cursor" || AGENT_VERSION_IDS.contains(&id)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GatewayClient {
    Codex,
    Claude,
    ClaudeDesktop,
    Dsh,
    OpenCode,
    Pi,
    Framework(Cow<'static, str>),
}

impl GatewayClient {
    pub fn framework(id: impl Into<Cow<'static, str>>) -> Self {
        Self::Framework(id.into())
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::ClaudeDesktop => "claude-desktop",
            Self::Dsh => "dsh",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
            Self::Framework(id) => id.as_ref(),
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Dsh => "DSH",
            Self::OpenCode => "OpenCode",
            Self::Pi => "Pi",
            Self::Framework(id) => id.as_ref(),
        }
    }
}

/// A named `sk-` key accepted from any caller, managed with `config keys`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GatewayApiKey {
    pub id: String,
    pub name: String,
    pub key: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct GatewayClientKeys {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_desktop: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub frameworks: std::collections::BTreeMap<String, Option<String>>,
}

impl GatewayClientKeys {
    pub fn get(&self, client: GatewayClient) -> Option<&str> {
        match client {
            GatewayClient::Codex => self.codex.as_deref(),
            GatewayClient::Claude => self.claude.as_deref(),
            GatewayClient::ClaudeDesktop => self.claude_desktop.as_deref(),
            GatewayClient::Dsh => self.dsh.as_deref(),
            GatewayClient::OpenCode => self.opencode.as_deref(),
            GatewayClient::Pi => self.pi.as_deref(),
            GatewayClient::Framework(id) => {
                self.frameworks.get(id.as_ref()).and_then(Option::as_deref)
            }
        }
    }

    pub fn get_mut(&mut self, client: GatewayClient) -> &mut Option<String> {
        match client {
            GatewayClient::Codex => &mut self.codex,
            GatewayClient::Claude => &mut self.claude,
            GatewayClient::ClaudeDesktop => &mut self.claude_desktop,
            GatewayClient::Dsh => &mut self.dsh,
            GatewayClient::OpenCode => &mut self.opencode,
            GatewayClient::Pi => &mut self.pi,
            GatewayClient::Framework(id) => self.frameworks.entry(id.into_owned()).or_default(),
        }
    }

    pub fn revoke(&mut self, client: GatewayClient) {
        match client {
            GatewayClient::Codex => self.codex = None,
            GatewayClient::Claude => self.claude = None,
            GatewayClient::ClaudeDesktop => self.claude_desktop = None,
            GatewayClient::Dsh => self.dsh = None,
            GatewayClient::OpenCode => self.opencode = None,
            GatewayClient::Pi => self.pi = None,
            GatewayClient::Framework(id) => {
                self.frameworks.remove(id.as_ref());
            }
        }
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Option<GatewayClient> {
        let codex_key = headers
            .get(CODEX_CLIENT_KEY_HEADER)
            .and_then(|value| value.to_str().ok());
        if self.matches(&GatewayClient::Codex, codex_key) {
            return Some(GatewayClient::Codex);
        }
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));
        [
            GatewayClient::Claude,
            GatewayClient::ClaudeDesktop,
            GatewayClient::Dsh,
            GatewayClient::OpenCode,
            GatewayClient::Pi,
        ]
        .into_iter()
        .find(|client| self.matches(client, bearer))
        .or_else(|| {
            let actual = bearer?;
            self.frameworks.iter().find_map(|(id, expected)| {
                let expected = expected.as_deref()?;
                bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
                    .then(|| GatewayClient::framework(id.clone()))
            })
        })
    }

    fn matches(&self, client: &GatewayClient, actual: Option<&str>) -> bool {
        let (Some(expected), Some(actual)) = (self.get(client.clone()), actual) else {
            return false;
        };
        bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
    }
}

pub fn generate_client_key(client: GatewayClient) -> anyhow::Result<String> {
    let mut bytes = [0_u8; 32];
    rand::SecureRandom::fill(&rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("generate gateway client key"))?;
    Ok(format!(
        "cmc1_{}_{}",
        client.as_str(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    ))
}
