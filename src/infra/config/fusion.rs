use std::collections::HashSet;

use chrono::{Local, Timelike};
use serde::{Deserialize, Serialize};

use crate::provider::ProviderRegistry;

pub const FUSION_MODEL_PREFIX: &str = "auto/";
/// Entry prefix used before routes moved to `auto/`; still resolved.
pub const LEGACY_FUSION_MODEL_PREFIX: &str = "mixin/fusion/";
pub const OFFICIAL_MODEL_PREFIX: &str = "official:";
pub const FUSION_POLICY_VERSION: u32 = 1;
pub const MAX_FUSION_POLICY_RULES: usize = 64;
pub const MAX_FUSION_CRITICS: usize = 3;
pub const MAX_FUSION_COST_WEIGHT_PCT: u16 = 1_000;
pub const VALID_FUSION_REASONING_EFFORTS: [&str; 7] =
    ["none", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionMode {
    #[default]
    Orchestration,
    TimeRotation,
}

/// Effort tier controlling cost weight, allowed workflow patterns, and
/// reasoning depth across adaptive Fusion turns.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionEffort {
    /// Everyday edits, questions, and quick fixes; strongly favors fast single
    /// turns and lightweight cascades.
    Standard,
    /// Balanced default for feature work and debugging: single for routine
    /// turns, cascade for verifiable edits, critique for hard multi-step tasks.
    #[default]
    High,
    /// Deep multi-step refactors, migrations, and hard terminal tasks; opens
    /// multi-critic review and highest reasoning effort while keeping trivial
    /// turns inexpensive.
    Max,
}

impl FusionEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// Per-turn workflow pattern chosen by the adaptive Fusion decision table.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionWorkflowPattern {
    /// One root model handles the turn directly.
    Single,
    /// Efficient model drafts, read-only judge scores 1..=5, accept >= threshold
    /// or escalate to the strong model to repair.
    Cascade,
    /// Root model drafts, up to 3 cross-family critics review in parallel, and
    /// the original root model revises (or short-circuits when approved).
    Critique,
}

impl FusionWorkflowPattern {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Cascade => "cascade",
            Self::Critique => "critique",
        }
    }
}

/// Logical model slot referenced by a decision rule.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionModelRole {
    /// Efficient model (`fast_model` or cheapest non-final candidate).
    Fast,
    /// Strong primary model (`final_model`).
    #[default]
    Strong,
}

/// One ordered rule in a Fusion policy decision table.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct FusionDecisionRule {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_complexity: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_complexity: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_verifiability: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_verifiability: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_failure_pressure: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_context_tokens: Option<usize>,
    pub pattern: FusionWorkflowPattern,
    #[serde(default)]
    pub root_role: FusionModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub critic_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_effort: Option<String>,
}

/// Versioned policy-as-data table validated at startup and config save.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct FusionPolicy {
    #[serde(default = "default_policy_version")]
    pub version: u32,
    /// Relative cost weight in percent (higher = stronger preference for fast
    /// models and cache stickiness; 0..=1000).
    #[serde(default = "default_cost_weight_pct")]
    pub cost_weight_pct: u16,
    /// Minimum 1..=5 judge score required to accept a Cascade draft directly.
    #[serde(default = "default_cascade_accept_score")]
    pub cascade_accept_score: u8,
    /// Maximum cross-family critics invoked per Critique turn (1..=3).
    #[serde(default = "default_max_critics")]
    pub max_critics: usize,
    /// Estimated history tokens above which switching the root model pays a
    /// prompt-cache penalty.
    #[serde(default = "default_sticky_cache_min_tokens")]
    pub sticky_cache_min_tokens: usize,
    /// Complexity jump needed to justify switching away from a warm root model.
    #[serde(default = "default_sticky_switch_margin")]
    pub sticky_switch_margin: u8,
    /// Ordered decision rules evaluated top-to-bottom; first match wins.
    pub rules: Vec<FusionDecisionRule>,
}

