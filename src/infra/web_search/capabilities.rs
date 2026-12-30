use super::probe::{fetch_release_reference, probe_model};
use super::storage::{
    cache_lock, default_capability_path, read_snapshot, unix_seconds, write_snapshot,
};
use super::types::*;
use super::*;

impl WebSearchCapabilities {
    pub fn clear_default_cache() -> anyhow::Result<bool> {
        let path = default_capability_path();
        if !path.exists() {
            return Ok(false);
        }
        let _lock = cache_lock(&path)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
        }
    }

    pub(crate) fn invalidate_models(
        provider: &str,
        upstream_models: &HashSet<String>,
    ) -> anyhow::Result<()> {
        let path = default_capability_path();
        if upstream_models.is_empty() || !path.exists() {
            return Ok(());
        }
        let _lock = cache_lock(&path)?;
        let Some(mut snapshot) = read_snapshot(&path)? else {
            return Ok(());
        };
        let before = snapshot.models.len();
        snapshot.models.retain(|_, model| {
            model.provider_id != provider || !upstream_models.contains(&model.upstream_model)
        });
        if snapshot.models.len() != before {
            write_snapshot(&path, &snapshot)?;
        }
        Ok(())
    }

    pub(crate) async fn disk_stamp(&self) -> anyhow::Result<Option<(SystemTime, u64)>> {
        match tokio::fs::metadata(self.path.as_ref()).await {
            Ok(meta) => Ok(Some((meta.modified()?, meta.len()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn reload_catalog(
        &self,
        config: &GatewayConfig,
        raw_models: &[ModelInfo],
        providers: &ProviderRegistry,
    ) -> anyhow::Result<()> {
        let fresh = Self::load(self.path.as_ref().clone(), config)?;
        fresh.refresh_catalog(raw_models, providers)?;
        let next = std::mem::take(
            &mut *fresh
                .models
                .write()
                .map_err(|_| anyhow::anyhow!("web search cache poisoned"))?,
        );
        *self
            .models
            .write()
            .map_err(|_| anyhow::anyhow!("web search cache poisoned"))? = next;
        Ok(())
    }

    pub fn from_default_path(config: &GatewayConfig) -> anyhow::Result<Self> {
        Self::load(default_capability_path(), config)
    }

    pub fn load(path: PathBuf, config: &GatewayConfig) -> anyhow::Result<Self> {
        let upstream = UpstreamIdentity::from_config(config);
        let mut models = read_snapshot(&path)?
            .filter(|snapshot| snapshot.upstream == upstream)
            .map(|snapshot| snapshot.models)
            .unwrap_or_default();
        // Older probes stored an inconclusive observation as a negative verdict.
        models.retain(|_, capability| {
            !matches!(
                capability.evidence.as_str(),
                "no_search_evidence"
                    | "provider_protocol_has_no_anthropic_hosted_search"
                    | "upstream_rejected_tool_http_400"
                    | "upstream_rejected_tool_http_422"
                    | "resolved capability metadata"
                    | "provider_catalog"
            )
        });
        let resolved_at = unix_seconds()?;
        for provider in config
            .providers
            .iter()
            .chain(
                config
                    .default_openai_provider()
                    .filter(|default| !config.providers.iter().any(|p| p.id == default.id)),
            )
            .filter(|provider| provider.enabled)
        {
            let selected: HashSet<_> = provider
                .selected_models
                .iter()
                .map(String::as_str)
                .collect();
            for model in &provider.cached_models {
                if provider.model_selection != crate::provider::ModelSelectionMode::All
                    && !selected.contains(model.id.as_str())
                {
                    continue;
                }
                let Some(supported) = model.supports_web_search else {
                    continue;
                };
                let catalog_model = catalog_model_slug(&model.id, &provider.id);
                if !provider.declares_model_capabilities()
                    && models.get(&catalog_model).is_some_and(is_explicit_decision)
                {
                    continue;
                }
                models.insert(
                    catalog_model.clone(),
                    ModelWebSearchCapability {
                        model: catalog_model,
                        provider_id: provider.id.clone(),
                        upstream_model: model.id.clone(),
                        supported,
                        evidence: "resolved capability metadata".to_owned(),
                        error: None,
                        probed_at: resolved_at,
                    },
                );
            }
        }
        Ok(Self {
            path: Arc::new(path),
            upstream,
            models: Arc::new(RwLock::new(models)),
        })
    }

    pub fn supports_model(&self, model: &str) -> bool {
        self.models
            .read()
            .expect("web search capability lock poisoned")
            .get(model)
            .is_some_and(|capability| capability.supported)
    }

    pub fn annotate_models(&self, models: &mut [ModelInfo]) {
        let capabilities = self
            .models
            .read()
            .expect("web search capability lock poisoned");
        for model in models {
            if let Some(known) = capabilities.get(&model.id)
                && known.error.is_none()
                && (model.supports_web_search.is_none() || is_explicit_decision(known))
            {
                model.supports_web_search = Some(known.supported);
            }
        }
    }

    pub fn supported_model_ids(&self) -> HashSet<String> {
        self.models
            .read()
            .expect("web search capability lock poisoned")
            .values()
            .filter(|capability| capability.supported)
            .map(|capability| capability.model.clone())
            .collect()
    }

    pub fn results(&self) -> Vec<ModelWebSearchCapability> {
        self.models
            .read()
            .expect("web search capability lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// Reconcile the catalog and prune retired routes without contacting an upstream.
    pub fn refresh_catalog(
        &self,
        models: &[ModelInfo],
        providers: &ProviderRegistry,
    ) -> anyhow::Result<()> {
        self.record_catalog(
            models,
            &probe_model_targets(models, providers),
            unix_seconds()?,
        )?;
        Ok(())
    }

    fn record_catalog(
        &self,
        models: &[ModelInfo],
        model_targets: &[ProbeTarget],
        now: u64,
    ) -> anyhow::Result<HashSet<String>> {
        let current_models = model_targets
            .iter()
            .map(|(model, _, _)| model.clone())
            .collect::<HashSet<_>>();
        let declared_support = models
            .iter()
            .filter_map(|model| Some((model.id.as_str(), model.supports_web_search?)))
            .collect::<std::collections::HashMap<_, _>>();
        {
            let mut capabilities = self
                .models
                .write()
                .expect("web search capability lock poisoned");
            capabilities.retain(|model, _| current_models.contains(model));
            // A catalog-declared capability is recorded as-is, without a probe.
            for (model, provider, upstream_model) in model_targets {
                let Some(&supported) = declared_support.get(model.as_str()) else {
                    continue;
                };
                if !provider.definition().declares_model_capabilities()
                    || capabilities
                        .get(model)
                        .is_some_and(|known| known.supported == supported && known.error.is_none())
                {
                    continue;
                }
                capabilities.insert(
                    model.clone(),
                    ModelWebSearchCapability {
                        model: model.clone(),
                        provider_id: provider.id().to_owned(),
                        upstream_model: upstream_model.clone(),
                        supported,
                        evidence: "provider_catalog".to_owned(),
                        error: None,
                        probed_at: now,
                    },
                );
            }
        }
        Ok(current_models)
    }

    pub async fn probe_models(
        &self,
        models: &mut [ModelInfo],
        config: &GatewayConfig,
        providers: &ProviderRegistry,
        force: bool,
    ) -> anyhow::Result<WebSearchProbeSummary> {
        let now = unix_seconds()?;
        let model_targets = probe_model_targets(models, providers);
        let declared_models = models
            .iter()
            .filter(|model| model.supports_web_search.is_some())
            .map(|model| model.id.clone())
            .collect::<HashSet<_>>();
        let current_models = self.record_catalog(models, &model_targets, now)?;
        let candidates = {
            let capabilities = self
                .models
                .read()
                .expect("web search capability lock poisoned");
            let explicit_probe_models: HashSet<&str> = capabilities
                .iter()
                .filter(|(_, value)| is_explicit_decision(value))
                .map(|(key, _)| key.as_str())
                .collect();
            // `ModelInfo.supports_web_search` may already carry an earlier probe
            // cache annotation. Read catalog verdicts from the provider's cached
            // catalog (or from ModelInfo entries not filled by probe results).
            let catalog_declared_models: HashSet<&str> = model_targets
                .iter()
                .filter(|(model, provider, upstream_model)| {
                    provider
                        .definition()
                        .cached_models
                        .iter()
                        .find(|m| &m.id == upstream_model)
                        .is_some_and(|m| m.supports_web_search.is_some())
                        || (declared_models.contains(model.as_str())
                            && !explicit_probe_models.contains(model.as_str()))
                })
                .map(|(model, _, _)| model.as_str())
                .collect();
            model_targets
                .iter()
                // Probes are paid completions; models whose catalog declares a
                // boolean verdict are never probed, even when forced. Models
                // whose catalog leaves web search unknown (`supports_web_search`
                // unset, such as Baidu OneAPI's empty capability_set) are decided
                // by explicit probes, but only on adapters that speak plain
                // Anthropic Messages HTTP: Kiro and native plugins run their own
                // wire protocols despite an AnthropicMessages logical label.
                // Another protocol is never tested, even under --force.
                .filter(|(model, provider, upstream_model)| {
                    let definition = provider.definition();
                    let direct_messages = provider.endpoint_for_model(upstream_model).protocol
                        == ProviderProtocol::AnthropicMessages
                        && definition.preset_id.as_deref() != Some("kiro")
                        && definition.native_plugin_id.is_none();
                    !(definition.declares_model_capabilities()
                        && catalog_declared_models.contains(model.as_str()))
                        && direct_messages
                })
                .filter(|(model, _, _)| {
                    force
                        || (!declared_models.contains(model.as_str())
                            && !capabilities.contains_key(model))
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let attempted = candidates.len();
        let mut last_attempt = BTreeMap::new();
        if !candidates.is_empty() {
            let probe_results = run_model_probes(candidates, config, now).await?;

            for capability in &probe_results {
                if let Some(error) = &capability.error {
                    tracing::warn!(
                        model = capability.model,
                        error,
                        "web search capability probe failed"
                    );
                } else {
                    tracing::info!(
                        model = capability.model,
                        supported = capability.supported,
                        evidence = capability.evidence,
                        "web search capability probed"
                    );
                }
            }
            self.save_results(&probe_results)?;
            {
                let mut capabilities = self
                    .models
                    .write()
                    .expect("web search capability lock poisoned");
                for capability in probe_results {
                    last_attempt.insert(capability.model.clone(), capability.clone());
                    keep_best_evidence(&mut capabilities, capability);
                }
            }
        }

        self.annotate_models(models);
        // Report what the explicit attempt observed, including errors, even
        // when the effective catalog retains an earlier conclusive result.
        let mut reported = self
            .models
            .read()
            .expect("web search capability lock poisoned")
            .clone();
        reported.extend(last_attempt);
        let results = reported
            .into_values()
            .filter(|capability| current_models.contains(&capability.model))
            .collect::<Vec<_>>();
        Ok(WebSearchProbeSummary {
            attempted,
            cached: results.len().saturating_sub(attempted),
            supported: results
                .iter()
                .filter(|capability| capability.supported && capability.error.is_none())
                .count(),
            unsupported: results
                .iter()
                .filter(|capability| !capability.supported && capability.error.is_none())
                .count(),
            failed: results
                .iter()
                .filter(|capability| capability.error.is_some())
                .count(),
            results,
        })
    }

    fn save_results(&self, results: &[ModelWebSearchCapability]) -> anyhow::Result<()> {
        let _lock = cache_lock(self.path.as_ref())?;
        let mut snapshot = read_snapshot(self.path.as_ref())?
            .filter(|snapshot| snapshot.upstream == self.upstream)
            .unwrap_or_else(|| CapabilitySnapshot {
                version: CAPABILITY_FILE_VERSION,
                upstream: self.upstream.clone(),
                models: BTreeMap::new(),
            });
        for result in results {
            keep_best_evidence(&mut snapshot.models, result.clone());
        }
        write_snapshot(self.path.as_ref(), &snapshot)
    }
}

type ProbeTarget = (String, Arc<ProviderRuntime>, String);

fn is_explicit_decision(value: &ModelWebSearchCapability) -> bool {
    value.error.is_none()
        && !matches!(
            value.evidence.as_str(),
            "provider_catalog" | "resolved capability metadata"
        )
}

fn keep_best_evidence(
    models: &mut BTreeMap<String, ModelWebSearchCapability>,
    result: ModelWebSearchCapability,
) {
    if result.error.is_none()
        || models
            .get(&result.model)
            .is_none_or(|known| known.error.is_some())
    {
        models.insert(result.model.clone(), result);
    }
}

fn probe_model_targets(models: &[ModelInfo], providers: &ProviderRegistry) -> Vec<ProbeTarget> {
    let mut targets = models
        .iter()
        .filter_map(|model| {
            providers.resolve(&model.id).map(|resolved| {
                (
                    model.id.clone(),
                    Arc::new(resolved.provider.clone()),
                    resolved.upstream_model_id.to_owned(),
                )
            })
        })
        .collect::<Vec<_>>();
    targets.sort_by_key(|(model, _, _)| model.to_ascii_lowercase());
    targets.dedup_by(|left, right| left.0 == right.0);
    targets
}

async fn run_model_probes(
    candidates: Vec<ProbeTarget>,
    config: &GatewayConfig,
    now: u64,
) -> anyhow::Result<Vec<ModelWebSearchCapability>> {
    let client = crate::platform::proxy::auto_proxy(Client::builder()).build()?;
    let release_reference = if candidates
        .iter()
        .any(|(_, _, model)| model.to_ascii_lowercase().starts_with("gpt-"))
    {
        match fetch_release_reference(&client).await {
            Ok(reference) => Some(reference),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "flattened GPT web search results cannot be verified"
                );
                None
            }
        }
    } else {
        None
    };
    let web_search_tool_type = Arc::new(config.web_search_tool_type.clone());
    let client = Arc::new(client);
    Ok(stream::iter(
        candidates
            .into_iter()
            .map(|(model, provider, upstream_model)| {
                let client = Arc::clone(&client);
                let web_search_tool_type = Arc::clone(&web_search_tool_type);
                let release_reference = release_reference.clone();
                async move {
                    match probe_model(
                        &client,
                        &provider,
                        &upstream_model,
                        &web_search_tool_type,
                        release_reference.as_deref(),
                    )
                    .await
                    {
                        Ok((supported, evidence)) => ModelWebSearchCapability {
                            model,
                            provider_id: provider.id().to_owned(),
                            upstream_model,
                            supported,
                            evidence,
                            error: None,
                            probed_at: now,
                        },
                        Err(error) => ModelWebSearchCapability {
                            model,
                            provider_id: provider.id().to_owned(),
                            upstream_model,
                            supported: false,
                            evidence: "probe_failed".to_owned(),
                            error: Some(error.to_string()),
                            probed_at: now,
                        },
                    }
                }
            }),
    )
    .buffer_unordered(PROBE_CONCURRENCY)
    .collect::<Vec<_>>()
    .await)
}
