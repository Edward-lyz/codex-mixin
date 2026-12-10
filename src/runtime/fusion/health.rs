use std::collections::HashSet;

use crate::config::FusionProfile;
use crate::gateway::{GatewayExecutor, ResolvedModelRoute};
use crate::plugin::HealthStatus;

use super::scorer::TurnSignals;
use super::session::{CooldownCheck, FusionRuntime, TurnProbes};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum ModelHealth {
    Unhealthy = 0,
    Degraded = 1,
    Healthy = 2,
}

#[derive(Clone, Debug)]
pub(super) struct ModelHealthCheck {
    pub(super) health: ModelHealth,
    pub(super) reason: Option<String>,
    pub(super) unit_cost_usd: Option<f64>,
}

/// Evaluates live model availability and health using decoupled runtime signals:
/// provider routability, half-open Fusion failure cooldowns (which allow one
/// recovery probe once cooldown elapses), and TTL-bounded plugin `HealthStore`.
/// Persisted lifetime usage counters are intentionally NOT used for blocking
/// traffic so recovered models are never permanently starved.
pub(super) fn evaluate_model_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    model_ref: &str,
    probes: &mut TurnProbes,
) -> ModelHealthCheck {
    let route = match executor.resolve_model_reference(model_ref) {
        Ok(route) => route,
        Err(error) => {
            return ModelHealthCheck {
                health: ModelHealth::Unhealthy,
                reason: Some(format!("unavailable: {error}")),
                unit_cost_usd: None,
            };
        }
    };
    let (provider_id, upstream_model_id) = match route {
        ResolvedModelRoute::Provider {
            provider_id,
            upstream_model_id,
            ..
        } => (provider_id, upstream_model_id),
        ResolvedModelRoute::Fusion { .. } => {
            return ModelHealthCheck {
                health: ModelHealth::Unhealthy,
                reason: Some("recursive fusion target".to_owned()),
                unit_cost_usd: None,
            };
        }
    };

    let unit_cost_usd = executor
        .cache_shapes
        .usage()
        .model_blended_cost_per_million(&provider_id, &upstream_model_id);

    let mut plugin_degraded: Option<String> = None;
    if let Some(record) = executor
        .plugins
        .health_store()
        .status_for(&provider_id, &upstream_model_id)
    {
        match record.status {
            HealthStatus::RateLimited | HealthStatus::Error => {
                return ModelHealthCheck {
                    health: ModelHealth::Unhealthy,
                    reason: Some(format!(
                        "plugin health {}: {}",
                        record.status.as_str(),
                        record.summary
                    )),
                    unit_cost_usd,
                };
            }
            HealthStatus::Degraded | HealthStatus::SuspectedSubstitution => {
                plugin_degraded = Some(format!(
                    "plugin health {}: {}",
                    record.status.as_str(),
                    record.summary
                ));
            }
            HealthStatus::Healthy => {}
        }
    }

    if !probes.contains(model_ref) {
        match runtime.check_or_reserve_cooldown(model_ref) {
            CooldownCheck::CoolingDown(reason) => {
                return ModelHealthCheck {
                    health: ModelHealth::Unhealthy,
                    reason: Some(format!("recent failure cooldown: {reason}")),
                    unit_cost_usd,
                };
            }
            CooldownCheck::Reserved(guard) => {
                probes.insert(model_ref.to_owned(), guard);
            }
            CooldownCheck::Clear => {}
        }
    }

    if let Some(reason) = plugin_degraded {
        return ModelHealthCheck {
            health: ModelHealth::Degraded,
            reason: Some(reason),
            unit_cost_usd,
        };
    }

    ModelHealthCheck {
        health: ModelHealth::Healthy,
        reason: None,
        unit_cost_usd,
    }
}

/// Resolves the efficient model for a profile: explicit `fast_model` first,
/// otherwise the lowest-priced (or fast-named) non-final critic model, falling
/// back to `final_model`.
pub(super) fn resolve_fast_model(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    probes: &mut TurnProbes,
) -> String {
    if let Some(fast) = profile.fast_model.as_deref()
        && !fast.trim().is_empty()
    {
        return fast.to_owned();
    }
    let mut best: Option<(u8, u64, usize, &str)> = None;
    for (index, model) in profile.critic_models.iter().enumerate() {
        if model == &profile.final_model {
            continue;
        }
        let check = evaluate_model_health(executor, runtime, model, probes);
        let health_rank = match check.health {
            ModelHealth::Healthy => 0,
            ModelHealth::Degraded => 1,
            ModelHealth::Unhealthy => 2,
        };
        let cost_rank = check
            .unit_cost_usd
            .map(|usd| (usd * 1000.0).round().max(0.0) as u64)
            .unwrap_or_else(|| heuristic_cost_tier(model));
        let key = (health_rank, cost_rank, index, model.as_str());
        if best.is_none_or(|current| key < current) {
            best = Some(key);
        }
    }
    best.map_or_else(
        || profile.final_model.clone(),
        |(_, _, _, model)| model.to_owned(),
    )
}

/// Selects up to `max_critics` healthy critics from `critic_models`, prioritizing
/// models from different model families than `root_model`.
pub(super) fn select_critics(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    root_model: &str,
    max_critics: usize,
    skipped: &mut Vec<(String, String)>,
    probes: &mut TurnProbes,
) -> Vec<String> {
    let root_family = model_family(root_model);
    let mut cross_family = Vec::new();
    let mut same_family = Vec::new();
    let mut seen = HashSet::new();

    for model in &profile.critic_models {
        if model == root_model || !seen.insert(model.as_str()) {
            continue;
        }
        let check = evaluate_model_health(executor, runtime, model, probes);
        if check.health != ModelHealth::Healthy {
            if let Some(reason) = check.reason {
                skipped.push((model.clone(), reason));
            }
            continue;
        }
        if model_family(model) != root_family {
            cross_family.push(model.clone());
        } else {
            same_family.push(model.clone());
        }
    }

    cross_family.extend(same_family);
    cross_family.truncate(max_critics);
    cross_family
}

