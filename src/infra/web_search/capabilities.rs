use super::probe::{fetch_release_reference, probe_model};
use super::storage::{default_capability_path, unix_seconds};
use super::types::*;
use super::*;

impl WebSearchCapabilities {
    pub fn clear_default_cache() -> anyhow::Result<bool> {
        let path = default_capability_path();
        if !path.exists() {
            return Ok(false);
        }
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        Ok(true)
    }

    pub fn from_default_path(config: &GatewayConfig) -> anyhow::Result<Self> {
        Self::load(default_capability_path(), config)
    }

    pub fn load(path: PathBuf, config: &GatewayConfig) -> anyhow::Result<Self> {
        let upstream = UpstreamIdentity::from_config(config);
        let mut models = if path.exists() {
            let raw =
                fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            let raw_value: Value =
                serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
            let cached_version = raw_value
                .get("version")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            if cached_version != CAPABILITY_FILE_VERSION {
                tracing::info!(
                    path = %path.display(),
                    cached_version,
                    current_version = CAPABILITY_FILE_VERSION,
                    "discarding incompatible web search capability cache"
                );
                BTreeMap::new()
            } else {
                let snapshot: CapabilitySnapshot = serde_json::from_value(raw_value)
                    .with_context(|| format!("parse {}", path.display()))?;
                if snapshot.upstream == upstream {
                    snapshot.models
                } else {
                    BTreeMap::new()
                }
            }
        } else {
            BTreeMap::new()
        };
        // Older probes stored an inconclusive observation as a negative verdict.
        models.retain(|_, capability| capability.evidence != "no_search_evidence");
        let resolved_at = unix_seconds()?;
        for provider in config.providers.iter().filter(|provider| provider.enabled) {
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
            if model.supports_web_search.is_some() {
                continue;
            }
            if let Some(supported) = capabilities
                .get(&model.id)
                .filter(|capability| capability.error.is_none())
                .map(|capability| capability.supported)
            {
                model.supports_web_search = Some(supported);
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
        let changed = {
            let mut capabilities = self
                .models
                .write()
                .expect("web search capability lock poisoned");
            let previous_len = capabilities.len();
            capabilities.retain(|model, _| current_models.contains(model));
            let mut changed = capabilities.len() != previous_len;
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
                changed = true;
            }
            changed
        };
        if changed {
            self.save()?;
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
            model_targets
                .iter()
                // Probes are paid completions; providers whose catalog states
                // real capabilities are never probed, even when forced.
                .filter(|(_, provider, _)| !provider.definition().declares_model_capabilities())
                .filter(|(model, _, _)| {
                    force
                        || (!declared_models.contains(model.as_str())
                            && !capabilities.contains_key(model))
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let attempted = candidates.len();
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
            {
                let mut capabilities = self
                    .models
                    .write()
                    .expect("web search capability lock poisoned");
                for capability in probe_results {
                    capabilities.insert(capability.model.clone(), capability);
                }
            }
            self.save()?;
        }

        self.annotate_models(models);
        let results = self
            .results()
            .into_iter()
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

    pub(super) fn save(&self) -> anyhow::Result<()> {
        let snapshot = CapabilitySnapshot {
            version: CAPABILITY_FILE_VERSION,
            upstream: self.upstream.clone(),
            models: self
                .models
                .read()
                .expect("web search capability lock poisoned")
                .clone(),
        };
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("web-search-capabilities.json");
        let temporary_path = self
            .path
            .with_file_name(format!("{file_name}.tmp.{}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary_path)
            .with_context(|| format!("open {}", temporary_path.display()))?;
        crate::platform::set_owner_only_mode_on(&file)?;
        file.write_all(&serde_json::to_vec_pretty(&snapshot)?)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary_path, self.path.as_ref())
            .with_context(|| format!("replace {}", self.path.display()))
    }
}

type ProbeTarget = (String, Arc<ProviderRuntime>, String);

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
