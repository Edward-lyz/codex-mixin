//! Static package selection and approval. No plugin code runs until after authorization.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, ensure};
use serde_json::{Value, json};

use super::super::error::OperationError;
use crate::plugin::{PluginManifest, PluginPermissions, negotiation, validate_plugin_id};
use crate::plugin_host::source::ExternalSource;
use crate::plugin_host::{
    InstalledPluginRecord, LoadedPlugin, copy_local_plugin_dir, download_and_extract_bundle,
    fetch_market_index, load_plugin, load_state, market_url, root, sha256_hex,
    store::{InstalledPlanReceipt, bundle_digest},
};

#[derive(Default, Eq, PartialEq)]
pub struct PluginApproval {
    pub approve_plan: Option<String>,
    pub grant_scope: Vec<String>,
    pub grant: Vec<String>,
    pub grant_origin: Vec<String>,
    pub grant_auth_origin: Vec<String>,
    pub grant_credential: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlanDenial {
    #[error("stale_plan: {0}")]
    Stale(&'static str),
    #[error("permission_denied: {0}")]
    Permission(String),
    #[error("permission_denied: {0}")]
    ReadDenied(&'static str),
    #[error("unavailable: cannot read this installation's metrics")]
    Unavailable,
}

pub(super) struct Candidate {
    pub(super) manifest: PluginManifest,
    pub(super) source: String,
    identity: String,
    artifact: Value,
}

pub(super) fn recorded_source(record: &InstalledPluginRecord) -> &str {
    let stored = &record.source;
    stored
        .strip_prefix("market:")
        .or_else(|| stored.strip_prefix("local:"))
        .unwrap_or(stored)
}

pub async fn plan(source: &str) -> anyhow::Result<Value> {
    preview(source, None).await
}

pub async fn plan_update(id: &str) -> anyhow::Result<Value> {
    plan_update_with_source(id, None).await
}

pub async fn plan_update_with_source(id: &str, source: Option<&str>) -> anyhow::Result<Value> {
    let previous = load_plugin(&root()?, id)?;
    let source = update_source(&previous, source)?;
    preview(&source, Some(id)).await
}

pub(super) fn update_source(
    previous: &LoadedPlugin,
    source: Option<&str>,
) -> anyhow::Result<String> {
    let recorded = recorded_source(&previous.record);
    let external = ExternalSource::parse(recorded)?;
    if let Some(external) = &external {
        ensure!(
            previous
                .record
                .plan
                .as_ref()
                .is_some_and(|r| r.source_identity == external.identity()),
            "current source origin differs from the installed pin"
        );
    }
    let Some(source) = source else {
        return Ok(recorded.to_owned());
    };
    let external =
        external.context("--source on update requires an existing npm or GitHub installation")?;
    let selected = ExternalSource::parse(source.trim())?
        .context("update source must use an exact npm or GitHub pin")?;
    ensure!(
        external.identity() == selected.identity(),
        "update source must retain the original package and registry origin"
    );
    Ok(selected.spec())
}

pub fn source_diagnostics(id: &str) -> anyhow::Result<Value> {
    let previous = load_plugin(&root()?, id)?;
    let source = recorded_source(&previous.record);
    let receipt = &previous.record.plan;
    let external = ExternalSource::parse(source)?;
    let details = if let Some(external) = external {
        let mut details = external.diagnostics();
        details["origin_matches_receipt"] = json!(
            receipt
                .as_ref()
                .is_some_and(|r| r.source_identity == external.identity())
        );
        details
    } else {
        let kind = if previous.record.source.starts_with("market:") {
            "market"
        } else if previous.record.source.starts_with("local:") {
            "local"
        } else {
            "url"
        };
        json!({"kind":kind,"pinned":false})
    };
    Ok(
        json!({"id":id,"source":diagnostic_source(&previous.record.source),"version":previous.manifest.version,
        "details":details,"approval":receipt.as_ref().map(|r| json!({
            "source_identity":diagnostic_source(&r.source_identity),"bundle_sha256":r.bundle_digest,"plan_digest":r.plan_digest
        }))}),
    )
}

// Both the version lookup and package staging finish before any installation changes.
fn download_context() -> OperationError {
    OperationError::BeforeCommit {
        source: anyhow::anyhow!("plugin installation unchanged"),
    }
}

pub async fn check_update(id: &str, candidate: Option<&str>) -> anyhow::Result<Value> {
    let previous = load_plugin(&root()?, id)?;
    let recorded = recorded_source(&previous.record);
    let candidate = match (candidate, ExternalSource::parse(recorded)?) {
        (Some(source), _) => update_source(&previous, Some(source))?,
        (None, Some(external)) => {
            ensure!(
                previous
                    .record
                    .plan
                    .as_ref()
                    .is_some_and(|r| r.source_identity == external.identity()),
                "current source origin differs from the installed pin"
            );
            let Some(next) = external.latest_npm().await.with_context(download_context)? else {
                let status = if matches!(external, ExternalSource::Npm { .. }) {
                    "current"
                } else {
                    "pinned"
                };
                return Ok(
                    json!({"id":id,"installed_version":previous.manifest.version,
                    "source":diagnostic_source(&previous.record.source),"status":status,"candidate":null,"executed":false}),
                );
            };
            next.spec()
        }
        (None, None) => recorded.to_owned(),
    };
    let mut staged = preview(&candidate, Some(id)).await?;
    let changed = staged["source"] != previous.record.source
        || match &previous.record.plan {
            Some(receipt) => staged["bundle_digest"] != receipt.bundle_digest,
            // Plain v1 directory and URL installs have no receipt, even after updating.
            None if previous.manifest.schema_version == 1
                && matches!(staged["artifact"]["kind"].as_str(), Some("local" | "url")) =>
            {
                let dir = previous.dir;
                let installed = tokio::task::spawn_blocking(move || bundle_digest(&dir))
                    .await?
                    .context("compare installed plugin contents")?;
                staged["bundle_digest"] != installed
            }
            // A legacy market ID alone does not identify its original index.
            None => true,
        };
    for pointer in [
        "/source",
        "/source_identity",
        "/artifact/url",
        "/artifact/index",
        "/artifact/legacy/url",
        "/artifact/negotiated_artifact/download_url",
    ] {
        if let Some(value) = staged.pointer_mut(pointer)
            && let Some(url) = value.as_str()
        {
            *value = json!(diagnostic_source(url));
        }
    }
    Ok(
        json!({"id":id,"installed_version":previous.manifest.version,"source":diagnostic_source(&previous.record.source),
        "status":if changed {"candidate"} else {"current"},"candidate":staged,"executed":false}),
    )
}

fn diagnostic_source(source: &str) -> String {
    let address = source.strip_prefix("market:").unwrap_or(source);
    if !address.starts_with("http://") && !address.starts_with("https://") {
        return source.to_owned();
    }
    let prefix = &source[..source.len() - address.len()];
    let Ok(mut url) = url::Url::parse(address) else {
        return format!("{prefix}invalid URL");
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    format!("{prefix}{url}")
}

async fn preview(source: &str, expected_id: Option<&str>) -> anyhow::Result<Value> {
    let staging = tempfile::tempdir().context("create plugin preview directory")?;
    let candidate = Candidate::stage(source, staging.path(), true, None).await?;
    let manifest = &candidate.manifest;
    ensure!(
        expected_id.is_none_or(|id| id == manifest.id),
        "updated source changed plugin identity"
    );
    let state = load_state(&root()?)?;
    let previous = state.plugins.get(&manifest.id);
    if expected_id.is_some() && candidate.is_external() {
        ensure!(
            candidate.reusable_receipt(previous).is_some(),
            "plugin update source origin does not match the installed pin"
        );
    }
    let plan = candidate.inspect(staging.path(), previous).await?;
    let mut required_upstream_origins = Vec::new();
    let mut recommended_grants = json!({});
    if manifest.schema_version == 2 {
        let mut required = BTreeSet::new();
        if let Some(provider) = &manifest.capabilities.provider {
            required.insert(negotiation::origin(&provider.base_url, false)?);
        }
        for extension in &manifest.extensions {
            if let crate::plugin::extensions::Registration::Interval {
                fetch_json: Some(url),
                ..
            } = &extension.kind
            {
                required.insert(negotiation::origin(url, false)?);
            }
        }
        // Match by canonical origin, but return the exact checkbox value from the
        // declaration. Preview the minimum set against the actual install checks.
        for origin in &manifest.permissions.upstream_origins {
            if required.remove(&negotiation::origin(origin, true)?) {
                required_upstream_origins.push(origin.clone());
            }
        }
        negotiation::offer(
            manifest,
            &manifest.requires,
            &required_upstream_origins,
            &manifest.permissions.auth_origins,
            &credential_specs(&manifest.permissions),
        )?;

        // A regional login is one choice, not every declared origin and secret.
        // Match the provider's site exactly; declaration order is not a region.
        let permissions = &manifest.permissions;
        if let Some(provider) = &manifest.capabilities.provider
            && provider.supports_auth_login
            && let Some(purpose) = &provider.credential_purpose
            && let Some(site) = provider.website_url.as_deref()
            && let Ok(site) = negotiation::origin(site, false)
            && let Some(login) = permissions.auth_origins.iter().find(|s| {
                negotiation::origin(s, true).is_ok_and(|origin| origin == site)
            })
            && manifest.ui.actions.iter().any(|action| {
                action.primary && matches!(negotiation::auth_binding(action),
                    Ok(Some(negotiation::AuthBinding::AuthBrowser { purpose: key, .. })) if &key == purpose)
            })
            && negotiation::credential_key(
                manifest,
                purpose,
                &super::effective_settings(manifest, &BTreeMap::new()),
            ).is_ok()
        {
            let refresh = manifest.ui.actions.iter().any(|action| {
                matches!(negotiation::auth_binding(action),
                    Ok(Some(negotiation::AuthBinding::AuthRefresh { purpose: key })) if &key == purpose)
            });
            // Bound login, renewal and sync actions run in the host and do not
            // need permission to dispatch a general action to the plugin.
            let grants = manifest
                .optional
                .iter()
                .filter(|cap| match cap.as_str() {
                    "auth.browser@1" => true,
                    "auth.refresh@1" => refresh,
                    "auth.checkin@1" => permissions.credentials.get("auth.checkin")
                        .is_some_and(|keys| keys.contains(purpose)),
                    "ui.view@1" => !manifest.ui.slots.is_empty(),
                    "ui.action@1" => manifest.ui.actions.iter().any(|a| a.binding.is_none()),
                    _ => false,
                })
                .cloned()
                .collect::<Vec<_>>();
            let upstream = permissions.upstream_origins.iter()
                .find(|s| negotiation::origin(s, true).is_ok_and(|origin| origin == site))
                .filter(|s| !required_upstream_origins.contains(s))
                .cloned().into_iter().collect::<Vec<_>>();
            let actions = manifest.requires.iter().chain(&grants).any(|cap| cap == "ui.action@1");
            let credentials = permissions
                .credentials
                .iter()
                .filter(|(_, keys)| keys.contains(purpose))
                .filter(|(method, _)| match method.as_str() {
                    "auth.complete" | "provider.prepare_request" | "provider.list_models" => true,
                    "auth.refresh" => refresh,
                    "auth.checkin" => manifest.requires.iter().chain(&grants)
                        .any(|cap| cap == "auth.checkin@1"),
                    "provider.fetch_quota" => provider.supports_quota,
                    // Only suggest the account buttons named in the approval UI.
                    // Never pass the session to arbitrary action.run/* handlers.
                    _ => actions && method.strip_prefix("action.run/").is_some_and(|id| {
                        matches!(id, "test_auth" | "refresh_quota" | "daily_checkin")
                            && manifest.ui.actions.iter().find(|a| a.id == id).is_some_and(|a| {
                                a.binding.is_none()
                                    && !a.dangerous
                                    && !a.requires_target_model
                                    && a.input_schema.is_none()
                            })
                    }),
                })
                .map(|(method, _)| format!("{method}:{purpose}"))
                .collect::<Vec<_>>();
            // Only present a usable combination. This is still a dry run: the
            // install path requires both the digest and the user's explicit flags.
            if negotiation::offer(
                manifest,
                &[manifest.requires.as_slice(), &grants].concat(),
                &[required_upstream_origins.as_slice(), &upstream].concat(),
                std::slice::from_ref(login),
                &credentials,
            ).is_ok() {
                recommended_grants = json!({
                    "grant": grants,
                    "grant-origin": upstream,
                    "grant-auth-origin": [login],
                    "grant-credential": credentials,
                });
            }
        }
    }
    let old_scopes = candidate.reusable_receipt(previous).map(|old| &old.scopes);
    let retained = plan
        .scopes
        .iter()
        .filter(|(id, scope)| {
            old_scopes
                .and_then(|old| old.get(*id))
                .is_some_and(|old| scope_covers(old, scope))
        })
        .map(|(_, scope)| scope)
        .collect::<Vec<_>>();
    let added = plan
        .scopes
        .iter()
        .filter(|(id, scope)| {
            old_scopes
                .and_then(|old| old.get(*id))
                .is_none_or(|old| !scope_covers(old, scope))
        })
        .map(|(_, scope)| scope)
        .collect::<Vec<_>>();
    let removed = previous
        .and_then(|old| old.plan.as_ref())
        .into_iter()
        .flat_map(|old| &old.scopes)
        .filter(|(id, scope)| {
            old_scopes.is_none()
                || plan
                    .scopes
                    .get(*id)
                    .is_none_or(|new| !scope_covers(scope, new))
        })
        .map(|(_, scope)| scope)
        .collect::<Vec<_>>();
    Ok(json!({
        "id": manifest.id,
        "version": manifest.version,
        "schema_version": manifest.schema_version,
        "runtime": manifest.runtime.kind,
        "source": candidate.source,
        "artifact": candidate.artifact,
        "bundle_digest": plan.bundle_digest,
        "plan_digest": plan.plan_digest,
        "requires": manifest.requires,
        "optional": manifest.optional,
        "permissions": manifest.permissions,
        "required_upstream_origins": required_upstream_origins,
        "recommended_grants": recommended_grants,
        "declarative": manifest.declarative,
        "previous_permissions": candidate.reusable_receipt(previous)
            .map(|old| &old.authorization["permissions"]),
        "authorization_changed": candidate.reusable_receipt(previous)
            .is_none_or(|old| !authorization_covers(&old.authorization, &plan.authorization)),
        "scopes": plan.scopes.values().collect::<Vec<_>>(),
        "added": added,
        "retained": retained,
        "removed": removed,
        "requires_extension_host": !manifest.extensions.is_empty(),
        "executed": false,
    }))
}

impl Candidate {
    pub(super) async fn stage(
        source: &str,
        stage: &Path,
        prefer_negotiated: bool,
        expected_identity: Option<&str>,
    ) -> anyhow::Result<Self> {
        let source = source.trim();
        ensure!(!source.is_empty(), "plugin source must not be empty");
        // Recovery must not contact a different registry or copy a redirected
        // local directory, even when it happens to serve identical bytes.
        let check_source = |identity: &str| -> anyhow::Result<()> {
            ensure!(
                expected_identity.is_none_or(|expected| expected == identity),
                PlanDenial::Stale("the original plugin source has changed")
            );
            Ok(())
        };
        if let Some(external) = ExternalSource::parse(source)? {
            let identity = external.identity();
            check_source(&identity)?;
            let (manifest, artifact) =
                external.stage(stage).await.with_context(download_context)?;
            return Ok(Self {
                manifest,
                source: external.spec(),
                identity,
                artifact,
            });
        }
        // A working directory named after a market ID must not shadow its receipt.
        let url = source.starts_with("http://") || source.starts_with("https://");
        let path = Path::new(source);
        let local = match expected_identity {
            Some(identity) => identity.starts_with("local:"),
            None if url => false,
            None => source.contains(['/', '\\', '.']) || path.try_exists()?,
        };
        if local {
            let src = match tokio::fs::canonicalize(path).await {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    anyhow::bail!(
                        "local plugin path does not exist: {source}. Choose an existing folder or .zip file"
                    )
                }
                result => {
                    result.with_context(|| format!("cannot access local plugin path: {source}"))?
                }
            };
            let source = format!(
                "local:{}",
                src.to_str().context("plugin source is not UTF-8")?
            );
            check_source(&source)?;
            let dst = stage.to_path_buf();
            let manifest =
                tokio::task::spawn_blocking(move || copy_local_plugin_dir(&src, &dst)).await??;
            return Ok(Self {
                manifest,
                identity: source.clone(),
                source,
                artifact: json!({"kind": "local"}),
            });
        }
        if url {
            check_source(source)?;
            let manifest = download_and_extract_bundle(source, None, stage).await?;
            return Ok(Self {
                manifest,
                identity: source.to_owned(),
                source: source.to_owned(),
                artifact: json!({"kind": "url", "url": source}),
            });
        }
        validate_plugin_id(source)?;
        let index_url = market_url()?;
        let identity = format!("market:{index_url}#{source}");
        check_source(&identity)?;
        let index = fetch_market_index(&index_url).await?;
        let entry = index
            .plugins
            .into_iter()
            .find(|item| item.id == source)
            .with_context(|| {
                format!("plugin `{source}` was not found in the Mixin plugin market")
            })?;
        let negotiated = entry
            .negotiated
            .as_ref()
            .filter(|_| prefer_negotiated || entry.negotiated_only);
        let (url, digest) = negotiated.map_or((&entry.download_url, &entry.sha256), |art| {
            (&art.download_url, &art.sha256)
        });
        let manifest = download_and_extract_bundle(url, Some(digest), stage).await?;
        if let Some(artifact) = negotiated {
            ensure!(
                manifest.schema_version == 2 && manifest.version == artifact.version,
                "negotiated market artifact metadata mismatch"
            );
        }
        ensure!(
            manifest.id == entry.id,
            "bundle manifest id does not match market id"
        );
        Ok(Self {
            manifest,
            source: format!("market:{}", entry.id),
            identity,
            artifact: json!({
                "kind": "market", "index": index_url, "url": url,
                "sha256": digest.to_ascii_lowercase(), "negotiated": negotiated.is_some(),
                "legacy": (!entry.negotiated_only).then(||json!({"version": entry.version, "url": entry.download_url, "sha256": entry.sha256})),
                "negotiated_artifact": entry.negotiated,
            }),
        })
    }

    pub(super) fn is_external(&self) -> bool {
        matches!(self.artifact["kind"].as_str(), Some("npm" | "github"))
    }

    pub(super) fn reusable_receipt<'a>(
        &self,
        previous: Option<&'a InstalledPluginRecord>,
    ) -> Option<&'a InstalledPlanReceipt> {
        previous
            .and_then(|record| record.plan.as_ref())
            .filter(|receipt| receipt.source_identity == self.identity)
    }

    pub(super) fn matches_source(&self, previous: &InstalledPluginRecord) -> bool {
        if previous.plan.is_some() {
            return self.reusable_receipt(Some(previous)).is_some();
        }
        // Staging canonicalizes the candidate. Resolving the recorded path again
        // would trust a symlink installed there later. A bare legacy market ID
        // likewise cannot establish the index that originally served the package.
        previous.source == self.identity
    }

    pub(super) async fn inspect(
        &self,
        stage: &Path,
        previous: Option<&InstalledPluginRecord>,
    ) -> anyhow::Result<InstalledPlanReceipt> {
        let manifest = &self.manifest;
        let entry = manifest.runtime.entry.clone();
        let stage = stage.to_path_buf();
        let bundle = tokio::task::spawn_blocking(move || {
            if let Some(entry) = entry {
                ensure!(
                    stage.join(&entry).is_file(),
                    "plugin runtime entry is missing: {entry}"
                );
            }
            bundle_digest(&stage)
        })
        .await??;
        let scopes = manifest
            .extensions
            .iter()
            .map(|extension| {
                let id = extension.id();
                let mut scope = serde_json::to_value(extension)?;
                scope["scope_id"] = json!(id);
                scope["required"] = json!(true);
                scope["capability"] = json!(extension.kind.capability());
                Ok((id.to_owned(), scope))
            })
            .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
        let authorization = manifest_authorization(manifest);
        let plan_digest = sha256_hex(&serde_json::to_vec(&json!({
            "contract": "mixin.plugin.plan@1",
            "bundle": bundle,
            "source": self.identity,
            "artifact": self.artifact,
            "previous_revision": previous.map(serde_json::to_vec).transpose()?.as_deref()
                .map(sha256_hex),
            "authorization": authorization,
            "scopes": scopes,
        }))?);
        Ok(InstalledPlanReceipt {
            state_generation: self
                .reusable_receipt(previous)
                .map(|old| old.state_generation.clone())
                .unwrap_or_default(),
            namespace: self.reusable_receipt(previous).map_or_else(
                || uuid::Uuid::new_v4().to_string(),
                |receipt| receipt.namespace.clone(),
            ),
            source_identity: self.identity.clone(),
            source: self.source.clone(),
            bundle_digest: bundle,
            plan_digest,
            activation_digest: String::new(),
            authorization,
            scopes,
        })
    }

    pub(super) fn authorize_plan(
        &self,
        plan: &InstalledPlanReceipt,
        approval: &PluginApproval,
        previous: Option<&InstalledPluginRecord>,
        is_update: bool,
    ) -> anyhow::Result<()> {
        let retained = self.reusable_receipt(previous);
        if let Some(digest) = &approval.approve_plan {
            ensure!(
                digest == &plan.plan_digest,
                PlanDenial::Stale("run plugin plan again")
            );
        } else {
            ensure!(
                !self.is_external(),
                PlanDenial::Permission("npm and GitHub packages require --approve-plan".into())
            );
            let unchanged = is_update
                && retained.is_some_and(|old| {
                    authorization_covers(&old.authorization, &plan.authorization)
                        && plan.scopes.iter().all(|(id, scope)| {
                            old.scopes
                                .get(id)
                                .is_some_and(|old| scope_covers(old, scope))
                        })
                });
            ensure!(
                unchanged,
                PlanDenial::Permission("approval requires --approve-plan".into())
            );
        }
        ensure!(
            approval
                .grant_scope
                .iter()
                .all(|id| plan.scopes.contains_key(id)),
            PlanDenial::Permission("unknown --grant-scope".into())
        );
        for (id, scope) in &plan.scopes {
            ensure!(
                retained
                    .and_then(|old| old.scopes.get(id))
                    .is_some_and(|old| scope_covers(old, scope))
                    || approval.grant_scope.contains(id),
                PlanDenial::Permission(format!("{id} requires --grant-scope"))
            );
        }
        Ok(())
    }
}

fn scope_covers(old: &Value, new: &Value) -> bool {
    if old == new {
        return true;
    }
    if old["type"] != "subscription@1" || new["type"] != old["type"] {
        return false;
    }
    let subset = |key: &str, empty_matches_everything| {
        old[key]
            .as_array()
            .zip(new[key].as_array())
            .is_some_and(|(old, new)| {
                (empty_matches_everything && old.is_empty())
                    || (!empty_matches_everything || !new.is_empty())
                        && new.iter().all(|value| old.contains(value))
            })
    };
    old["event"] == new["event"]
        && old["id"] == new["id"]
        && (old["handler"] == true || new["handler"] == false)
        && subset("fields", false)
        && subset("providers", true)
        && subset("models", true)
}

fn manifest_authorization(manifest: &PluginManifest) -> Value {
    json!({
        "permissions": manifest.permissions,
        "capabilities": manifest.capabilities,
        "runtime": manifest.runtime,
        "settings_schema": manifest.settings_schema,
        "ui": manifest.ui,
        "declarative": manifest.declarative,
    })
}

pub(super) fn legacy_update_requires_plan(old: &LoadedPlugin, new: &PluginManifest) -> bool {
    new.schema_version == 2
        && old.record.plan.is_none()
        && (old.manifest.schema_version != 2
            || !authorization_covers(
                &manifest_authorization(&old.manifest),
                &manifest_authorization(new),
            ))
}

fn authorization_covers(old: &Value, new: &Value) -> bool {
    // For declarations whose semantic ordering/narrowing is not defined (e.g.
    // regex or setting bindings), equality is the only safe implicit approval.
    if [
        "capabilities",
        "runtime",
        "settings_schema",
        "ui",
        "declarative",
    ]
    .iter()
    .any(|key| old[key] != new[key])
    {
        return false;
    }
    let (Ok(old), Ok(new)) = (
        serde_json::from_value::<PluginPermissions>(old["permissions"].clone()),
        serde_json::from_value::<PluginPermissions>(new["permissions"].clone()),
    ) else {
        return false;
    };
    (!new.read_body || old.read_body)
        && (!new.mutate_body || old.mutate_body)
        && (!new.fs_data || old.fs_data)
        && (new.secrets == old.secrets || new.secrets == crate::plugin::SecretAccess::None)
        && new
            .net_hosts
            .iter()
            .all(|host| old.net_hosts.contains(host))
        && new
            .upstream_origins
            .iter()
            .all(|origin| old.upstream_origins.contains(origin))
        && new
            .auth_origins
            .iter()
            .all(|origin| old.auth_origins.contains(origin))
        && new.credentials.iter().all(|(method, keys)| {
            old.credentials
                .get(method)
                .is_some_and(|old| keys.iter().all(|key| old.contains(key)))
        })
}

fn credential_specs(permissions: &PluginPermissions) -> Vec<String> {
    permissions
        .credentials
        .iter()
        .flat_map(|(method, keys)| keys.iter().map(move |key| format!("{method}:{key}")))
        .collect()
}

pub(super) fn activation_for(
    candidate: &Candidate,
    approval: &PluginApproval,
    previous: Option<&InstalledPluginRecord>,
) -> anyhow::Result<Option<negotiation::Activation>> {
    let manifest = &candidate.manifest;
    let PluginApproval {
        grant,
        grant_origin,
        grant_auth_origin,
        grant_credential,
        ..
    } = approval;
    if manifest.schema_version != 2 {
        ensure!(
            grant.is_empty()
                && grant_origin.is_empty()
                && grant_auth_origin.is_empty()
                && grant_credential.is_empty(),
            "v1 has no negotiated grants"
        );
        return Ok(None);
    }

    let baseline = previous
        .filter(|p| candidate.matches_source(p))
        .and_then(|p| p.activation.as_ref());
    let declared_caps = manifest.requires.iter().chain(&manifest.optional);
    let creds = credential_specs(&manifest.permissions);
    let merge = |approved: &Vec<String>, retained: Vec<String>| {
        approved
            .iter()
            .cloned()
            .chain(retained)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    };
    let retain_origins = |declared: &[String], prior: &BTreeSet<String>| {
        declared
            .iter()
            .filter(|origin| {
                negotiation::origin(origin, true).is_ok_and(|origin| prior.contains(&origin))
            })
            .cloned()
            .collect()
    };
    let (caps, upstream, auth, credentials) = baseline.map_or_else(
        || (vec![], vec![], vec![], vec![]),
        |old| {
            (
                declared_caps
                    .filter(|cap| old.offered.contains(*cap))
                    .cloned()
                    .collect(),
                retain_origins(
                    &manifest.permissions.upstream_origins,
                    &old.upstream_origins,
                ),
                retain_origins(&manifest.permissions.auth_origins, &old.auth_origins),
                creds
                    .into_iter()
                    .filter(|spec| {
                        spec.split_once(':').is_some_and(|(method, key)| {
                            old.credentials
                                .get(method)
                                .is_some_and(|keys| keys.contains(key))
                        })
                    })
                    .collect(),
            )
        },
    );
    let offer = negotiation::offer(
        manifest,
        &merge(grant, caps),
        &merge(grant_origin, upstream),
        &merge(grant_auth_origin, auth),
        &merge(grant_credential, credentials),
    )?;
    if previous.is_some() && approval.approve_plan.is_none() {
        ensure!(
            baseline.is_some_and(|old| {
                offer.offered.is_subset(&old.offered)
                    && offer.upstream_origins.is_subset(&old.upstream_origins)
                    && offer.auth_origins.is_subset(&old.auth_origins)
                    && offer.credentials.iter().all(|(method, keys)| {
                        old.credentials
                            .get(method)
                            .is_some_and(|old| keys.is_subset(old))
                    })
            }),
            PlanDenial::Permission("expanded grants require --approve-plan".into())
        );
    }
    Ok(Some(offer))
}
