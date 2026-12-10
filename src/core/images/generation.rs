use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

const ROUTE_MARKER_START: &str = "\n\n<!-- codex-mixin-image-route:";
const ROUTE_MARKER_END: &str = " -->";
const ROUTE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub(crate) struct ImageRouteRegistry {
    routes: Arc<Mutex<HashMap<String, ImageRoute>>>,
    owner_epochs: Arc<HashMap<String, Uuid>>,
    generation: Uuid,
    provider_id: Option<String>,
}

#[derive(Clone)]
struct ImageRoute {
    provider_id: Option<String>,
    epoch: Uuid,
    expires_at: Instant,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedImageRoute {
    pub(crate) clean_prompt: String,
    pub(crate) provider_id: Option<String>,
}

impl Default for ImageRouteRegistry {
    fn default() -> Self {
        Self {
            routes: Arc::default(),
            owner_epochs: Arc::default(),
            generation: Uuid::new_v4(),
            provider_id: None,
        }
    }
}

impl ImageRouteRegistry {
    fn epoch(&self, provider: Option<&str>) -> Uuid {
        provider
            .and_then(|id| self.owner_epochs.get(id))
            .copied()
            .unwrap_or(self.generation)
    }

    /// Keep the shared table so markers issued late by an old stream remain
    /// visible, but never resolve them against a new or unverified binding.
    pub(crate) fn for_unchanged_providers(
        &self,
        unchanged: &std::collections::HashSet<String>,
    ) -> Self {
        Self {
            routes: self.routes.clone(),
            owner_epochs: Arc::new(
                unchanged
                    .iter()
                    .map(|id| (id.clone(), self.epoch(Some(id))))
                    .collect(),
            ),
            generation: Uuid::new_v4(),
            provider_id: None,
        }
    }

    pub(crate) fn for_provider(&self, provider_id: &str) -> Self {
        Self {
            provider_id: Some(provider_id.to_owned()),
            ..self.clone()
        }
    }

    pub(crate) fn mark_arguments(&self, arguments: &str) -> Result<String, String> {
        let mut arguments: Value = serde_json::from_str(arguments)
            .map_err(|error| format!("imagegen arguments are not valid JSON: {error}"))?;
        let prompt = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !prompt.trim().is_empty())
            .ok_or_else(|| "imagegen arguments must contain a non-empty prompt".to_owned())?;
        match arguments.get("referenced_image_paths") {
            None | Some(Value::Null) => {}
            Some(Value::Array(paths)) if paths.is_empty() => {}
            Some(Value::Array(_)) => {
                return Err(
                    "the configured upstream supports image generation but not Codex image editing"
                        .to_owned(),
                );
            }
            Some(_) => {
                return Err("imagegen referenced_image_paths must be an array".to_owned());
            }
        }
        match arguments.get("num_last_images_to_include") {
            None | Some(Value::Null) => {}
            Some(count) if count.as_u64() == Some(0) => {}
            Some(count) if count.as_u64().is_some() => {
                return Err(
                    "the configured upstream supports image generation but not Codex image editing"
                        .to_owned(),
                );
            }
            Some(_) => {
                return Err(
                    "imagegen num_last_images_to_include must be a non-negative integer".to_owned(),
                );
            }
        }

        let route_id = Uuid::new_v4().simple().to_string();
        arguments["prompt"] = Value::String(format!(
            "{prompt}{ROUTE_MARKER_START}{route_id}{ROUTE_MARKER_END}"
        ));
        let encoded = serde_json::to_string(&arguments)
            .map_err(|error| format!("encode routed imagegen arguments: {error}"))?;
        let now = Instant::now();
        let mut routes = self
            .routes
            .lock()
            .map_err(|_| "image route registry lock poisoned".to_owned())?;
        routes.retain(|_, route| route.expires_at > now);
        routes.insert(
            route_id,
            ImageRoute {
                provider_id: self.provider_id.clone(),
                epoch: self.epoch(self.provider_id.as_deref()),
                expires_at: now + ROUTE_TTL,
            },
        );
        Ok(encoded)
    }

    pub(crate) fn resolve_prompt(
        &self,
        prompt: &str,
    ) -> Result<Option<ResolvedImageRoute>, String> {
        let Some((clean_prompt, marker)) = prompt.rsplit_once(ROUTE_MARKER_START) else {
            if prompt.contains("codex-mixin-image-route:") {
                return Err("malformed codex-mixin image route marker".to_owned());
            }
            return Ok(None);
        };
        let route_id = marker
            .strip_suffix(ROUTE_MARKER_END)
            .filter(|route_id| {
                route_id.len() == 32 && route_id.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .ok_or_else(|| "malformed codex-mixin image route marker".to_owned())?;
        let now = Instant::now();
        let mut routes = self
            .routes
            .lock()
            .map_err(|_| "image route registry lock poisoned".to_owned())?;
        routes.retain(|_, route| route.expires_at > now);
        let route = routes
            .get(route_id)
            .filter(|route| route.epoch == self.epoch(route.provider_id.as_deref()))
            .ok_or_else(|| "unknown or expired codex-mixin image route marker".to_owned())?;
        Ok(Some(ResolvedImageRoute {
            clean_prompt: clean_prompt.to_owned(),
            provider_id: route.provider_id.clone(),
        }))
    }
}
