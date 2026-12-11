use std::collections::HashMap;

use tokio::time::Instant;

use crate::config::{
    FusionDecisionRule, FusionEffort, FusionModelRole, FusionPolicy, FusionProfile,
    FusionWorkflowPattern,
};
use crate::error::GatewayError;
use crate::gateway::{GatewayExecutor, UpstreamRouting};

use super::health::{
    ModelHealth, evaluate_model_health, rank_healthy_single, resolve_fast_model, select_critics,
};
use super::scorer::TurnSignals;
use super::session::{FusionRuntime, FusionSessionState, ProbeGuard, TurnProbes};

/// Concrete, observable execution plan produced for a single Fusion turn.
#[derive(Clone, Debug)]
pub(super) struct TurnPlan {
    pub(super) policy_version: u32,
    pub(super) effort: FusionEffort,
    pub(super) rule_id: String,
    pub(super) pattern: FusionWorkflowPattern,
    pub(super) signals: TurnSignals,
    pub(super) root_model: String,
    pub(super) root_effort: Option<String>,
    pub(super) draft_model: Option<String>,
    pub(super) draft_effort: Option<String>,
    pub(super) judge_model: Option<String>,
    pub(super) judge_effort: Option<String>,
    pub(super) critic_models: Vec<String>,
    pub(super) critic_effort: Option<String>,
    pub(super) cascade_accept_score: u8,
    pub(super) sticky_kept: bool,
    pub(super) switched_from: Option<String>,
    pub(super) skipped_models: Vec<(String, String)>,
    pub(super) fallback_reason: Option<String>,
    pub(super) image_capabilities: HashMap<String, bool>,
    /// Half-open recovery probe reservations held for the lifetime of this turn.
    pub(super) _probe_guards: Vec<ProbeGuard>,
}

/// Evaluates the turn on the recent conversation, walks the profile's decision
/// table, applies prompt-cache root stickiness, and verifies live model health.
pub(super) async fn plan_turn(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    signals: TurnSignals,
    routing: Option<&UpstreamRouting>,
    continuation_owner: Option<&str>,
) -> Result<TurnPlan, GatewayError> {
    let policy = profile.effective_policy();
    let rule = match_rule(&policy, signals);
    let mut probes = TurnProbes::default();
    let fast_model = resolve_fast_model(executor, runtime, profile, &mut probes);

    let mut pattern = rule.pattern;
    let mut rule_id = rule.id.clone();
    let mut root_model = match rule.root_role {
        FusionModelRole::Fast => fast_model.clone(),
        FusionModelRole::Strong => profile.final_model.clone(),
    };
    let mut root_effort = rule.root_effort.clone();
    let draft_effort = rule.draft_effort.clone();
    let critic_effort = rule.critic_effort.clone();
    let judge_effort = rule.judge_effort.clone();

    let prior = routing.and_then(|r| runtime.session_state(&profile.id, &r.session_id));
    let mut sticky_kept = false;
    let mut switched_from = None;

    if let Some(owner) = continuation_owner {
        // Review may advise a recovery step, never transfer a live call.
        root_model = owner.to_owned();
        rule_id.push_str("+post_edit_test_failure");
    } else if let Some(prior) = prior.as_ref() {
        apply_cache_stickiness(
            executor,
            runtime,
            profile,
            &policy,
            prior,
            signals,
            &fast_model,
            &mut pattern,
            &mut root_model,
            &mut root_effort,
            &mut rule_id,
            &mut sticky_kept,
            &mut switched_from,
            &mut probes,
        );
    }

    let mut plan = TurnPlan {
        policy_version: policy.version,
        effort: profile.effort,
        rule_id,
        pattern,
        signals,
        root_model,
        root_effort,
        draft_model: (pattern == FusionWorkflowPattern::Cascade).then(|| fast_model.clone()),
        draft_effort,
        judge_model: (pattern == FusionWorkflowPattern::Cascade)
            .then(|| profile.judge_model.clone()),
        judge_effort,
        critic_models: Vec::new(),
        critic_effort,
        cascade_accept_score: policy.cascade_accept_score,
        sticky_kept,
        switched_from,
        skipped_models: Vec::new(),
        fallback_reason: None,
        image_capabilities: if signals.has_images {
            executor
                .catalog
                .image_capabilities(profile.referenced_models())
                .await
        } else {
            HashMap::new()
        },
        _probe_guards: Vec::new(),
    };

    let sticky_root = prior.as_ref().map(|state| state.root_model.as_str());
    if plan.image_capabilities.get(&plan.root_model) == Some(&false)
        || plan
            .draft_model
            .as_ref()
            .and_then(|model| plan.image_capabilities.get(model))
            == Some(&false)
    {
        let Some((replacement, _)) = rank_healthy_single(
            executor,
            runtime,
            profile,
            &fast_model,
            sticky_root,
            None,
            signals,
            &plan.image_capabilities,
            &mut plan.skipped_models,
            &mut probes,
        ) else {
            return Err(GatewayError::BadRequest(
                "Fusion has no available model that can accept image input".to_owned(),
            ));
        };
        plan.pattern = FusionWorkflowPattern::Single;
        plan.draft_model = None;
        plan.judge_model = None;
        plan.root_model = replacement;
        plan.root_effort.get_or_insert_with(|| "medium".to_owned());
        sync_sticky_flag(&mut plan, sticky_root);
        plan.rule_id.push_str("+vision_root");
    } else {
        apply_health_checks(
            executor,
            runtime,
            profile,
            &policy,
            &fast_model,
            sticky_root,
            &mut plan,
            &mut probes,
        );
    }
    let selected: Vec<&str> = std::iter::once(plan.root_model.as_str())
        .chain(plan.draft_model.as_deref())
        .chain(plan.judge_model.as_deref())
        .chain(plan.critic_models.iter().map(String::as_str))
        .collect();
    probes.retain_models(&selected);
    plan._probe_guards = probes.into_guards();

    runtime.metrics().record_plan(
        plan.pattern,
        plan.sticky_kept,
        plan.switched_from.is_some(),
        plan.skipped_models.len(),
        plan.fallback_reason.is_some(),
    );

    tracing::info!(
        profile_id = %profile.id,
        policy_version = plan.policy_version,
        effort = plan.effort.as_str(),
        rule_id = %plan.rule_id,
        pattern = plan.pattern.as_str(),
        root_model = %plan.root_model,
        root_effort = plan.root_effort.as_deref().unwrap_or("default"),
        draft_model = plan.draft_model.as_deref().unwrap_or("-"),
        critics = plan.critic_models.len(),
        complexity = plan.signals.complexity,
        verifiability = plan.signals.verifiability,
        failure_pressure = plan.signals.failure_pressure,
        context_tokens_est = plan.signals.context_tokens_est,
        sticky_kept = plan.sticky_kept,
        switched_from = plan.switched_from.as_deref().unwrap_or("-"),
        skipped_models = plan.skipped_models.len(),
        fallback = plan.fallback_reason.as_deref().unwrap_or("-"),
        "fusion turn plan selected"
    );

    Ok(plan)
}

