use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use anyhow::ensure;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::GatewayError;
use crate::plugin::{CompiledRedactionRule, PluginRuntimeKind};
use crate::plugin_host::{LoadedPlugin, SHARED_SIDECAR_POOL, extensions::privacy_provider_scope};

const CAPABILITY: &str = "privacy.detect@1";
const METHOD: &str = "privacy.detect";
// 512 KiB leaves room for escaping, the credentials-free envelope, and multiple projections.
const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_TEXTS: usize = 128;
const MAX_SPANS: usize = 512;
const DETECT_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct Detector {
    plugin: LoadedPlugin,
    providers: BTreeSet<String>,
}

impl Detector {
    pub(super) fn collect(plugins: &[LoadedPlugin]) -> anyhow::Result<Vec<Self>> {
        let mut detectors = Vec::new();
        for plugin in plugins {
            if !plugin.record.enabled
                || !plugin.activation().is_ok_and(|a| a.api.minor >= 1)
                || !plugin.allows(CAPABILITY)
            {
                continue;
            }
            ensure!(
                plugin.manifest.runtime.kind == PluginRuntimeKind::NodeStdio
                    && plugin.manifest.permissions.read_body
                    && !plugin.manifest.permissions.mutate_body
                    && plugin.manifest.permissions.secrets == crate::plugin::SecretAccess::None
                    && plugin.manifest.permissions.credentials.is_empty(),
                "invalid privacy detector permissions"
            );
            let providers = privacy_provider_scope(&plugin.manifest, &plugin.record.settings)?;
            if !providers.is_empty() {
                detectors.push(Self {
                    plugin: plugin.clone(),
                    providers,
                });
            }
        }
        Ok(detectors)
    }

    pub(super) fn applies_to(&self, provider: &str) -> bool {
        self.providers.contains(provider)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detection {
    index: usize,
    start: usize,
    end: usize,
    label: String,
}
type TextSpans = HashMap<Arc<str>, Vec<Range<usize>>>;

pub(super) async fn detect(
    root: &std::path::Path,
    detectors: &[Detector],
    provider: &str,
    body: &Value,
    replay: &[&mut Value],
) -> Result<Vec<CompiledRedactionRule>, GatewayError> {
    if !detectors.iter().any(|d| d.applies_to(provider)) {
        return Ok(Vec::new());
    }
    let texts = crate::plugin::redaction::detector_input(
        std::iter::once(body).chain(replay.iter().map(|part| &**part)),
        MAX_TEXTS,
        MAX_TEXT_BYTES,
    )
    .map_err(|_| GatewayError::Forbidden("request exceeds privacy detector input limits".into()))?;
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let applicable = detectors
        .iter()
        .filter(|detector| detector.applies_to(provider));
    tokio::time::timeout(
        DETECT_TIMEOUT,
        detect_texts(root, applicable, provider, &texts),
    )
    .await
    .map_err(|_| denied())?
}

async fn detect_texts<'a>(
    root: &std::path::Path,
    detectors: impl Iterator<Item = &'a Detector>,
    provider: &str,
    texts: &[&str],
) -> Result<Vec<CompiledRedactionRule>, GatewayError> {
    let source: Vec<Arc<str>> = texts.iter().map(|text| Arc::from(*text)).collect();
    let mut rules = Vec::new();
    let mut total_spans = 0;
    for detector in detectors {
        let result = SHARED_SIDECAR_POOL
            .call_plugin_with_timeout(
                root,
                &detector.plugin,
                METHOD,
                json!({"provider_id":provider,"texts":texts}),
                DETECT_TIMEOUT,
            )
            .await
            .map_err(|_| denied())?;
        let detections: Vec<Detection> =
            serde_json::from_value(result["detections"].clone()).map_err(|_| denied())?;
        total_spans += detections.len();
        if total_spans > MAX_SPANS {
            return Err(denied());
        }
        let spans = validated_spans(&source, detections).ok_or_else(denied)?;
        rules.extend(spans.into_iter().map(|(label, spans)| {
            CompiledRedactionRule::detected(detector.plugin.manifest.id.clone(), label, spans)
        }));
    }
    Ok(rules)
}

fn validated_spans(
    texts: &[Arc<str>],
    mut detections: Vec<Detection>,
) -> Option<BTreeMap<String, TextSpans>> {
    detections.sort_by_key(|d| (d.index, d.start, d.end));
    let mut merged: Vec<Detection> = Vec::new();
    for detection in detections {
        let text = texts.get(detection.index)?;
        if !valid_label(&detection.label)
            || detection.start >= detection.end
            || text.get(detection.start..detection.end).is_none()
        {
            return None;
        }
        // Preserve the union when a model reports nested or overlapping entities.
        if let Some(previous) = merged.last_mut()
            && previous.index == detection.index
            && previous.end > detection.start
        {
            previous.end = previous.end.max(detection.end);
            if previous.label != detection.label {
                previous.label = "PII".into();
            }
        } else {
            merged.push(detection);
        }
    }
    let mut spans = BTreeMap::<String, TextSpans>::new();
    for d in merged {
        spans
            .entry(d.label)
            .or_default()
            .entry(Arc::clone(&texts[d.index]))
            .or_default()
            .push(d.start..d.end);
    }
    Some(spans)
}

fn valid_label(label: &str) -> bool {
    (1..=16).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

pub(super) fn denied() -> GatewayError {
    // Do not echo detector diagnostics, text, labels, endpoints, or port details.
    GatewayError::Forbidden("local privacy detection failed; request was blocked".into())
}
