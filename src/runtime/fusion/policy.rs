use std::time::Instant;

use serde_json::Value;

use crate::config::{
    FusionDecisionRule, FusionEffort, FusionModelRole, FusionPolicy, FusionProfile,
    FusionWorkflowPattern,
};
use crate::gateway::{GatewayExecutor, UpstreamRouting};

use super::health::{
    ModelHealth, evaluate_model_health, rank_healthy_single, resolve_fast_model, select_critics,
};
use super::scorer::{TurnSignals, score_turn};
use super::session::{FusionRuntime, FusionSessionState};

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
}

/// Evaluates the turn on the recent conversation, walks the profile's decision
/// table, applies prompt-cache root stickiness, and verifies live model health.
pub(super) fn plan_turn(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    body: &Value,
    routing: Option<&UpstreamRouting>,
) -> TurnPlan {
    let signals = score_turn(body);
    let policy = profile.effective_policy();
    let rule = match_rule(&policy, signals);
    let fast_model = resolve_fast_model(executor, runtime, profile);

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

    if let Some(prior) = prior.as_ref() {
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
        judge_model: matches!(
            pattern,
            FusionWorkflowPattern::Cascade | FusionWorkflowPattern::Panel
        )
        .then(|| profile.judge_model.clone()),
        judge_effort,
        critic_models: Vec::new(),
        critic_effort,
        cascade_accept_score: policy.cascade_accept_score,
        sticky_kept,
        switched_from,
        skipped_models: Vec::new(),
        fallback_reason: None,
    };

    apply_health_checks(
        executor,
        runtime,
        profile,
        &policy,
        &fast_model,
        prior.as_ref().map(|state| state.root_model.as_str()),
        &mut plan,
    );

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

    plan
}

fn match_rule(policy: &FusionPolicy, signals: TurnSignals) -> &FusionDecisionRule {
    policy
        .rules
        .iter()
        .find(|rule| rule_matches(rule, signals))
        .or_else(|| policy.rules.last())
        .unwrap_or(&policy.rules[0])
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
) {
    // Only consider preserving a prior root model that is still configured and healthy.
    let prior_allowed = profile
        .referenced_models()
        .iter()
        .any(|model| *model == prior.root_model);
    if !prior_allowed {
        return;
    }
    if evaluate_model_health(executor, runtime, &prior.root_model).health != ModelHealth::Healthy {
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
    // model and discarding the cached prefix. Critique / Panel still escalate
    // around the same warm root model.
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
        || matches!(
            pattern,
            FusionWorkflowPattern::Critique | FusionWorkflowPattern::Panel
        )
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

fn apply_health_checks(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    policy: &FusionPolicy,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
) {
    match plan.pattern {
        FusionWorkflowPattern::Single => {
            apply_single_health(executor, runtime, profile, fast_model, sticky_root, plan);
        }
        FusionWorkflowPattern::Cascade => {
            apply_cascade_health(executor, runtime, profile, fast_model, sticky_root, plan);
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
            );
        }
        FusionWorkflowPattern::Panel => {
            apply_panel_health(executor, runtime, profile, fast_model, sticky_root, plan);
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
) {
    let check = evaluate_model_health(executor, runtime, &plan.root_model);
    if check.health == ModelHealth::Healthy {
        return;
    }
    if let Some(reason) = check.reason {
        plan.skipped_models.push((plan.root_model.clone(), reason));
    }
    let Some(replacement) = rank_healthy_single(
        executor,
        runtime,
        profile,
        fast_model,
        sticky_root,
        Some(&plan.root_model),
        plan.signals,
        &mut plan.skipped_models,
    ) else {
        plan.fallback_reason = Some(format!(
            "all configured models appear unhealthy; attempting {}",
            plan.root_model
        ));
        plan.rule_id.push_str("+health_fallback");
        return;
    };
    let tier = health_tier_label(executor, runtime, &replacement);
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
) {
    let draft_model = plan
        .draft_model
        .clone()
        .unwrap_or_else(|| fast_model.to_owned());
    if draft_model == plan.root_model {
        plan.pattern = FusionWorkflowPattern::Single;
        plan.draft_model = None;
        plan.judge_model = None;
        apply_single_health(executor, runtime, profile, fast_model, sticky_root, plan);
        return;
    }
    let draft_check = evaluate_model_health(executor, runtime, &draft_model);
    let judge_ref = plan
        .judge_model
        .clone()
        .unwrap_or_else(|| profile.judge_model.clone());
    let judge_check = evaluate_model_health(executor, runtime, &judge_ref);
    let root_check = evaluate_model_health(executor, runtime, &plan.root_model);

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
        );
    }
}

fn apply_critique_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    policy: &FusionPolicy,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
) {
    let root_check = evaluate_model_health(executor, runtime, &plan.root_model);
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
    );
    if critics.is_empty() {
        degrade_to_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            "no healthy cross-family or panel critics available",
        );
    } else {
        plan.critic_models = critics;
    }
}

fn apply_panel_health(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
) {
    let mut healthy_panels = Vec::new();
    for model in &profile.panel_models {
        let check = evaluate_model_health(executor, runtime, model);
        if check.health == ModelHealth::Unhealthy {
            if let Some(reason) = check.reason {
                plan.skipped_models.push((model.clone(), reason));
            }
        } else {
            healthy_panels.push(model.clone());
        }
    }
    if healthy_panels.is_empty() {
        degrade_to_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            plan,
            "all panel models unhealthy",
        );
        return;
    }
    plan.critic_models = healthy_panels;
    let root_check = evaluate_model_health(executor, runtime, &plan.root_model);
    if root_check.health == ModelHealth::Unhealthy {
        record_unhealthy_skip(&mut plan.skipped_models, &plan.root_model, root_check);
        if let Some(replacement) = rank_healthy_single(
            executor,
            runtime,
            profile,
            fast_model,
            sticky_root,
            Some(&plan.root_model),
            plan.signals,
            &mut plan.skipped_models,
        ) {
            plan.root_model = replacement;
            sync_sticky_flag(plan, sticky_root);
            plan.fallback_reason = Some(format!(
                "panel final model unhealthy; reassigned to {}",
                plan.root_model
            ));
        }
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

fn degrade_to_single(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    profile: &FusionProfile,
    fast_model: &str,
    sticky_root: Option<&str>,
    plan: &mut TurnPlan,
    cause: &str,
) {
    let replacement = rank_healthy_single(
        executor,
        runtime,
        profile,
        fast_model,
        sticky_root,
        None,
        plan.signals,
        &mut plan.skipped_models,
    );
    plan.pattern = FusionWorkflowPattern::Single;
    plan.draft_model = None;
    plan.judge_model = None;
    plan.critic_models.clear();
    if let Some(single) = replacement {
        let tier = health_tier_label(executor, runtime, &single);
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

fn health_tier_label(
    executor: &GatewayExecutor,
    runtime: &FusionRuntime,
    model: &str,
) -> &'static str {
    match evaluate_model_health(executor, runtime, model).health {
        ModelHealth::Healthy => "healthy",
        ModelHealth::Degraded => "degraded",
        ModelHealth::Unhealthy => "primary",
    }
}

fn sync_sticky_flag(plan: &mut TurnPlan, sticky_root: Option<&str>) {
    if sticky_root != Some(plan.root_model.as_str()) {
        plan.sticky_kept = false;
    }
}
