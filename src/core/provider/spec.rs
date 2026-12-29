//! Static preset knowledge for providers.
//!
//! One [`ProviderSpec`] row per preset is the single source of preset
//! defaults. Creating a provider stamps the row into a self-contained
//! `ProviderDefinition`; runtime code looks the row up again through
//! [`spec_for`] whenever it needs preset behavior or display metadata.

use super::types::{
    AwsSigV4AuthConfig, ModelSelectionMode, ProviderAuthConfig, ProviderAuthHeader,
    ProviderDefinition, ProviderModel, ProviderModelSource, ProviderProtocol, ProviderQuotaParser,
    ProviderRequestPolicy,
};

pub const OPEN_CODE_GO_PRESET_ID: &str = "opencode-go";
pub const CLAUDE_CODE_PRESET_ID: &str = "claude-code";
pub const AWS_BEDROCK_PRESET_ID: &str = "aws-bedrock";
pub const AWS_BEDROCK_MANTLE_BASE_URL: &str = "https://bedrock-mantle.us-east-1.api.aws/anthropic";
pub const AWS_BEDROCK_DEFAULT_REGION: &str = "us-east-1";
pub const AWS_BEDROCK_MANTLE_SERVICE: &str = "bedrock-mantle";
pub const AWS_BEDROCK_RUNTIME_SERVICE: &str = "bedrock";

pub fn aws_bedrock_mantle_base_url(region: &str) -> String {
    format!("https://bedrock-mantle.{region}.api.aws/anthropic")
}

/// Anthropic-compatible Messages endpoint on the Bedrock runtime.
///
/// SigV4 (AK/SK) callers must invoke Claude here; the Mantle host only
/// serves Bedrock API keys and answers 404 "model does not exist" for
/// every Claude model when signed with SigV4.
pub fn aws_bedrock_runtime_base_url(region: &str) -> String {
    format!("https://bedrock-runtime.{region}.amazonaws.com/anthropic")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderPreset {
    Custom,
    RemoteMixin,
    OpenAi,
    ChatGptApi,
    GeminiCli,
    Copilot,
    Agy,
    Kiro,
    BaiduOneApi,
    OpenRouter,
    DeepSeek,
    OpenCodeGo,
    AwsBedrock,
    ClaudeCode,
}

impl ProviderPreset {
    /// A–Z by display name, shared by the interactive CLI and both pickers.
    pub const ALL: [Self; 14] = [
        Self::AwsBedrock,
        Self::BaiduOneApi,
        Self::OpenAi,
        Self::ChatGptApi,
        Self::ClaudeCode,
        Self::Custom,
        Self::DeepSeek,
        Self::GeminiCli,
        Self::Copilot,
        Self::Agy,
        Self::Kiro,
        Self::OpenCodeGo,
        Self::OpenRouter,
        Self::RemoteMixin,
    ];

    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "custom" => Ok(Self::Custom),
            super::remote::PRESET_ID => Ok(Self::RemoteMixin),
            "openai" | "official" => Ok(Self::OpenAi),
            "chatgpt-api" => Ok(Self::ChatGptApi),
            "gemini-cli" | "gemini" => Ok(Self::GeminiCli),
            "copilot" | "github-copilot" => Ok(Self::Copilot),
            "agy" | "antigravity" => Ok(Self::Agy),
            "kiro" => Ok(Self::Kiro),
            "baidu-oneapi" => Ok(Self::BaiduOneApi),
            "openrouter" => Ok(Self::OpenRouter),
            "deepseek" => Ok(Self::DeepSeek),
            "opencode-go" | "opencode_go" => Ok(Self::OpenCodeGo),
            "aws-bedrock" | "amazon-bedrock" => Ok(Self::AwsBedrock),
            CLAUDE_CODE_PRESET_ID => Ok(Self::ClaudeCode),
            _ => anyhow::bail!(
                "unsupported provider preset: {value}; available presets: {}",
                Self::available_presets_csv()
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        self.spec().id
    }

    pub fn description(self) -> &'static str {
        self.spec().description
    }

    pub fn available_presets_csv() -> String {
        Self::ALL
            .iter()
            .map(|preset| preset.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Legacy id of this preset's implicit account. The migrated default
    /// account is allocated an ordinary instance id (see
    /// `allocate_default_provider_id`) and is never created under `official`.
    pub fn default_id(self) -> &'static str {
        if self.is_virtual() {
            "official"
        } else {
            self.as_str()
        }
    }

    pub fn is_virtual(self) -> bool {
        self == Self::OpenAi
    }

    pub fn supports_oauth_login(self) -> bool {
        matches!(
            self,
            Self::OpenAi
                | Self::ChatGptApi
                | Self::Agy
                | Self::GeminiCli
                | Self::Copilot
                | Self::ClaudeCode
        )
    }

    pub fn spec(self) -> &'static ProviderSpec {
        SPECS
            .iter()
            .find(|spec| spec.preset == self)
            .expect("every preset has a spec row")
    }

    pub fn create(self, id: impl Into<String>, api_key: impl Into<String>) -> ProviderDefinition {
        self.spec().create(id, api_key)
    }
}

