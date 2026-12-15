//! Pure domain contracts, manifest validation, and streaming redaction FSM
//! for Mixin native plugins.

pub mod contract;
pub mod extensions;
pub mod manifest;
pub mod negotiation;
pub mod redaction;

pub use contract::{
    ActionExecutionResult, HealthRecord, HealthStatus, InstalledPluginSummary, MarketEntry,
    MarketIndex, NativePluginStatus, PluginConfigView, PluginModelEntry, PreparedUpstreamRequest,
    QuotaWindowRow, RenderedAgentPatches, TurnTelemetry, UiBadge, UiBlock, UiKeyValue,
    UiProgressItem, UiStatCard, UiTone, UiView,
};
pub use manifest::{
    AgentConfigFormat, AgentConfigRoot, AgentFieldPatchSpec, AgentFilePatchSpec,
    AgentTemplateCapability, DeclarativeSpec, HealthObserverSpec, HookStage, MANIFEST_FILE_NAME,
    MANIFEST_SCHEMA_VERSION, ParamOverrideSpec, PluginCapabilities, PluginKind, PluginManifest,
    PluginPermissions, PluginRuntimeKind, ProbeCapability, ProviderCapability, RedactionAction,
    RedactionRuleSpec, RuntimeSpec, SecretAccess, SettingField, SettingFieldKind, SettingOption,
    StreamFilterSpec, UiActionSpec, UiSlot, UiSpec, is_protected_home_entry,
    validate_agent_file_patch, validate_agent_launch_env, validate_plugin_id,
    validate_relative_plugin_path, validate_setting_key,
};
pub use redaction::{
    CompiledRedactionRule, RedactionOutcome, RedactionSession, StreamRestoreFsm, ThinkTagStripper,
    redact_request_body,
};