impl FusionPolicy {
    pub fn default_for_effort(effort: FusionEffort) -> Self {
        match effort {
            FusionEffort::Standard => Self {
                version: FUSION_POLICY_VERSION,
                cost_weight_pct: 180,
                cascade_accept_score: 3,
                max_critics: 1,
                sticky_cache_min_tokens: 2_000,
                sticky_switch_margin: 30,
                rules: vec![
                    rule(
                        "std.recovery_cascade",
                        FusionWorkflowPattern::Cascade,
                        FusionModelRole::Strong,
                    )
                    .min_failure_pressure(40)
                    .efforts(Some("medium"), Some("low"), None, Some("low")),
                    rule(
                        "std.hard_verifiable_cascade",
                        FusionWorkflowPattern::Cascade,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(60)
                    .min_verifiability(40)
                    .efforts(Some("high"), Some("medium"), None, Some("low")),
                    rule(
                        "std.deep_single_strong",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(75)
                    .efforts(Some("medium"), None, None, None),
                    rule(
                        "std.medium_single_fast",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Fast,
                    )
                    .min_complexity(35)
                    .efforts(Some("medium"), None, None, None),
                    rule(
                        "std.routine_single_fast",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Fast,
                    )
                    .efforts(Some("low"), None, None, None),
                ],
            },
            FusionEffort::High => Self {
                version: FUSION_POLICY_VERSION,
                cost_weight_pct: 100,
                cascade_accept_score: 3,
                max_critics: 2,
                sticky_cache_min_tokens: 3_000,
                sticky_switch_margin: 22,
                rules: vec![
                    rule(
                        "high.complex_verifiable_critique",
                        FusionWorkflowPattern::Critique,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(68)
                    .min_verifiability(45)
                    .efforts(Some("high"), None, Some("medium"), None),
                    rule(
                        "high.recovery_critique",
                        FusionWorkflowPattern::Critique,
                        FusionModelRole::Strong,
                    )
                    .min_failure_pressure(55)
                    .min_verifiability(35)
                    .efforts(Some("high"), None, Some("medium"), None),
                    rule(
                        "high.verifiable_cascade",
                        FusionWorkflowPattern::Cascade,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(38)
                    .min_verifiability(30)
                    .efforts(Some("high"), Some("medium"), None, Some("low")),
                    rule(
                        "high.recovery_cascade",
                        FusionWorkflowPattern::Cascade,
                        FusionModelRole::Strong,
                    )
                    .min_failure_pressure(30)
                    .efforts(Some("high"), Some("medium"), None, Some("low")),
                    rule(
                        "high.conversational_complex_single",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(60)
                    .efforts(Some("high"), None, None, None),
                    rule(
                        "high.moderate_single",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(32)
                    .efforts(Some("medium"), None, None, None),
                    rule(
                        "high.routine_single_fast",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Fast,
                    )
                    .efforts(Some("low"), None, None, None),
                ],
            },
            FusionEffort::Max => Self {
                version: FUSION_POLICY_VERSION,
                cost_weight_pct: 50,
                cascade_accept_score: 4,
                max_critics: MAX_FUSION_CRITICS,
                sticky_cache_min_tokens: 6_000,
                sticky_switch_margin: 15,
                rules: vec![
                    rule(
                        "max.hard_verifiable_critique",
                        FusionWorkflowPattern::Critique,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(55)
                    .min_verifiability(35)
                    .efforts(Some("xhigh"), None, Some("high"), None),
                    rule(
                        "max.recovery_critique",
                        FusionWorkflowPattern::Critique,
                        FusionModelRole::Strong,
                    )
                    .min_failure_pressure(35)
                    .efforts(Some("xhigh"), None, Some("high"), None),
                    rule(
                        "max.verifiable_cascade",
                        FusionWorkflowPattern::Cascade,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(30)
                    .min_verifiability(25)
                    .efforts(
                        Some("xhigh"),
                        Some("medium"),
                        None,
                        Some("medium"),
                    ),
                    rule(
                        "max.complex_single_strong",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(50)
                    .efforts(Some("xhigh"), None, None, None),
                    rule(
                        "max.moderate_single_strong",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Strong,
                    )
                    .min_complexity(25)
                    .efforts(Some("high"), None, None, None),
                    rule(
                        "max.routine_single_fast",
                        FusionWorkflowPattern::Single,
                        FusionModelRole::Fast,
                    )
                    .efforts(Some("low"), None, None, None),
                ],
            },
        }
    }

    pub fn validate(&self, profile_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == FUSION_POLICY_VERSION,
            "fusion profile {profile_id} policy version {} is unsupported (expected {FUSION_POLICY_VERSION})",
            self.version
        );
        anyhow::ensure!(
            self.cost_weight_pct <= MAX_FUSION_COST_WEIGHT_PCT,
            "fusion profile {profile_id} policy cost_weight_pct must be between 0 and {MAX_FUSION_COST_WEIGHT_PCT}"
        );
        anyhow::ensure!(
            (1..=5).contains(&self.cascade_accept_score),
            "fusion profile {profile_id} policy cascade_accept_score must be between 1 and 5"
        );
        anyhow::ensure!(
            (1..=MAX_FUSION_CRITICS).contains(&self.max_critics),
            "fusion profile {profile_id} policy max_critics must be between 1 and {MAX_FUSION_CRITICS}"
        );
        anyhow::ensure!(
            self.sticky_switch_margin <= 100,
            "fusion profile {profile_id} policy sticky_switch_margin must be between 0 and 100"
        );
        anyhow::ensure!(
            !self.rules.is_empty() && self.rules.len() <= MAX_FUSION_POLICY_RULES,
            "fusion profile {profile_id} policy must define between 1 and {MAX_FUSION_POLICY_RULES} rules"
        );
        let mut rule_ids = HashSet::with_capacity(self.rules.len());
        for rule in &self.rules {
            validate_decision_rule(profile_id, rule, &mut rule_ids)?;
        }
        anyhow::ensure!(
            self.rules
                .last()
                .is_some_and(FusionDecisionRule::is_unconditional),
            "fusion profile {profile_id} policy must end with an unconditional fallback rule"
        );
        Ok(())
    }
}

impl FusionDecisionRule {
    pub fn is_unconditional(&self) -> bool {
        self.min_complexity.is_none()
            && self.max_complexity.is_none()
            && self.min_verifiability.is_none()
            && self.max_verifiability.is_none()
            && self.min_failure_pressure.is_none()
            && self.require_tools.is_none()
            && self.min_context_tokens.is_none()
    }
}

fn validate_decision_rule<'a>(
    profile_id: &str,
    rule: &'a FusionDecisionRule,
    rule_ids: &mut HashSet<&'a str>,
) -> anyhow::Result<()> {
    let rule_id = rule.id.trim();
    anyhow::ensure!(
        !rule_id.is_empty(),
        "fusion profile {profile_id} policy contains an empty rule id"
    );
    anyhow::ensure!(
        rule_ids.insert(rule_id),
        "fusion profile {profile_id} policy contains duplicate rule id: {rule_id}"
    );
    validate_score_bounds(
        profile_id,
        rule_id,
        "complexity",
        rule.min_complexity,
        rule.max_complexity,
    )?;
    validate_score_bounds(
        profile_id,
        rule_id,
        "verifiability",
        rule.min_verifiability,
        rule.max_verifiability,
    )?;
    if let Some(min_failure) = rule.min_failure_pressure {
        anyhow::ensure!(
            min_failure <= 100,
            "fusion profile {profile_id} policy rule {rule_id} min_failure_pressure must be <= 100"
        );
    }
    for (field, effort) in [
        ("root_effort", rule.root_effort.as_deref()),
        ("draft_effort", rule.draft_effort.as_deref()),
        ("critic_effort", rule.critic_effort.as_deref()),
        ("judge_effort", rule.judge_effort.as_deref()),
    ] {
        if let Some(effort) = effort {
            anyhow::ensure!(
                VALID_FUSION_REASONING_EFFORTS.contains(&effort),
                "fusion profile {profile_id} policy rule {rule_id} has unsupported {field}: {effort}"
            );
        }
    }
    Ok(())
}

impl FusionDecisionRule {
    fn min_complexity(mut self, value: u8) -> Self {
        self.min_complexity = Some(value);
        self
    }

    fn min_verifiability(mut self, value: u8) -> Self {
        self.min_verifiability = Some(value);
        self
    }

    fn min_failure_pressure(mut self, value: u8) -> Self {
        self.min_failure_pressure = Some(value);
        self
    }

    fn efforts(
        mut self,
        root: Option<&str>,
        draft: Option<&str>,
        critic: Option<&str>,
        judge: Option<&str>,
    ) -> Self {
        self.root_effort = root.map(str::to_owned);
        self.draft_effort = draft.map(str::to_owned);
        self.critic_effort = critic.map(str::to_owned);
        self.judge_effort = judge.map(str::to_owned);
        self
    }
}

fn rule(
    id: &str,
    pattern: FusionWorkflowPattern,
    root_role: FusionModelRole,
) -> FusionDecisionRule {
    FusionDecisionRule {
        id: id.to_owned(),
        min_complexity: None,
        max_complexity: None,
        min_verifiability: None,
        max_verifiability: None,
        min_failure_pressure: None,
        require_tools: None,
        min_context_tokens: None,
        pattern,
        root_role,
        root_effort: None,
        draft_effort: None,
        critic_effort: None,
        judge_effort: None,
    }
}

fn validate_score_bounds(
    profile_id: &str,
    rule_id: &str,
    dimension: &str,
    min: Option<u8>,
    max: Option<u8>,
) -> anyhow::Result<()> {
    if let Some(min) = min {
        anyhow::ensure!(
            min <= 100,
            "fusion profile {profile_id} policy rule {rule_id} min_{dimension} must be <= 100"
        );
    }
    if let Some(max) = max {
        anyhow::ensure!(
            max <= 100,
            "fusion profile {profile_id} policy rule {rule_id} max_{dimension} must be <= 100"
        );
    }
    if let (Some(min), Some(max)) = (min, max) {
        anyhow::ensure!(
            min <= max,
            "fusion profile {profile_id} policy rule {rule_id} min_{dimension} ({min}) exceeds max_{dimension} ({max})"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct FusionTimeRoute {
    pub start_minute: u16,
    pub end_minute: u16,
    pub model: String,
}

impl FusionTimeRoute {
    fn contains(&self, minute: u16) -> bool {
        if self.start_minute < self.end_minute {
            (self.start_minute..self.end_minute).contains(&minute)
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CriticToolsConfig {
    /// Explicit opt-in for read-only host workspace tools during Critique
    /// review. Defaults to `false` so remote models never gain filesystem access
    /// unless explicitly enabled and authorized.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: usize,
    #[serde(default = "default_max_calls_per_model")]
    pub max_calls_per_model: usize,
    /// Explicit allowlist of canonical host directories that Critique tools are
    /// authorized to read. When empty, host tools remain disabled unless a
    /// trusted loopback host header explicitly names the workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_roots: Vec<String>,
    /// Optional allowlist of models authorized to receive host workspace file
    /// contents via read-only tools. Empty means any model in this profile once
    /// the workspace itself is authorized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_models: Vec<String>,
}

impl CriticToolsConfig {
    pub fn allows_model(&self, model: &str) -> bool {
        self.allowed_models.is_empty() || self.allowed_models.iter().any(|allowed| allowed == model)
    }
}

impl Default for CriticToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_rounds: default_max_rounds(),
            max_calls_per_model: default_max_calls_per_model(),
            allowed_roots: Vec::new(),
            allowed_models: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct FusionProfile {
    pub id: String,
    #[serde(default)]
    pub mode: FusionMode,
    #[serde(default)]
    pub effort: FusionEffort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<String>,
    #[serde(default)]
    pub time_routes: Vec<FusionTimeRoute>,
    #[serde(alias = "panel_models")]
    pub critic_models: Vec<String>,
    pub judge_model: String,
    pub final_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<FusionPolicy>,
    #[serde(default = "default_min_successful")]
    pub min_successful: usize,
    #[serde(default = "default_max_completion_tokens")]
    pub max_completion_tokens: u64,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_true")]
    pub show_intermediate_results: bool,
    #[serde(default, alias = "panel_tools")]
    pub critic_tools: CriticToolsConfig,
}

impl FusionProfile {
    pub fn model_slug(&self) -> String {
        format!("{FUSION_MODEL_PREFIX}{}", self.id)
    }

    pub fn effective_policy(&self) -> FusionPolicy {
        self.policy
            .clone()
            .unwrap_or_else(|| FusionPolicy::default_for_effort(self.effort))
    }

    /// Fallback efficient model when no pricing-based selection overrides it.
    pub fn fallback_fast_model(&self) -> &str {
        if let Some(fast) = self.fast_model.as_deref()
            && !fast.trim().is_empty()
        {
            return fast;
        }
        self.critic_models
            .iter()
            .find(|model| model.as_str() != self.final_model.as_str())
            .map_or(self.final_model.as_str(), String::as_str)
    }

    /// All provider/official model references used by this profile.
    pub fn referenced_models(&self) -> Vec<&str> {
        match self.mode {
            FusionMode::Orchestration => self
                .critic_models
                .iter()
                .map(String::as_str)
                .chain(
                    self.fast_model
                        .as_deref()
                        .filter(|model| !model.trim().is_empty()),
                )
                .chain([self.judge_model.as_str(), self.final_model.as_str()])
                .collect(),
            FusionMode::TimeRotation => self
                .time_routes
                .iter()
                .map(|route| route.model.as_str())
                .chain([self.final_model.as_str()])
                .collect(),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let id = self.id.trim();
        if id.is_empty() || id.contains('/') {
            anyhow::bail!("fusion profile id must be non-empty and cannot contain '/'");
        }
        if self.max_completion_tokens == 0 {
            anyhow::bail!("fusion profile {id} max_completion_tokens must be greater than zero");
        }
        if self.timeout_ms == 0 {
            anyhow::bail!("fusion profile {id} timeout_ms must be greater than zero");
        }
        match self.mode {
            FusionMode::Orchestration => self.validate_orchestration(id),
            FusionMode::TimeRotation => self.validate_time_rotation(id),
        }
    }

    pub fn active_model_at_minute(&self, minute: u16) -> &str {
        if self.mode == FusionMode::TimeRotation {
            return self
                .time_routes
                .iter()
                .find(|route| route.contains(minute))
                .map_or(self.final_model.as_str(), |route| route.model.as_str());
        }
        &self.final_model
    }

    pub fn active_model_now(&self) -> &str {
        let now = Local::now();
        self.active_model_at_minute((now.hour() * 60 + now.minute()) as u16)
    }

    fn validate_orchestration(&self, id: &str) -> anyhow::Result<()> {
        if !(1..=8).contains(&self.critic_models.len()) {
            anyhow::bail!("fusion profile {id} must configure between 1 and 8 critic models");
        }
        for model in self
            .critic_models
            .iter()
            .map(String::as_str)
            .chain(self.fast_model.as_deref())
            .chain([self.judge_model.as_str(), self.final_model.as_str()])
        {
            validate_model_reference(id, model)?;
        }
        if self.min_successful == 0 || self.min_successful > self.critic_models.len() {
            anyhow::bail!(
                "fusion profile {id} min_successful must be between 1 and the critic model count"
            );
        }
        if self.critic_tools.enabled
            && (self.critic_tools.max_rounds == 0 || self.critic_tools.max_calls_per_model == 0)
        {
            anyhow::bail!(
                "fusion profile {id} critic tool limits must be greater than zero when tools are enabled"
            );
        }
        for root in &self.critic_tools.allowed_roots {
            let trimmed = root.trim();
            anyhow::ensure!(
                !trimmed.is_empty() && std::path::Path::new(trimmed).is_absolute(),
                "fusion profile {id} critic_tools.allowed_roots entries must be non-empty absolute paths"
            );
        }
        for model in &self.critic_tools.allowed_models {
            validate_model_reference(id, model)?;
        }
        self.effective_policy().validate(id)?;
        Ok(())
    }

    fn validate_time_rotation(&self, id: &str) -> anyhow::Result<()> {
        validate_model_reference(id, &self.final_model)?;
        if self.time_routes.is_empty() || self.time_routes.len() > 24 {
            anyhow::bail!("fusion profile {id} must configure between 1 and 24 time routes");
        }
        let mut occupied = [false; 1_440];
        for route in &self.time_routes {
            if route.start_minute >= 1_440
                || route.end_minute >= 1_440
                || route.start_minute == route.end_minute
            {
                anyhow::bail!("fusion profile {id} contains an invalid time range");
            }
            validate_model_reference(id, &route.model)?;
            for (minute, is_occupied) in occupied.iter_mut().enumerate() {
                if route.contains(minute as u16) && std::mem::replace(is_occupied, true) {
                    anyhow::bail!("fusion profile {id} contains overlapping time routes");
                }
            }
        }
        Ok(())
    }
}

fn validate_model_reference(profile_id: &str, model: &str) -> anyhow::Result<()> {
    if model.trim().is_empty() {
        anyhow::bail!("fusion profile {profile_id} contains an empty model name");
    }
    let canonical = model.strip_prefix(OFFICIAL_MODEL_PREFIX).unwrap_or(model);
    if canonical.starts_with(FUSION_MODEL_PREFIX)
        || canonical.starts_with(LEGACY_FUSION_MODEL_PREFIX)
    {
        anyhow::bail!(
            "fusion profile {profile_id} cannot recursively reference fusion model {model}"
        );
    }
    Ok(())
}

pub fn validate_fusion_profiles(profiles: &[FusionProfile]) -> anyhow::Result<()> {
    let mut ids = HashSet::with_capacity(profiles.len());
    for profile in profiles {
        profile.validate()?;
        if !ids.insert(profile.id.as_str()) {
            anyhow::bail!("duplicate fusion profile id: {}", profile.id);
        }
    }
    Ok(())
}

pub fn validate_fusion_model_references(
    profiles: &[FusionProfile],
    providers: &ProviderRegistry,
) -> anyhow::Result<()> {
    let default = providers
        .providers()
        .iter()
        .find(|provider| provider.definition().is_default_account_binding());
    for profile in profiles {
        for reference in profile.referenced_models() {
            if let Some(official_model) = reference.strip_prefix(OFFICIAL_MODEL_PREFIX) {
                anyhow::ensure!(
                    !official_model.trim().is_empty(),
                    "fusion profile {} contains an empty official model reference",
                    profile.id
                );
                if let Some(provider) = default {
                    super::validate_official_model_selection(
                        provider.definition(),
                        official_model,
                    )?;
                }
                continue;
            }
            anyhow::ensure!(
                !reference.starts_with(FUSION_MODEL_PREFIX)
                    && !reference.starts_with(LEGACY_FUSION_MODEL_PREFIX),
                "fusion profile {} cannot recursively reference fusion model {}",
                profile.id,
                reference
            );
            anyhow::ensure!(
                providers.resolve(reference).is_some(),
                "fusion profile {} references unavailable provider model {}",
                profile.id,
                reference
            );
        }
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

const fn default_min_successful() -> usize {
    1
}

const fn default_max_completion_tokens() -> u64 {
    // The high manual-thinking tier consumes up to 8192 tokens before a
    // visible verdict. Keep a further 2048 for the review itself.
    8192 + 2048
}

const fn default_timeout_ms() -> u64 {
    300_000
}

const fn default_max_rounds() -> usize {
    16
}

const fn default_max_calls_per_model() -> usize {
    64
}

const fn default_policy_version() -> u32 {
    FUSION_POLICY_VERSION
}

const fn default_cost_weight_pct() -> u16 {
    100
}

const fn default_cascade_accept_score() -> u8 {
    3
}

const fn default_max_critics() -> usize {
    2
}

const fn default_sticky_cache_min_tokens() -> usize {
    3_000
}

const fn default_sticky_switch_margin() -> u8 {
    22
}