/// Preset knowledge for a stored provider; unknown or missing preset ids fall
/// back to the custom spec.
pub fn spec_for(preset_id: Option<&str>) -> &'static ProviderSpec {
    preset_id
        .and_then(|value| ProviderPreset::parse(value).ok())
        .unwrap_or(ProviderPreset::Custom)
        .spec()
}

/// Model catalog source declared by a preset. Stamped into the runtime
/// `ProviderModelSource` when an instance is created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelSourceSpec {
    Static,
    OpenAiCompatible(&'static str),
    BaiduOneApi,
}

impl ModelSourceSpec {
    fn stamp(self) -> ProviderModelSource {
        match self {
            Self::Static => ProviderModelSource::Static,
            Self::OpenAiCompatible(path) => ProviderModelSource::OpenAiCompatible {
                path: path.to_owned(),
            },
            Self::BaiduOneApi => ProviderModelSource::BaiduOneApi,
        }
    }
}

/// How a preset obtains its upstream credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// The user pastes an API key.
    ApiKey,
    /// Browser OAuth or a token another app already stored on this machine.
    LocalOauth,
    /// A session signed in by the vendor's own desktop/CLI app.
    LocalSession,
    /// AWS access key pair or Bedrock API key.
    #[serde(rename = "aws_sigv4")]
    AwsSigV4,
}

/// Extra quota sign-in the preset needs beyond its API key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuotaLogin {
    None,
    Username,
    Credentials,
}

/// Static knowledge for one provider preset.
pub struct ProviderSpec {
    pub preset: ProviderPreset,
    pub auth_mode: AuthMode,
    /// Page where the user creates or manages the credential.
    pub credential_url: Option<&'static str>,
    pub quota_login: QuotaLogin,
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    /// Icon asset id; each UI maps it onto its bundled art.
    pub icon: &'static str,
    pub website_url: Option<&'static str>,
    pub protocol: ProviderProtocol,
    pub base_url: &'static str,
    pub api_path: &'static str,
    pub anthropic_version: Option<&'static str>,
    pub model_source: ModelSourceSpec,
    /// models.dev provider id used to fill fields the provider's own catalog
    /// does not declare (id-only model lists, missing limits).
    pub models_dev_provider: Option<&'static str>,
    pub quota_url: Option<&'static str>,
    pub quota_currency: Option<&'static str>,
    pub quota_parser: ProviderQuotaParser,
    /// The provider's model catalog states each model's real capabilities, so
    /// the gateway trusts it and never sends paid probe requests.
    pub declares_model_capabilities: bool,
    /// Managed authentication bridge provisioned during `setup` when the preset
    /// uses a local auth carrier (e.g. `"ducx_loopback"`).
    pub default_managed_auth_bridge: Option<&'static str>,
    /// Catalog seeded at creation so a new provider routes before the first
    /// successful model refresh.
    seed_models: fn() -> Vec<ProviderModel>,
    request_policy: fn() -> ProviderRequestPolicy,
}

