use std::sync::Arc;

use super::*;
use crate::clients::claude_desktop::{route_id, route_model};
use crate::gateway_access::GatewayClient;

async fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), GatewayError> {
    super::auth::check_gateway_auth(state, headers).await?;
    if cfg!(feature = "client-auth")
        && state.config.gateway_client_keys.authenticate(headers)
            != Some(GatewayClient::ClaudeDesktop)
    {
        return Err(GatewayError::Unauthorized);
    }
    Ok(())
}

pub(super) async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    check_auth(&state, &headers).await?;
    let mut body = super::request_body::parse_json(body).await?;
    let route = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::BadRequest("missing Desktop model route".to_owned()))?;
    let model = route_model(route)
        .map_err(|_| GatewayError::BadRequest("invalid Claude Desktop model route".to_owned()))?;
    // Desktop saves an encoded catalog ID. A stale ID must not be rebound
    // to a different provider offering a matching native model name.
    let route = state.gateway.resolve_model_route(&model).await?;
    body["model"] = json!(model);
    super::messages_http::messages_body(state, headers, body, &model, route).await
}

pub(super) async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_auth(&state, &headers).await?;
    let models = model_catalog(&state).await?;
    Ok(Json(json!({"data": models, "has_more": false})).into_response())
}

pub(super) async fn model(
    State(state): State<AppState>,
    Path(requested): Path<String>,
    headers: HeaderMap,
) -> Result<Response, GatewayError> {
    check_auth(&state, &headers).await?;
    let models = model_catalog(&state).await?;
    match models.into_iter().find(|model| model["id"] == requested) {
        Some(model) => Ok(Json(model).into_response()),
        None => Ok((StatusCode::NOT_FOUND, Json(json!({
            "type": "error", "error": {"type":"not_found_error", "message":"unknown Desktop model route"}
        }))).into_response()),
    }
}

async fn model_catalog(state: &AppState) -> Result<Vec<Value>, GatewayError> {
    let mut models = state
        .fetch_models()
        .await?
        .into_iter()
        .map(|model| {
            model_info(
                &model.id,
                model.display_name.as_deref().unwrap_or(&model.id),
            )
        })
        .collect::<Vec<_>>();
    // Mirror the routing predicate: only advertise official IDs when the bound
    // default account can actually serve them. A bare auth.json in API-key mode
    // cannot, and advertising it makes Desktop offer models the gateway then
    // rejects.
    let config = Arc::clone(&state.config);
    // IDs, not the fetched directory: a selected model must be offered even
    // before the first catalog refresh, because the route already accepts it.
    let official = tokio::task::spawn_blocking(move || {
        crate::catalog::official_models::selected_official_model_ids(&config)
    })
    .await
    .map_err(|error| anyhow::anyhow!("official catalog loader failed: {error}"))??;
    for official_id in official {
        let model = model_info(&official_id, &official_id);
        if !models.iter().any(|listed| listed["id"] == model["id"]) {
            models.push(model);
        }
    }
    Ok(models)
}

fn model_info(id: &str, label: &str) -> Value {
    json!({
        "id": route_id(id), "display_name": label,
        "type": "model", "created_at": "2024-01-01T00:00:00Z",
    })
}
