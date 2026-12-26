use crate::protocol::ResponseStream;

mod cache_shape;
mod cache_usage;
mod compaction;
mod context_loop;
mod executor;
mod failover;
mod output_limit;
mod plan;
mod plugin_context;
mod provider;
mod quota_warmup;
mod responses;
mod router;
mod system_prompt;
mod warmup;
pub(crate) mod web_rounds;

pub(crate) use cache_shape::{
    CacheShape, CacheShapeTracker, FailedTurn, PrefixObservation, UpstreamCacheObserver,
    observe_upstream_cache_usage, record_provider_prefix,
};
pub(crate) use cache_usage::{
    DailyTokenUsage, ProviderTokenUsage, TokenUsageAggregator, usage_client,
};
pub(crate) use compaction::prepare_compaction_replay;
pub(crate) use context_loop::{
    ContextBody, FusionContextTurn, context_input, explicit_context_session,
};
pub(crate) use executor::GatewayExecutor;
pub(crate) use plan::{RequestPlan, UpstreamTarget};
pub(crate) use plugin_context::ClientProtocol;
pub(crate) use provider::{
    ProviderResponseRequest, stream_provider_response, upstream_failure_reason,
};
pub(crate) use responses::{
    StreamedResponseOutput, collect_response_stream, collect_responses_json,
    map_openai_responses_sse,
};
pub(crate) use router::{
    AUTO_REVIEW_MODEL_SLUG, ModelRouter, ResolvedModelRoute, stable_session_routing,
};
pub(crate) use system_prompt::{
    INTERNAL_INSTRUCTIONS_FIELD, INTERNAL_SYSTEM_MARKER, internal_message,
};
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpstreamRouting {
    pub session_id: String,
    pub hash_key: String,
    pub context_hash_key: String,
    /// True when the gateway derived the session from the conversation text
    /// because the client sent no session identity.
    pub derived: bool,
}