impl ProviderSpec {
    pub fn create(&self, id: impl Into<String>, api_key: impl Into<String>) -> ProviderDefinition {
        let cached_models = (self.seed_models)();
        let selected_models = cached_models.iter().map(|model| model.id.clone()).collect();
        ProviderDefinition {
            id: id.into(),
            display_name: self.display_name.to_owned(),
            enabled: true,
            auxiliary_model_upstream: false,
            auto_review_model: None,
            codex_thread_title_model: None,
            preset_id: Some(self.id.to_owned()),
            protocol: self.protocol,
            base_url: self.base_url.to_owned(),
            website_url: self.website_url.map(str::to_owned),
            api_path: self.api_path.to_owned(),
            model_source: self.model_source.stamp(),
            auth: ProviderAuthConfig {
                header: ProviderAuthHeader::AuthorizationBearer,
                api_key: api_key.into(),
                aws_sigv4: None,
            },
            oauth: None,
            model_selection: ModelSelectionMode::Selected,
            anthropic_version: self.anthropic_version.map(str::to_owned),
            anthropic_beta: None,
            quota_url: self.quota_url.map(str::to_owned),
            quota_username: None,
            quota_workspace_id: None,
            quota_auth_cookie: None,
            quota_currency: self.quota_currency.map(str::to_owned),
            quota_parser: self.quota_parser,
            request_policy: (self.request_policy)(),
            selected_models,
            model_order: Default::default(),
            new_models: Vec::new(),
            cached_models,
            model_context_overrides: Default::default(),
            models_refreshed_at_ms: None,
            models_refresh_error: None,
            discovered_credential: None,
            model_refresh: None,
            cache_warmup: None,
            quota_warmup: None,
            native_plugin_id: None,
        }
    }
}

