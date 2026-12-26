use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::time::Instant;

use serde::Serialize;

use crate::config::{FusionEffort, FusionProfile, FusionWorkflowPattern};

use super::policy::TurnPlan;
use super::scorer::TurnSignals;

/// Maximum concurrent sessions tracked for prompt-cache root stickiness.
const MAX_TRACKED_SESSIONS: usize = 128;
/// Maximum `(profile_id, call_id | response_id)` owner bindings retained for
/// exact continuation routing across interleaved or sessionless turns.
const MAX_TRACKED_CALL_OWNERS: usize = 1_024;
/// Maximum models tracked in the transient failure cooldown / probe map.
const MAX_TRACKED_COOLDOWNS: usize = 256;
/// Idle duration after which provider prompt caches are considered cold.
const PROMPT_CACHE_WARM_TTL: Duration = Duration::from_secs(300);
const DEFAULT_INITIAL_COOLDOWN: Duration = Duration::from_secs(30);
const DEFAULT_MAX_COOLDOWN: Duration = Duration::from_secs(120);

const GATE_PENDING: u8 = 0;
const GATE_EVALUATING: u8 = 1;
const GATE_DONE: u8 = 2;

/// RAII guard holding an in-flight final-gate evaluation claim. If the stream
/// is cancelled or dropped before [`Self::complete`] is called, the gate rolls
/// back to `GATE_PENDING` so a retried final-answer continuation is still
/// reviewed rather than silently bypassed.
pub(super) struct GateClaimGuard {
    gate: Arc<DeferredTurnGate>,
    completed: bool,
}

impl GateClaimGuard {
    pub(super) fn complete(mut self) {
        self.gate.state.store(GATE_DONE, Ordering::Release);
        self.completed = true;
    }
}