/// Deterministic single-model fallback ranker weighing health, session cache
/// affinity, task complexity fit, and list cost when a planned model or
/// multi-model workflow is unhealthy. Returns `None` when every non-excluded
/// candidate is `Unhealthy`.
#[allow(clippy::too_many_arguments)]
pub(super) fn rank_healthy_single(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    exclude: Option<&str>,
    signals: TurnSignals,
    skipped: &mut Vec<(String, String)>,
    probes: &mut TurnProbes,
) -> Option<(String, ModelHealth)> {
    let candidates = collect_single_candidates(profile, fast_model, exclude);
    let mut ranked = Vec::new();
    for (order, candidate) in candidates.iter().enumerate() {
        let check = evaluate_model_health(executor, runtime, candidate, probes);
        if check.health == ModelHealth::Unhealthy {
            if let Some(reason) = check.reason
                && !skipped.iter().any(|(model, _)| model == candidate)
            {
                skipped.push(((*candidate).to_owned(), reason));
            }
            continue;
        }
        let score = score_single_candidate(
            executor,
            &check,
            candidate,
            profile,
            fast_model,
            sticky_root,
            signals,
        );
        ranked.push((score, order, *candidate, check.health));
    }

    ranked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    ranked
        .first()
        .map(|(_, _, model, health)| ((*model).to_owned(), *health))
}

fn collect_single_candidates<'a>(
    profile: &'a FusionProfile,
    fast_model: &'a str,
    exclude: Option<&str>,
) -> Vec<&'a str> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for candidate in std::iter::once(profile.final_model.as_str())
        .chain(std::iter::once(fast_model))
        .chain(profile.critic_models.iter().map(String::as_str))
        .chain(std::iter::once(profile.judge_model.as_str()))
    {
        if exclude != Some(candidate) && seen.insert(candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

pub(super) fn model_supports_image(executor: &GatewayExecutor, model_ref: &str) -> Option<bool> {
    let ResolvedModelRoute::Provider {
        provider_id,
        upstream_model_id,
        ..
    } = executor.resolve_model_reference(model_ref).ok()?
    else {
        return None;
    };
    executor
        .providers
        .provider(&provider_id)?
        .model_supports_image(&upstream_model_id)
}

fn score_single_candidate(
    executor: &GatewayExecutor,
    check: &ModelHealthCheck,
    candidate: &str,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    signals: TurnSignals,
) -> i32 {
    let mut score: i32 = match check.health {
        ModelHealth::Healthy => 1_000,
        ModelHealth::Degraded => 400,
        ModelHealth::Unhealthy => 0,
    };
    if sticky_root == Some(candidate) {
        score += 120;
    }
    if signals.has_images {
        match model_supports_image(executor, candidate) {
            Some(true) => score += 120,
            Some(false) => score -= 300,
            None => {}
        }
    }
    score += task_fit_bonus(candidate, &profile.final_model, fast_model, signals);
    if signals.complexity < 45
        && let Some(cost) = check.unit_cost_usd
    {
        score += (50.0 / (1.0 + cost)).round() as i32;
    }
    score
}

fn task_fit_bonus(
    candidate: &str,
    final_model: &str,
    fast_model: &str,
    signals: TurnSignals,
) -> i32 {
    if signals.complexity >= 45 || signals.failure_pressure >= 30 {
        if candidate == final_model {
            180
        } else if candidate != fast_model {
            60
        } else {
            0
        }
    } else if candidate == fast_model {
        140
    } else if candidate == final_model {
        60
    } else {
        0
    }
}

/// Coarse model family used to prefer diverse critics in Critique workflows.
pub(super) fn model_family(model_ref: &str) -> &'static str {
    let lower = model_ref
        .strip_prefix(crate::config::OFFICIAL_MODEL_PREFIX)
        .unwrap_or(model_ref)
        .to_ascii_lowercase();
    if lower.contains("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
        || lower.contains("fable")
        || lower.contains("mythos")
    {
        return "anthropic";
    }
    if lower.contains("gpt")
        || lower.contains("o1")
        || lower.contains("o3")
        || lower.contains("o4")
        || lower.contains("codex")
    {
        return "openai";
    }
    if lower.contains("gemini") || lower.contains("gemma") {
        return "google";
    }
    if lower.contains("deepseek") {
        return "deepseek";
    }
    if lower.contains("qwen") {
        return "qwen";
    }
    if lower.contains("glm") {
        return "glm";
    }
    if lower.contains("kimi") || lower.contains("moonshot") {
        return "kimi";
    }
    if lower.contains("minimax") {
        return "minimax";
    }
    if lower.contains("grok") {
        return "xai";
    }
    if lower.contains("mistral") || lower.contains("devstral") {
        return "mistral";
    }
    if lower.contains("llama") {
        return "meta";
    }
    "other"
}

fn heuristic_cost_tier(model_ref: &str) -> u64 {
    let lower = model_ref.to_ascii_lowercase();
    if lower.contains("nano")
        || lower.contains("lite")
        || lower.contains("flash")
        || lower.contains("mini")
        || lower.contains("haiku")
        || lower.contains("fast")
    {
        return 100;
    }
    if lower.contains("opus") || lower.contains("pro") || lower.contains("max") {
        return 10_000;
    }
    1_000
}