static SPECS: [ProviderSpec; 14] = [
    ProviderSpec {
        preset: ProviderPreset::RemoteMixin,
        auth_mode: AuthMode::ApiKey,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: super::remote::PRESET_ID,
        display_name: "Remote Mixin",
        description: "Connect with a one-time Mixin link to use another gateway's models and quotas",
        icon: "mixin",
        website_url: None,
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "",
        api_path: "/v1/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/v1/models"),
        models_dev_provider: None,
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: || ProviderRequestPolicy {
            session_affinity_header: Some(super::SESSION_HEADER.to_owned()),
            ..ProviderRequestPolicy::default()
        },
    },
    ProviderSpec {
        preset: ProviderPreset::Custom,
        auth_mode: AuthMode::ApiKey,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "custom",
        display_name: "Custom",
        description: "Any OpenAI Responses, Anthropic Messages, or Chat Completions compatible endpoint",
        icon: "custom",
        website_url: None,
        // Prefer native Responses. Live probing may replace this when the site
        // only exposes Messages or Chat Completions.
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "",
        api_path: "/v1/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/v1/models"),
        models_dev_provider: None,
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: false,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::OpenAi,
        auth_mode: AuthMode::LocalOauth,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "openai",
        display_name: "ChatGPT OAuth",
        description: "Official OpenAI account with browser OAuth",
        icon: "openai",
        website_url: Some("https://chatgpt.com"),
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "https://chatgpt.com/backend-api/codex",
        api_path: "/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::Static,
        models_dev_provider: None,
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::ChatGptApi,
        auth_mode: AuthMode::LocalOauth,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "chatgpt-api",
        display_name: "ChatGPT API",
        description: "OpenAI Responses API with OAuth",
        icon: "openai",
        website_url: Some("https://platform.openai.com"),
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "https://api.openai.com/v1",
        api_path: "/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/models"),
        models_dev_provider: Some("openai"),
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: false,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::GeminiCli,
        auth_mode: AuthMode::LocalOauth,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "gemini-cli",
        display_name: "Gemini CLI",
        description: "Gemini Code Assist with Google OAuth",
        icon: "gemini",
        website_url: Some("https://geminicli.com"),
        protocol: ProviderProtocol::GoogleGemini,
        base_url: "https://cloudcode-pa.googleapis.com",
        api_path: "/v1internal:streamGenerateContent",
        anthropic_version: None,
        model_source: ModelSourceSpec::Static,
        models_dev_provider: Some("google"),
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::Copilot,
        auth_mode: AuthMode::LocalOauth,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "copilot",
        display_name: "GitHub Copilot",
        description: "GitHub Copilot with device-code OAuth",
        icon: "copilot",
        website_url: Some("https://github.com/features/copilot"),
        protocol: ProviderProtocol::OpenAiChat,
        base_url: "https://api.githubcopilot.com",
        api_path: "/chat/completions",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/models"),
        models_dev_provider: Some("github-copilot"),
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::Agy,
        auth_mode: AuthMode::LocalOauth,
        credential_url: None,
        quota_login: QuotaLogin::None,
        id: "agy",
        display_name: "Google Antigravity (agy)",
        description: "Personal Google Antigravity with CLI conversation resume and account-scoped model discovery",
        icon: "agy",
        website_url: Some("https://antigravity.google"),
        protocol: ProviderProtocol::GoogleGemini,
        base_url: "https://daily-cloudcode-pa.googleapis.com",
        api_path: "/v1internal:streamGenerateContent",
        anthropic_version: None,
        model_source: ModelSourceSpec::Static,
        models_dev_provider: Some("google"),
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::Kiro,
        auth_mode: AuthMode::LocalSession,
        credential_url: Some("https://kiro.dev"),
        quota_login: QuotaLogin::None,
        id: "kiro",
        display_name: "Kiro",
        description: "Kiro account with native streaming and model discovery",
        icon: "kiro",
        website_url: Some("https://kiro.dev"),
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: "https://runtime.us-east-1.kiro.dev",
        api_path: "/",
        anthropic_version: None,
        model_source: ModelSourceSpec::Static,
        models_dev_provider: None,
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::BaiduOneApi,
        auth_mode: AuthMode::ApiKey,
        credential_url: Some("https://oneapi-comate.baidu-int.com/token"),
        quota_login: QuotaLogin::Username,
        id: "baidu-oneapi",
        display_name: "Baidu OneAPI",
        description: "Baidu internal OneAPI with managed DUCX authentication",
        icon: "baidu",
        website_url: None,
        // Baidu keeps Messages as the default transport; GPT models switch to
        // Responses at request time.
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: "https://oneapi-comate.baidu-int.com",
        api_path: "/v1/messages",
        anthropic_version: Some("2023-06-01"),
        model_source: ModelSourceSpec::BaiduOneApi,
        models_dev_provider: None,
        quota_url: Some("https://oneapi-comate.baidu-int.com/openapi/v3/user/quota"),
        quota_currency: Some("CNY"),
        quota_parser: ProviderQuotaParser::BaiduOneApi,
        declares_model_capabilities: true,
        default_managed_auth_bridge: Some("ducx_loopback"),
        seed_models: Vec::new,
        request_policy: baidu_request_policy,
    },
    ProviderSpec {
        preset: ProviderPreset::OpenRouter,
        auth_mode: AuthMode::ApiKey,
        credential_url: Some("https://openrouter.ai/settings/keys"),
        quota_login: QuotaLogin::None,
        id: "openrouter",
        display_name: "OpenRouter",
        description: "OpenRouter multi-model router",
        icon: "openrouter",
        website_url: None,
        protocol: ProviderProtocol::OpenAiChat,
        base_url: "https://openrouter.ai/api",
        api_path: "/v1/chat/completions",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/v1/models"),
        models_dev_provider: None,
        quota_url: Some("https://openrouter.ai/api/v1/credits"),
        quota_currency: Some("USD"),
        quota_parser: ProviderQuotaParser::OpenRouter,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::DeepSeek,
        auth_mode: AuthMode::ApiKey,
        credential_url: Some("https://platform.deepseek.com/api_keys"),
        quota_login: QuotaLogin::None,
        id: "deepseek",
        display_name: "DeepSeek",
        description: "DeepSeek official API",
        icon: "deepseek",
        website_url: None,
        // DeepSeek's Responses endpoint keeps native reasoning and the Codex
        // tool shapes; its chat-completions endpoint drops both.
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "https://api.deepseek.com",
        api_path: "/v1/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/models"),
        models_dev_provider: Some("deepseek"),
        quota_url: Some("https://api.deepseek.com/user/balance"),
        quota_currency: None,
        quota_parser: ProviderQuotaParser::DeepSeek,
        declares_model_capabilities: false,
        default_managed_auth_bridge: None,
        seed_models: Vec::new,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::OpenCodeGo,
        auth_mode: AuthMode::ApiKey,
        credential_url: Some("https://opencode.ai/go"),
        quota_login: QuotaLogin::None,
        id: OPEN_CODE_GO_PRESET_ID,
        display_name: "OpenCode Go",
        description: "OpenCode Go subscription models",
        icon: "opencode",
        website_url: None,
        // OpenCode Go's chat-completions compatibility endpoint rejects image
        // inputs; the native Responses endpoint is required for vision models.
        protocol: ProviderProtocol::OpenAiResponses,
        base_url: "https://opencode.ai/zen/go",
        api_path: "/v1/responses",
        anthropic_version: None,
        model_source: ModelSourceSpec::OpenAiCompatible("/v1/models"),
        models_dev_provider: Some(OPEN_CODE_GO_PRESET_ID),
        quota_url: None,
        quota_currency: Some("USD"),
        quota_parser: ProviderQuotaParser::OpenCodeGo,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: open_code_go_seed_models,
        request_policy: || ProviderRequestPolicy {
            session_affinity_header: Some(super::OPENCODE_SESSION_HEADER.to_owned()),
            ..ProviderRequestPolicy::default()
        },
    },
    ProviderSpec {
        preset: ProviderPreset::AwsBedrock,
        auth_mode: AuthMode::AwsSigV4,
        credential_url: Some("https://aws.amazon.com/bedrock/"),
        quota_login: QuotaLogin::None,
        id: AWS_BEDROCK_PRESET_ID,
        display_name: "Amazon Bedrock (Mantle)",
        description: "Amazon Bedrock Mantle with a Bedrock API key",
        icon: "aws",
        website_url: Some("https://aws.amazon.com/bedrock/"),
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: AWS_BEDROCK_MANTLE_BASE_URL,
        api_path: "/v1/messages",
        anthropic_version: Some("2023-06-01"),
        model_source: ModelSourceSpec::Static,
        models_dev_provider: Some("amazon-bedrock"),
        quota_url: None,
        quota_currency: Some("USD"),
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: false,
        default_managed_auth_bridge: None,
        seed_models: bedrock_seed_models,
        request_policy: ProviderRequestPolicy::default,
    },
    ProviderSpec {
        preset: ProviderPreset::ClaudeCode,
        auth_mode: AuthMode::LocalSession,
        credential_url: Some("https://claude.com/claude-code"),
        quota_login: QuotaLogin::None,
        id: CLAUDE_CODE_PRESET_ID,
        display_name: "ClaudeCode",
        description: "Claude Code subscription; requests run through the official client",
        icon: "claude",
        website_url: Some("https://claude.com/claude-code"),
        // The gateway converts to Messages; the transport hands that request
        // to the local `claude` process instead of an HTTP endpoint.
        protocol: ProviderProtocol::AnthropicMessages,
        base_url: "https://api.anthropic.com",
        api_path: "/v1/messages",
        anthropic_version: None,
        model_source: ModelSourceSpec::Static,
        models_dev_provider: Some("anthropic"),
        quota_url: None,
        quota_currency: None,
        quota_parser: ProviderQuotaParser::Generic,
        declares_model_capabilities: true,
        default_managed_auth_bridge: None,
        seed_models: claude_code_seed_models,
        request_policy: ProviderRequestPolicy::default,
    },
];