impl Drop for GateClaimGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.gate.state.compare_exchange(
                GATE_EVALUATING,
                GATE_PENDING,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

/// Deferred Cascade Judge or Critique panel plan carried across intermediate
/// tool-calling steps of a single user turn and evaluated once when the model
/// emits its final answer (no further tool calls).
#[derive(Debug)]
pub(super) struct DeferredTurnGate {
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
    pub(super) fallback_reason: Option<String>,
    pub(super) image_capabilities: HashMap<String, bool>,
    /// Original Turn-1 user task preserved for sessionless/delta continuations
    /// whose trailing `input` only contains tool outputs.
    pub(super) task_snapshot: String,
    /// Time spent awaiting the fast drafting model only. Tool execution and
    /// time between client requests must not consume the model's allowance.
    pub(super) draft_elapsed_ms: AtomicU64,
    /// Lifecycle state: `GATE_PENDING` -> `GATE_EVALUATING` -> `GATE_DONE`.
    state: AtomicU8,
}

impl DeferredTurnGate {
    pub(super) fn from_plan(plan: &TurnPlan, task_snapshot: String) -> Self {
        Self {
            policy_version: plan.policy_version,
            effort: plan.effort,
            rule_id: plan.rule_id.clone(),
            pattern: plan.pattern,
            signals: plan.signals,
            root_model: plan.root_model.clone(),
            root_effort: plan.root_effort.clone(),
            draft_model: plan.draft_model.clone(),
            draft_effort: plan.draft_effort.clone(),
            judge_model: plan.judge_model.clone(),
            judge_effort: plan.judge_effort.clone(),
            critic_models: plan.critic_models.clone(),
            critic_effort: plan.critic_effort.clone(),
            cascade_accept_score: plan.cascade_accept_score,
            sticky_kept: plan.sticky_kept,
            switched_from: plan.switched_from.clone(),
            fallback_reason: plan.fallback_reason.clone(),
            image_capabilities: plan.image_capabilities.clone(),
            task_snapshot,
            draft_elapsed_ms: AtomicU64::new(0),
            state: AtomicU8::new(GATE_PENDING),
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        self.state.load(Ordering::Acquire) == GATE_PENDING
    }

    /// Atomically transitions `GATE_PENDING -> GATE_EVALUATING` and returns a
    /// rollback-on-drop guard. Returns `None` if already evaluating or done.
    pub(super) fn try_begin_eval(self: &Arc<Self>) -> Option<GateClaimGuard> {
        self.state
            .compare_exchange(
                GATE_PENDING,
                GATE_EVALUATING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()
            .map(|_| GateClaimGuard {
                gate: Arc::clone(self),
                completed: false,
            })
    }

    /// Permanently marks this gate done on terminal failure/escalation paths.
    pub(super) fn mark_done(&self) {
        self.state.store(GATE_DONE, Ordering::Release);
    }

    pub(super) fn to_final_plan(&self) -> TurnPlan {
        TurnPlan {
            policy_version: self.policy_version,
            effort: self.effort,
            rule_id: format!("{}+final_gate", self.rule_id),
            pattern: self.pattern,
            signals: self.signals,
            root_model: self.root_model.clone(),
            root_effort: self.root_effort.clone(),
            draft_model: self.draft_model.clone(),
            draft_effort: self.draft_effort.clone(),
            judge_model: self.judge_model.clone(),
            judge_effort: self.judge_effort.clone(),
            critic_models: self.critic_models.clone(),
            critic_effort: self.critic_effort.clone(),
            cascade_accept_score: self.cascade_accept_score,
            sticky_kept: self.sticky_kept,
            switched_from: self.switched_from.clone(),
            skipped_models: Vec::new(),
            fallback_reason: self.fallback_reason.clone(),
            image_capabilities: self.image_capabilities.clone(),
            _probe_guards: Vec::new(),
        }
    }
}

/// A tool result continues either drafting or the already reviewed repair.
/// Only the former can trigger a review. Repair text is never carried over a
/// credential reset or stored in the shared call-owner table.
#[derive(Clone)]
pub(super) enum PendingStep {
    Review(Arc<DeferredTurnGate>),
    Repair {
        client: String,
        context_hash_key: String,
        task_id: uuid::Uuid,
        plan: Arc<TurnPlan>,
        feedback: Arc<str>,
    },
}

/// Remembered session state used to preserve prompt-cache prefixes across turns.
#[derive(Clone)]
pub(super) struct FusionSessionState {
    seq: u64,
    pub(super) root_model: String,
    pub(super) last_pattern: FusionWorkflowPattern,
    pub(super) turns_on_root: u32,
    pub(super) last_complexity: u8,
    pub(super) last_context_tokens: usize,
    pub(super) last_updated: Instant,
    pub(super) pending: Option<PendingStep>,
    pub(super) pending_calls: Arc<[String]>,
}

impl FusionSessionState {
    /// Warmth factor in `[0.15, 1.0]` reflecting how likely the root model's
    /// upstream prompt cache is still hot.
    pub(super) fn cache_warmth(&self, now: Instant) -> f64 {
        let idle = now.saturating_duration_since(self.last_updated);
        if idle >= PROMPT_CACHE_WARM_TTL {
            return 0.15;
        }
        let recency = 1.0 - (idle.as_secs_f64() / PROMPT_CACHE_WARM_TTL.as_secs_f64()) * 0.4;
        let depth_bonus = (self.turns_on_root.min(5) as f64) * 0.08;
        (0.55 + depth_bonus).min(1.0) * recency
    }
}

#[derive(Default)]
struct SessionTable {
    next_seq: u64,
    entries: HashMap<(String, String), FusionSessionState>,
    pending_replays: HashMap<(String, String), PendingReplay>,
}

// A reload can invalidate every model binding. Preserve the pending calls
// and consumed budget, never the old prompt, model owner or tool access.
#[derive(Clone)]
struct PendingReplay {
    calls: Arc<[String]>,
    task_id: uuid::Uuid,
    draft_elapsed_ms: u64,
}

struct OwnerEntry {
    seq: u64,
    model: String,
    deferred_gate: Option<Arc<DeferredTurnGate>>,
}

#[derive(Default)]
struct CallOwnerTable {
    next_seq: u64,
    entries: HashMap<(String, String), OwnerEntry>,
}

#[derive(Clone, Debug)]
struct ModelCooldown {
    consecutive_failures: u32,
    until: Instant,
    reason: String,
    /// Weak reference to the single in-flight half-open recovery probe.
    /// Dropping a cancelled probe automatically releases the slot.
    probe: Option<(Weak<()>, Instant)>,
}

/// RAII token holding a half-open recovery probe reservation for a model that
/// just exited cooldown.
#[derive(Clone, Debug)]
pub(super) struct ProbeGuard {
    _token: Arc<()>,
}

/// Per-turn set of atomically reserved half-open recovery probes.
/// Unused reservations are dropped as soon as the turn plan or fallback model
/// is finalized so unselected candidates remain immediately probeable.
#[derive(Default)]
pub(super) struct TurnProbes {
    reserved: HashMap<String, ProbeGuard>,
}

impl TurnProbes {
    pub(super) fn contains(&self, model: &str) -> bool {
        self.reserved.contains_key(model)
    }

    pub(super) fn insert(&mut self, model: String, guard: ProbeGuard) {
        self.reserved.insert(model, guard);
    }

    pub(super) fn retain_models(&mut self, keep: &[&str]) {
        self.reserved
            .retain(|model, _| keep.contains(&model.as_str()));
    }

    pub(super) fn into_guards(self) -> Vec<ProbeGuard> {
        self.reserved.into_values().collect()
    }
}

/// Outcome of atomically inspecting a model's cooldown and reserving a
/// single half-open recovery probe if cooldown has elapsed.
#[derive(Debug)]
pub(super) enum CooldownCheck {
    Clear,
    /// Cooldown elapsed and this turn atomically claimed the single probe slot.
    Reserved(ProbeGuard),
    /// Model is actively cooling down or already being probed by another turn.
    CoolingDown(String),
}

/// Lock-free counters tracking adaptive Fusion routing, cache stickiness, and
/// observable health fallbacks.
#[derive(Default)]
pub struct FusionMetrics {
    total_turns: AtomicU64,
    single_turns: AtomicU64,
    cascade_turns: AtomicU64,
    critique_turns: AtomicU64,
    cascade_accepted: AtomicU64,
    cascade_repaired: AtomicU64,
    critique_short_circuited: AtomicU64,
    critique_revised: AtomicU64,
    sticky_root_kept: AtomicU64,
    sticky_root_switched: AtomicU64,
    health_skipped_models: AtomicU64,
    health_fallbacks: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct FusionMetricsSnapshot {
    pub total_turns: u64,
    pub single_turns: u64,
    pub cascade_turns: u64,
    pub critique_turns: u64,
    pub cascade_accepted: u64,
    pub cascade_repaired: u64,
    pub critique_short_circuited: u64,
    pub critique_revised: u64,
    pub sticky_root_kept: u64,
    pub sticky_root_switched: u64,
    pub health_skipped_models: u64,
    pub health_fallbacks: u64,
}

impl FusionMetrics {
    pub fn snapshot(&self) -> FusionMetricsSnapshot {
        FusionMetricsSnapshot {
            total_turns: self.total_turns.load(Ordering::Relaxed),
            single_turns: self.single_turns.load(Ordering::Relaxed),
            cascade_turns: self.cascade_turns.load(Ordering::Relaxed),
            critique_turns: self.critique_turns.load(Ordering::Relaxed),
            cascade_accepted: self.cascade_accepted.load(Ordering::Relaxed),
            cascade_repaired: self.cascade_repaired.load(Ordering::Relaxed),
            critique_short_circuited: self.critique_short_circuited.load(Ordering::Relaxed),
            critique_revised: self.critique_revised.load(Ordering::Relaxed),
            sticky_root_kept: self.sticky_root_kept.load(Ordering::Relaxed),
            sticky_root_switched: self.sticky_root_switched.load(Ordering::Relaxed),
            health_skipped_models: self.health_skipped_models.load(Ordering::Relaxed),
            health_fallbacks: self.health_fallbacks.load(Ordering::Relaxed),
        }
    }

    pub(super) fn record_plan(
        &self,
        pattern: FusionWorkflowPattern,
        sticky_kept: bool,
        switched: bool,
        skipped_models: usize,
        has_fallback: bool,
    ) {
        self.total_turns.fetch_add(1, Ordering::Relaxed);
        match pattern {
            FusionWorkflowPattern::Single => self.single_turns.fetch_add(1, Ordering::Relaxed),
            FusionWorkflowPattern::Cascade => self.cascade_turns.fetch_add(1, Ordering::Relaxed),
            FusionWorkflowPattern::Critique => self.critique_turns.fetch_add(1, Ordering::Relaxed),
        };
        if sticky_kept {
            self.sticky_root_kept.fetch_add(1, Ordering::Relaxed);
        } else if switched {
            self.sticky_root_switched.fetch_add(1, Ordering::Relaxed);
        }
        if skipped_models > 0 {
            self.health_skipped_models
                .fetch_add(skipped_models as u64, Ordering::Relaxed);
        }
        if has_fallback {
            self.health_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn record_cascade_accepted(&self) {
        self.cascade_accepted.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_cascade_repaired(&self) {
        self.cascade_repaired.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_critique_short_circuited(&self) {
        self.critique_short_circuited
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_critique_revised(&self) {
        self.critique_revised.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_runtime_fallback(&self) {
        self.health_fallbacks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Shared, bounded runtime state for adaptive Fusion sessions, per-call owner
/// tracking, half-open recovery probes, and observable metrics. Held by the
/// server state so no global mutable state is needed; locks never cross `.await`.
pub struct FusionRuntime {
    sessions: Mutex<SessionTable>,
    // Keep only the final author's exact repair chain separate. Sharing this
    // bounded table also covers reloads while a tool call is still streaming.
    // Draft gates and tool owners must not follow the old provider binding.
    final_repairs: Arc<Mutex<SessionTable>>,
    call_owners: Mutex<CallOwnerTable>,
    cooldowns: Mutex<HashMap<String, ModelCooldown>>,
    initial_cooldown: Duration,
    max_cooldown: Duration,
    metrics: FusionMetrics,
}

impl Default for FusionRuntime {
    fn default() -> Self {
        Self::with_cooldown_window(DEFAULT_INITIAL_COOLDOWN, DEFAULT_MAX_COOLDOWN)
    }
}

impl FusionRuntime {
    pub(crate) fn after_binding_reset(
        &self,
        unchanged_profiles: &HashSet<&str>,
        keep_repairs: bool,
    ) -> Self {
        let old = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let pending_replays = old
            .entries
            .iter()
            .filter_map(|(key, state)| {
                let PendingStep::Review(gate) = state.pending.as_ref()? else {
                    return None;
                };
                if !gate.is_pending() {
                    return None;
                }
                Some((
                    key.clone(),
                    PendingReplay {
                        calls: Arc::clone(&state.pending_calls),
                        task_id: uuid::Uuid::new_v5(
                            &uuid::Uuid::NAMESPACE_OID,
                            gate.task_snapshot.as_bytes(),
                        ),
                        draft_elapsed_ms: gate.draft_elapsed_ms.load(Ordering::Relaxed),
                    },
                ))
            })
            .chain(
                old.pending_replays
                    .iter()
                    .map(|(key, pending)| (key.clone(), pending.clone())),
            )
            .filter(|((profile, _), _)| unchanged_profiles.contains(profile.as_str()))
            .take(MAX_TRACKED_SESSIONS)
            .collect();
        Self {
            final_repairs: if keep_repairs {
                Arc::clone(&self.final_repairs)
            } else {
                Arc::default()
            },
            sessions: Mutex::new(SessionTable {
                pending_replays,
                ..SessionTable::default()
            }),
            ..Self::default()
        }
    }

    pub(super) fn take_pending_replay(
        &self,
        profile: &str,
        session: &str,
        call_id: &str,
        task: &str,
    ) -> Option<u64> {
        // A client can reuse a tool id after changing the prompt. Compute the
        // replay identity outside the lock without keeping the original text.
        let task_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, task.as_bytes());
        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (profile.to_owned(), session.to_owned());
        let pending = table.pending_replays.get(&key)?;
        if pending.task_id != task_id || !pending.calls.iter().any(|id| id == call_id) {
            return None;
        }
        table
            .pending_replays
            .remove(&key)
            .map(|pending| pending.draft_elapsed_ms)
    }

    pub fn with_cooldown_window(initial: Duration, max: Duration) -> Self {
        Self {
            sessions: Mutex::new(SessionTable::default()),
            final_repairs: Arc::default(),
            call_owners: Mutex::new(CallOwnerTable::default()),
            cooldowns: Mutex::new(HashMap::new()),
            initial_cooldown: initial,
            max_cooldown: max.max(initial),
            metrics: FusionMetrics::default(),
        }
    }

    pub fn metrics_snapshot(&self) -> FusionMetricsSnapshot {
        self.metrics.snapshot()
    }

    pub(super) fn metrics(&self) -> &FusionMetrics {
        &self.metrics
    }

    pub(super) fn session_state(
        &self,
        profile_id: &str,
        session_id: &str,
    ) -> Option<FusionSessionState> {
        let key = (profile_id.to_owned(), session_id.to_owned());
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.get(&key).cloned().or_else(|| {
            self.final_repairs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entries
                .get(&key)
                .cloned()
        })
    }

    pub(super) fn active_root_model(&self, profile_id: &str, session_id: &str) -> Option<String> {
        self.session_state(profile_id, session_id)
            .map(|state| state.root_model)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_session_turn(
        &self,
        profile: &FusionProfile,
        session_id: &str,
        root_model: &str,
        pattern: FusionWorkflowPattern,
        complexity: u8,
        context_tokens: usize,
        pending: Option<PendingStep>,
        call_ids: &[String],
    ) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let mut repairs = self
            .final_repairs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (profile.id.clone(), session_id.to_owned());
        sessions.pending_replays.remove(&key);
        // Always clear both locations. A request finishing on the old
        // listener may have updated the shared entry after the reload.
        let prior = sessions
            .entries
            .remove(&key)
            .or(repairs.entries.remove(&key));
        let table = if matches!(pending, Some(PendingStep::Repair { .. }))
            && root_model == profile.final_model
        {
            &mut *repairs
        } else {
            &mut *sessions
        };
        table.next_seq = table.next_seq.saturating_add(1);
        let seq = table.next_seq;
        let now = Instant::now();
        let turns_on_root = prior
            .filter(|existing| existing.root_model == root_model)
            .map_or(1, |existing| existing.turns_on_root.saturating_add(1));
        table.entries.insert(
            key,
            FusionSessionState {
                seq,
                root_model: root_model.to_owned(),
                last_pattern: pattern,
                turns_on_root,
                last_complexity: complexity,
                last_context_tokens: context_tokens,
                last_updated: now,
                pending,
                pending_calls: Arc::from(call_ids),
            },
        );
        if table.entries.len() > MAX_TRACKED_SESSIONS
            && let Some(oldest_key) = table
                .entries
                .iter()
                .min_by_key(|(_, state)| state.seq)
                .map(|(k, _)| k.clone())
        {
            table.entries.remove(&oldest_key);
        }
    }

    pub(super) fn clear_session_gate(&self, profile_id: &str, session_id: &str) {
        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (profile_id.to_owned(), session_id.to_owned());
        self.final_repairs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .remove(&key);
        table.pending_replays.remove(&key);
        if let Some(state) = table.entries.get_mut(&key) {
            state.pending = None;
            state.pending_calls = Arc::default();
        }
    }

    /// Associates a response ID and any emitted tool `call_id`s with the exact
    /// model that produced them, so interleaved or sessionless continuations
    /// return to their originating model.
    pub(super) fn record_turn_owners(
        &self,
        profile_id: &str,
        model: &str,
        response_id: Option<&str>,
        call_ids: &[String],
    ) {
        self.record_turn_owners_with_gate(profile_id, model, response_id, call_ids, None);
    }

    pub(super) fn record_turn_owners_with_gate(
        &self,
        profile_id: &str,
        model: &str,
        response_id: Option<&str>,
        call_ids: &[String],
        deferred_gate: Option<Arc<DeferredTurnGate>>,
    ) {
        let response_id = response_id.filter(|id| !id.trim().is_empty());
        if response_id.is_none() && call_ids.is_empty() {
            return;
        }
        let mut table = self
            .call_owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key_id in response_id
            .into_iter()
            .chain(call_ids.iter().map(String::as_str))
            .filter(|id| !id.trim().is_empty())
        {
            table.next_seq = table.next_seq.saturating_add(1);
            let seq = table.next_seq;
            table.entries.insert(
                (profile_id.to_owned(), key_id.to_owned()),
                OwnerEntry {
                    seq,
                    model: model.to_owned(),
                    deferred_gate: deferred_gate.clone(),
                },
            );
        }
        while table.entries.len() > MAX_TRACKED_CALL_OWNERS {
            let Some(oldest) = table
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            table.entries.remove(&oldest);
        }
    }

    /// Looks up a pending (un-evaluated) final-answer review gate for an ongoing
    /// tool continuation, checking exact `call_id` / `previous_response_id`
    /// bindings before falling back to the session's active gate.
    /// Entries without a gate (`deferred_gate: None`) do not short-circuit
    /// lookup of earlier IDs or the session fallback; an explicitly finished
    /// gate (`!is_pending()`) stops lookup so a completed turn is not re-gated.
    pub(super) fn deferred_gate_for_continuation(
        &self,
        profile_id: &str,
        previous_response_id: Option<&str>,
        call_ids: &[String],
        session_id: Option<&str>,
    ) -> Option<Arc<DeferredTurnGate>> {
        {
            let table = self
                .call_owners
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for call_id in call_ids.iter().rev() {
                if let Some(entry) = table.entries.get(&(profile_id.to_owned(), call_id.clone()))
                    && let Some(gate) = entry.deferred_gate.as_ref()
                {
                    return gate.is_pending().then(|| Arc::clone(gate));
                }
            }
            if let Some(resp_id) = previous_response_id
                && let Some(entry) = table
                    .entries
                    .get(&(profile_id.to_owned(), resp_id.to_owned()))
                && let Some(gate) = entry.deferred_gate.as_ref()
            {
                return gate.is_pending().then(|| Arc::clone(gate));
            }
        }
        session_id
            .and_then(|sid| self.session_state(profile_id, sid))
            .and_then(|state| match state.pending {
                Some(PendingStep::Review(gate)) if gate.is_pending() => Some(gate),
                _ => None,
            })
    }

    /// Resolves the originating model for a tool continuation by checking tool
    /// `call_id`s (most recent first) and `previous_response_id`.
    pub(super) fn owner_for_continuation(
        &self,
        profile_id: &str,
        previous_response_id: Option<&str>,
        call_ids: &[String],
    ) -> Option<String> {
        let table = self
            .call_owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for call_id in call_ids.iter().rev() {
            if let Some(entry) = table.entries.get(&(profile_id.to_owned(), call_id.clone())) {
                return Some(entry.model.clone());
            }
        }
        if let Some(resp_id) = previous_response_id
            && let Some(entry) = table
                .entries
                .get(&(profile_id.to_owned(), resp_id.to_owned()))
        {
            return Some(entry.model.clone());
        }
        None
    }

    /// Atomically inspects a model's cooldown state and, if cooldown has
    /// elapsed with no active probe, reserves the single half-open recovery
    /// probe slot under the same lock so concurrent turns cannot race.
    pub(super) fn check_or_reserve_cooldown(&self, model_ref: &str) -> CooldownCheck {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let Some(entry) = cooldowns.get_mut(model_ref) else {
            return CooldownCheck::Clear;
        };
        if now < entry.until {
            return CooldownCheck::CoolingDown(entry.reason.clone());
        }
        if entry
            .probe
            .as_ref()
            .is_some_and(|(owner, end)| owner.strong_count() != 0 && now < *end)
        {
            return CooldownCheck::CoolingDown("recovery probe already in flight".to_owned());
        }
        let token = Arc::new(());
        entry.probe = Some((Arc::downgrade(&token), now + self.max_cooldown));
        CooldownCheck::Reserved(ProbeGuard { _token: token })
    }

    pub(super) fn record_model_success(&self, model_ref: &str) {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cooldowns.remove(model_ref);
    }

    pub(super) fn record_transient_failure(&self, model_ref: &str, reason: String) {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // Concurrent turns can fail after another turn started cooldown.
        // Keep the original probe deadline and count only one failure per window.
        let consecutive = match cooldowns.get(model_ref) {
            Some(entry) if now < entry.until => return,
            Some(entry) => entry.consecutive_failures.saturating_add(1),
            None => 1,
        };
        let factor = 1u32 << consecutive.saturating_sub(1).min(2);
        let duration = self
            .initial_cooldown
            .saturating_mul(factor)
            .min(self.max_cooldown);
        cooldowns.insert(
            model_ref.to_owned(),
            ModelCooldown {
                consecutive_failures: consecutive,
                until: now + duration,
                reason,
                probe: None,
            },
        );
        if cooldowns.len() > MAX_TRACKED_COOLDOWNS {
            cooldowns.retain(|_, entry| {
                now < entry.until
                    || entry
                        .probe
                        .as_ref()
                        .is_some_and(|(owner, end)| owner.strong_count() != 0 && now < *end)
            });
            if cooldowns.len() > MAX_TRACKED_COOLDOWNS
                && let Some(earliest) = cooldowns
                    .iter()
                    .min_by_key(|(_, entry)| entry.until)
                    .map(|(k, _)| k.clone())
            {
                cooldowns.remove(&earliest);
            }
        }
    }
}
