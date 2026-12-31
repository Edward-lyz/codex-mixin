use serde_json::Value;

use super::ResolvedModelRoute;
use crate::error::GatewayError;
use crate::gateway::UpstreamRouting;
use crate::upstream::BoundResponsesEndpoint;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpstreamTarget {
    pub(crate) catalog_slug: String,
    pub(crate) provider_id: String,
    pub(crate) upstream_model_id: String,
    pub(crate) routing: Option<UpstreamRouting>,
    pub(crate) native_responses: Option<Box<BoundResponsesEndpoint>>,
    pub(crate) failover_entry: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct RequestPlan {
    pub(crate) target: UpstreamTarget,
    pub(crate) body: Value,
    pub(crate) downstream_model: Option<String>,
    pub(crate) live_catalog: Option<crate::context::client_tools::LiveCatalog>,
    pub(crate) native_messages: Option<(crate::anthropic::MessageRequest, Value)>,
}

impl RequestPlan {
    pub(crate) fn from_route(
        route: ResolvedModelRoute,
        body: Value,
        routing: Option<UpstreamRouting>,
        downstream_model: Option<String>,
    ) -> Result<Self, GatewayError> {
        require_streaming(&body)?;
        let target = match route {
            ResolvedModelRoute::Provider {
                catalog_slug,
                provider_id,
                upstream_model_id,
                native_responses,
                failover_entry,
            } => UpstreamTarget {
                catalog_slug,
                provider_id,
                upstream_model_id,
                routing,
                native_responses,
                failover_entry,
            },
            ResolvedModelRoute::Fusion { profile_id } => {
                return Err(GatewayError::BadRequest(format!(
                    "fusion profile {profile_id} requires orchestration"
                )));
            }
        };
        Ok(Self {
            target,
            body,
            downstream_model,
            native_messages: None,
            live_catalog: None,
        })
    }

    pub(crate) fn provider(
        catalog_slug: String,
        provider_id: String,
        upstream_model_id: String,
        body: Value,
        routing: Option<UpstreamRouting>,
        downstream_model: Option<String>,
    ) -> Result<Self, GatewayError> {
        require_streaming(&body)?;
        Ok(Self {
            target: UpstreamTarget {
                catalog_slug,
                provider_id,
                upstream_model_id,
                routing,
                native_responses: None,
                failover_entry: None,
            },
            body,
            downstream_model,
            native_messages: None,
            live_catalog: None,
        })
    }
}

fn require_streaming(body: &Value) -> Result<(), GatewayError> {
    if body.get("stream").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(GatewayError::BadRequest(
            "Codex gateway currently requires stream=true".to_owned(),
        ))
    }
}