fn match_rule(policy: &FusionPolicy, signals: TurnSignals) -> FusionDecisionRule {
    if let Some(rule) = policy.rules.iter().find(|rule| rule_matches(rule, signals)) {
        return rule.clone();
    }
    // Defense in depth: if an unvalidated custom policy has no matching rule,
    // fall back to a safe Single fast turn instead of firing an unmatched
    // conditional multi-model rule.
    FusionDecisionRule {
        id: "policy.default_single_fallback".to_owned(),
        min_complexity: None,
        max_complexity: None,
        min_verifiability: None,
        max_verifiability: None,
        min_failure_pressure: None,
        require_tools: None,
        min_context_tokens: None,
        pattern: FusionWorkflowPattern::Single,
        root_role: FusionModelRole::Fast,
        root_effort: Some("low".to_owned()),
        draft_effort: None,
        critic_effort: None,
        judge_effort: None,
    }
}

fn rule_matches(rule: &FusionDecisionRule, signals: TurnSignals) -> bool {
    if let Some(min) = rule.min_complexity
        && signals.complexity < min
    {
        return false;
    }
    if let Some(max) = rule.max_complexity
        && signals.complexity > max
    {
        return false;
    }
    if let Some(min) = rule.min_verifiability
        && signals.verifiability < min
    {
        return false;
    }
    if let Some(max) = rule.max_verifiability
        && signals.verifiability > max
    {
        return false;
    }
    if let Some(min) = rule.min_failure_pressure
        && signals.failure_pressure < min
    {
        return false;
    }
    if let Some(require_tools) = rule.require_tools
        && signals.has_tools != require_tools
    {
        return false;
    }
    if let Some(min_tokens) = rule.min_context_tokens
        && signals.context_tokens_est < min_tokens
    {
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn apply_cache_stickiness(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    policy: &FusionPolicy,
    prior: &FusionSessionState,
    signals: TurnSignals,
    fast_model: &str,
    pattern: &mut FusionWorkflowPattern,
    root_model: &mut String,
    root_effort: &mut Option<String>,
    rule_id: &mut String,
    sticky_kept: &mut bool,
    switched_from: &mut Option<String>,
    probes: &mut TurnProbes,
) {
    // Only consider preserving a prior root model that is still configured and healthy.
    let prior_allowed = profile
        .referenced_models()
        .iter()
        .any(|model| *model == prior.root_model);
    if !prior_allowed {
        return;
    }
    if evaluate_model_health(executor, runtime, &prior.root_model, probes).health
        != ModelHealth::Healthy
    {
        return;
    }

    let warmth = prior.cache_warmth(Instant::now());
    let compacted_or_reset = prior.last_context_tokens > 0
        && signals.context_tokens_est.saturating_mul(2) < prior.last_context_tokens;
    if warmth <= 0.2 || compacted_or_reset {
        return;
    }
    let effective_switch_margin = compute_switch_margin(policy, signals.context_tokens_est, warmth);

    // Case 1: Session is already warm on the strong model; keep it by default
    // for routine Single or Cascade turns instead of cold-starting the fast
    // model and discarding the cached prefix. Critique still escalates around
    // the same warm root model.
    if prior.root_model == profile.final_model
        && (*root_model != prior.root_model
            || (*pattern == FusionWorkflowPattern::Cascade
                && fast_model != profile.final_model
                && (warmth >= 0.45
                    || signals.context_tokens_est >= policy.sticky_cache_min_tokens)))
    {
        if *pattern == FusionWorkflowPattern::Cascade {
            *pattern = FusionWorkflowPattern::Single;
            if root_effort.is_none() {
                *root_effort = Some("medium".to_owned());
            }
        }
        *root_model = prior.root_model.clone();
        *sticky_kept = true;
        rule_id.push_str("+sticky_root");
        return;
    }

    if *root_model == prior.root_model {
        *sticky_kept = true;
        return;
    }

    // Cascade already drafts on `fast_model`, reusing its warm cache first and
    // paying the strong-model switch cost only if the judge rejects the draft.
    if *pattern == FusionWorkflowPattern::Cascade && prior.root_model == fast_model {
        *sticky_kept = true;
        return;
    }

    if should_upgrade_to_strong(policy, prior, signals, *pattern, effective_switch_margin) {
        *switched_from = Some(prior.root_model.clone());
    } else {
        *root_model = prior.root_model.clone();
        *sticky_kept = true;
        rule_id.push_str("+sticky_root");
    }
}

fn should_upgrade_to_strong(
    policy: &FusionPolicy,
    prior: &FusionSessionState,
    signals: TurnSignals,
    pattern: FusionWorkflowPattern,
    effective_switch_margin: u8,
) -> bool {
    let complexity_jump = signals.complexity.saturating_sub(prior.last_complexity);
    let shape_bias = if prior.last_pattern == FusionWorkflowPattern::Single
        && pattern == FusionWorkflowPattern::Single
    {
        4
    } else {
        0
    };
    signals.failure_pressure >= 40
        || pattern == FusionWorkflowPattern::Critique
        || complexity_jump >= effective_switch_margin.saturating_add(shape_bias)
        || signals.context_tokens_est < policy.sticky_cache_min_tokens
            && signals.complexity >= prior.last_complexity.saturating_add(12)
}

fn compute_switch_margin(policy: &FusionPolicy, context_tokens: usize, warmth: f64) -> u8 {
    let base = policy.sticky_switch_margin as f64;
    let history_ratio = if policy.sticky_cache_min_tokens == 0 {
        0.0
    } else {
        (context_tokens as f64 / policy.sticky_cache_min_tokens as f64).min(3.0)
    };
    let cost_scale = (policy.cost_weight_pct as f64 / 100.0).clamp(0.4, 2.5);
    let extra = history_ratio * warmth * 12.0 * cost_scale;
    (base + extra).round().clamp(5.0, 90.0) as u8
}

#[allow(clippy::too_many_arguments)]
fn apply_health_checks(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    policy: &FusionPolicy,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    probes: &mut TurnProbes,
) {
    match plan.pattern {
        FusionWorkflowPattern::Single => {
            apply_single_health(
                executor,
                runtime,
                profile,
                fast_model,
                sticky_root,
                plan,
                probes,
            );
        }
        FusionWorkflowPattern::Cascade => {
            apply_cascade_health(
                executor,
                runtime,
                profile,
                fast_model,
                sticky_root,
                plan,
                probes,
            );
        }
        FusionWorkflowPattern::Critique => {
            apply_critique_health(
                executor,
                runtime,
                profile,
                policy,
                fast_model,
                sticky_root,
                plan,
                probes,
            );
        }
    }
}

fn apply_single_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    probes: &mut TurnProbes,
) {
    let check = evaluate_model_health(executor, runtime, &plan.root_model, probes);
    if check.health == ModelHealth::Healthy {
        return;
    }
    if let Some(reason) = check.reason {
        plan.skipped_models.push((plan.root_model.clone(), reason));
    }
    let Some((replacement, health)) = rank_healthy_single(
        executor,
        runtime,
        profile,
        fast_model,
        sticky_root,
        Some(&plan.root_model),
        plan.signals,
        &plan.image_capabilities,
        &mut plan.skipped_models,
        probes,
    ) else {
        plan.fallback_reason = Some(format!(
            "all configured models appear unhealthy; attempting {}",
            plan.root_model
        ));
        plan.rule_id.push_str("+health_fallback");
        return;
    };
    let tier = health_tier_label(health);
    plan.fallback_reason = Some(format!(
        "root {} unhealthy; switched to {tier} single {replacement}",
        plan.root_model
    ));
    plan.root_model = replacement;
    sync_sticky_flag(plan, sticky_root);
    plan.rule_id.push_str("+health_fallback");
}

fn apply_cascade_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    probes: &mut TurnProbes,
) {
    let draft_model = plan
        .draft_model
        .clone()
        .unwrap_or_else(|| fast_model.to_owned());
    if draft_model == plan.root_model {
        plan.pattern = FusionWorkflowPattern::Single;
        plan.draft_model = None;
        plan.judge_model = None;
        apply_single_health(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            probes,
        );
        return;
    }
    let draft_check = evaluate_model_health(executor, runtime, &draft_model, probes);
    let judge_ref = plan
        .judge_model
        .clone()
        .unwrap_or_else(|| profile.judge_model.clone());
    let judge_check = evaluate_model_health(executor, runtime, &judge_ref, probes);
    let root_check = evaluate_model_health(executor, runtime, &plan.root_model, probes);

    if draft_check.health != ModelHealth::Healthy
        || judge_check.health != ModelHealth::Healthy
        || root_check.health != ModelHealth::Healthy
    {
        record_unhealthy_skip(&mut plan.skipped_models, &draft_model, draft_check);
        record_unhealthy_skip(&mut plan.skipped_models, &judge_ref, judge_check);
        record_unhealthy_skip(&mut plan.skipped_models, &plan.root_model, root_check);
        degrade_to_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            "cascade model unhealthy",
            probes,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_critique_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    policy: &FusionPolicy,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    probes: &mut TurnProbes,
) {
    let root_check = evaluate_model_health(executor, runtime, &plan.root_model, probes);
    if root_check.health != ModelHealth::Healthy {
        record_unhealthy_skip(&mut plan.skipped_models, &plan.root_model, root_check);
        degrade_to_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            "critique root unhealthy",
            probes,
        );
        return;
    }
    let critics = select_critics(
        executor,
        runtime,
        profile,
        &plan.root_model,
        policy.max_critics,
        &mut plan.skipped_models,
        probes,
    );
    if critics.is_empty() {
        degrade_to_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            "no healthy critic models available",
            probes,
        );
    } else {
        plan.critic_models = critics;
    }
}

