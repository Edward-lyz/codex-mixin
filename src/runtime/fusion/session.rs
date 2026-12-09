use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::FusionWorkflowPattern;

/// Maximum concurrent sessions tracked for prompt-cache root stickiness.
const MAX_TRACKED_SESSIONS: usize = 128;
/// Maximum models tracked in the transient failure cooldown map.
const MAX_TRACKED_COOLDOWNS: usize = 256;
/// Idle duration after which provider prompt caches are considered cold.
const PROMPT_CACHE_WARM_TTL: Duration = Duration::from_secs(300);
const INITIAL_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_COOLDOWN: Duration = Duration::from_secs(120);

/// Remembered session state used to preserve prompt-cache prefixes across turns.
#[derive(Clone, Debug)]
pub(super) struct FusionSessionState {
    seq: u64,
    pub(super) root_model: String,
    pub(super) last_pattern: FusionWorkflowPattern,
    pub(super) turns_on_root: u32,
    pub(super) last_complexity: u8,
    pub(super) last_context_tokens: usize,
    pub(super) last_updated: Instant,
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
}

#[derive(Clone, Debug)]
struct ModelCooldown {
    consecutive_failures: u32,
    until: Instant,
    reason: String,
}

/// Lock-free counters tracking adaptive Fusion routing, cache stickiness, and
/// observable health fallbacks.
#[derive(Default)]
pub struct FusionMetrics {
    total_turns: AtomicU64,
    single_turns: AtomicU64,
    cascade_turns: AtomicU64,
    critique_turns: AtomicU64,
    panel_turns: AtomicU64,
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
    pub panel_turns: u64,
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
            panel_turns: self.panel_turns.load(Ordering::Relaxed),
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
            FusionWorkflowPattern::Panel => self.panel_turns.fetch_add(1, Ordering::Relaxed),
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

/// Shared, bounded runtime state for adaptive Fusion sessions, short-lived
/// model failure cooldowns, and observable metrics. Held by the server state so
/// no global mutable state is needed; locks never cross `.await`.
#[derive(Default)]
pub struct FusionRuntime {
    sessions: Mutex<SessionTable>,
    cooldowns: Mutex<HashMap<String, ModelCooldown>>,
    metrics: FusionMetrics,
}

impl FusionRuntime {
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
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table
            .entries
            .get(&(profile_id.to_owned(), session_id.to_owned()))
            .cloned()
    }

    pub(super) fn active_root_model(&self, profile_id: &str, session_id: &str) -> Option<String> {
        self.session_state(profile_id, session_id)
            .map(|state| state.root_model)
    }

    pub(super) fn record_session_turn(
        &self,
        profile_id: &str,
        session_id: &str,
        root_model: &str,
        pattern: FusionWorkflowPattern,
        complexity: u8,
        context_tokens: usize,
    ) {
        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.next_seq = table.next_seq.saturating_add(1);
        let seq = table.next_seq;
        let now = Instant::now();
        let key = (profile_id.to_owned(), session_id.to_owned());
        let turns_on_root = table
            .entries
            .get(&key)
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

    pub(super) fn active_cooldown(&self, model_ref: &str) -> Option<String> {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        match cooldowns.get(model_ref) {
            Some(entry) if now < entry.until => Some(entry.reason.clone()),
            Some(_) => {
                cooldowns.remove(model_ref);
                None
            }
            None => None,
        }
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
        let consecutive = cooldowns
            .get(model_ref)
            .map_or(1, |entry| entry.consecutive_failures.saturating_add(1));
        let factor = 1u32 << consecutive.saturating_sub(1).min(2);
        let duration = (INITIAL_COOLDOWN * factor).min(MAX_COOLDOWN);
        cooldowns.insert(
            model_ref.to_owned(),
            ModelCooldown {
                consecutive_failures: consecutive,
                until: now + duration,
                reason,
            },
        );
        if cooldowns.len() > MAX_TRACKED_COOLDOWNS {
            cooldowns.retain(|_, entry| now < entry.until);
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