/// Models a new Claude Code provider starts with; the first refresh replaces
/// them with what the signed-in CLI reports.
fn claude_code_seed_models() -> Vec<ProviderModel> {
    [
        ("claude-fable-5-2", "Claude Fable 5.2"),
        ("claude-opus-5-5", "Claude Opus 5.5"),
        ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
        ("claude-haiku-5-5", "Claude Haiku 5.5"),
    ]
    .into_iter()
    .map(|(id, name)| claude_code_model(id, name))
    .collect()
}

/// A model the Claude Code CLI accepts through `--model`.
pub(super) fn claude_code_model(id: &str, name: &str) -> ProviderModel {
    ProviderModel {
        id: id.to_owned(),
        display_name: Some(name.to_owned()),
        context_window: Some(CLAUDE_CODE_CONTEXT_WINDOW),
        supports_image: Some(true),
        supports_thinking: Some(true),
        supports_web_search: Some(false),
        supports_tool_search: Some(false),
        supports_function_tools: Some(true),
        ..ProviderModel::default()
    }
}

/// Claude Code compacts its own session; Codex only needs a window that keeps
/// a respawned transcript within the subscription models' standard limit.
const CLAUDE_CODE_CONTEXT_WINDOW: u64 = 200_000;

fn baidu_request_policy() -> ProviderRequestPolicy {
    ProviderRequestPolicy {
        session_affinity_header: Some("x-hash-key".to_owned()),
        mcp_bridge_for_fable: true,
        ..ProviderRequestPolicy::default()
    }
}