fn record_unhealthy_skip(
    skipped: &mut Vec<(String, String)>,
    model: &str,
    check: super::health::ModelHealthCheck,
) {
    if check.health != ModelHealth::Healthy
        && let Some(reason) = check.reason
        && !skipped.iter().any(|(existing, _)| existing == model)
    {
        skipped.push((model.to_owned(), reason));
    }
}

#[allow(clippy::too_many_arguments)]
fn degrade_to_single(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    cause: &str,
    probes: &mut TurnProbes,
) {
    let replacement = rank_healthy_single(
        executor,
        runtime,
        profile,
        fast_model,
        sticky_root,
        None,
        plan.signals,
        &plan.image_capabilities,
        &mut plan.skipped_models,
        probes,
    );
    plan.pattern = FusionWorkflowPattern::Single;
    plan.draft_model = None;
    plan.judge_model = None;
    plan.critic_models.clear();
    if let Some((single, health)) = replacement {
        let tier = health_tier_label(health);
        plan.root_model = single.clone();
        plan.fallback_reason = Some(format!("{cause}; fell back to {tier} single {single}"));
    } else {
        plan.fallback_reason = Some(format!(
            "{cause}; no healthy single available, attempting {}",
            plan.root_model
        ));
    }
    sync_sticky_flag(plan, sticky_root);
    plan.rule_id.push_str("+health_fallback");
}

fn health_tier_label(health: ModelHealth) -> &'static str {
    match health {
        ModelHealth::Healthy => "healthy",
        ModelHealth::Degraded => "degraded",
        ModelHealth::Unhealthy => "primary",
    }
}

fn sync_sticky_flag(plan: &mut TurnPlan, sticky_root: Option<&str>) {
    plan.switched_from = sticky_root
        .filter(|root| *root != plan.root_model)
        .map(str::to_owned);
    plan.sticky_kept = sticky_root == Some(plan.root_model.as_str());
    if !plan.sticky_kept
        && let Some(rule_id) = plan.rule_id.strip_suffix("+sticky_root")
    {
        plan.rule_id.truncate(rule_id.len());
    }
}
