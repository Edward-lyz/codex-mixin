//! Client-side tool discovery is selected before a request is routed. Both the
//! live catalog and a managed catalog restored from disk need the same evidence.

use std::collections::HashSet;

use crate::config::{FusionMode, GatewayConfig, OFFICIAL_MODEL_PREFIX};
use crate::provider::{ProviderRegistry, catalog_model_slug, unflatten_model_id};

#[derive(Default)]
pub(super) struct ClientSearchMembers {
    slugs: HashSet<String>,
    official: HashSet<String>,
}

impl ClientSearchMembers {
    pub(super) fn insert(&mut self, config: &GatewayConfig, slug: &str, provider: &str) {
        if config
            .default_openai_provider()
            .is_some_and(|p| p.id == provider)
            && let Some(id) = slug
                .strip_suffix(provider)
                .and_then(|id| id.strip_suffix('-'))
        {
            self.official.insert(id.to_ascii_lowercase());
        }
        self.slugs.insert(slug.to_owned());
    }

    pub(super) fn from_config(config: &GatewayConfig) -> anyhow::Result<Self> {
        let mut members = Self::default();
        if config.fusion_profiles.is_empty()
            && config.failover_routes.iter().all(|r| r.id.is_none())
        {
            return Ok(members);
        }
        // Use the same effective endpoint and bridge policy as the serving
        // registry. Constructing a registry does not start any gateway tasks.
        let registry = ProviderRegistry::new(config.providers.clone())?;
        for provider in registry
            .providers()
            .iter()
            .filter(|p| p.definition().enabled)
        {
            for model in &provider.definition().cached_models {
                if model.supports_tool_search != Some(true)
                    && !provider.bridges_client_search(model)
                {
                    continue;
                }
                let slug = catalog_model_slug(&model.id, provider.id());
                if registry.resolve(&slug).is_some() {
                    members.insert(config, &slug, provider.id());
                }
            }
        }
        if let Some(default) = config.default_openai_provider()
            && default.is_default_account_binding()
        {
            // As in the serving registry, an explicitly cached entry takes
            // precedence over metadata added from the selected account list.
            let cached: std::collections::HashMap<_, _> = default
                .cached_models
                .iter()
                .map(|model| (model.id.as_str(), model.supports_tool_search))
                .collect();
            for model in super::official_models::selected_official_models(config)? {
                if cached
                    .get(model.id.as_str())
                    .copied()
                    .unwrap_or(model.supports_tool_search)
                    == Some(true)
                {
                    members.insert(
                        config,
                        &catalog_model_slug(&model.id, &default.id),
                        &default.id,
                    );
                }
            }
        }
        Ok(members)
    }

    pub(super) fn supports_route(&self, config: &GatewayConfig, slug: &str) -> bool {
        let Some(members) = config.route_primary_member_models(slug) else {
            return false;
        };
        self.supports_members(config.route_fusion_profile(slug).map(|p| p.mode), &members)
    }

    pub(super) fn supports_members(&self, mode: Option<FusionMode>, members: &[String]) -> bool {
        matches!(mode, None | Some(FusionMode::TimeRotation))
            && !members.is_empty()
            && members.iter().all(|member| {
                if let Some(id) = member.strip_prefix(OFFICIAL_MODEL_PREFIX) {
                    return self.official.contains(&id.to_ascii_lowercase());
                }
                let decoded = unflatten_model_id(member);
                self.slugs.contains(decoded.as_deref().unwrap_or(member))
            })
    }
}