// Keep a seed catalog so a new subscription is usable before the first
// successful /v1/models refresh. The list mirrors CC Switch's OpenCode Go
// Codex preset; a live refresh may replace it later.
fn open_code_go_seed_models() -> Vec<ProviderModel> {
    vec![
        seed_model("glm-5.2", "GLM 5.2", Some(204_800)),
        seed_model("glm-5.1", "GLM 5.1", Some(204_800)),
        seed_model("kimi-k2.7-code", "Kimi K2.7 Code", Some(262_144)),
        seed_model("deepseek-v4-pro", "DeepSeek V4 Pro", None),
        seed_model("deepseek-v4-flash", "DeepSeek V4 Flash", None),
        seed_model("mimo-v2.5-pro", "MiMo V2.5 Pro", Some(1_048_576)),
    ]
}

fn bedrock_seed_models() -> Vec<ProviderModel> {
    vec![
        bedrock_seed_model("anthropic.claude-sonnet-5", "Claude Sonnet 5", 1_000_000),
        bedrock_seed_model("anthropic.claude-opus-4-8", "Claude Opus 4.8", 1_000_000),
        bedrock_seed_model("anthropic.claude-haiku-4-5", "Claude Haiku 4.5", 200_000),
    ]
}

fn seed_model(id: &str, display_name: &str, context_window: Option<u64>) -> ProviderModel {
    ProviderModel {
        id: id.to_owned(),
        display_name: Some(display_name.to_owned()),
        context_window,
        ..ProviderModel::default()
    }
}

fn bedrock_seed_model(id: &str, display_name: &str, context_window: u64) -> ProviderModel {
    ProviderModel {
        supports_image: Some(true),
        supports_thinking: Some(true),
        supports_web_search: Some(false),
        supports_tool_search: Some(false),
        supports_function_tools: Some(true),
        ..seed_model(id, display_name, Some(context_window))
    }
}

pub fn aws_bedrock_aksk_provider(
    id: impl Into<String>,
    access_key_id: impl Into<String>,
    secret_access_key: impl Into<String>,
    session_token: Option<String>,
    region: impl Into<String>,
) -> ProviderDefinition {
    let region = region.into();
    let mut provider = ProviderPreset::AwsBedrock.create(id, "");
    provider.display_name = "Amazon Bedrock (AK/SK)".to_owned();
    provider.base_url = aws_bedrock_runtime_base_url(&region);
    provider.auth.aws_sigv4 = Some(AwsSigV4AuthConfig {
        access_key_id: access_key_id.into(),
        secret_access_key: secret_access_key.into(),
        session_token,
        region,
        service: AWS_BEDROCK_RUNTIME_SERVICE.to_owned(),
    });
    provider.model_source = ProviderModelSource::AwsBedrock;
    provider
}
