//! A hold belongs to one configured route in one executor, never the whole
//! provider. No error text, credentials or per-request entries are retained.
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

#[derive(Default)]
pub(super) struct RouteQuota(Mutex<State>);

#[derive(Default)]
struct State {
    generation: u64,
    until: Option<Instant>,
    probing: bool,
}

/// Cold routes admit requests as usual. On expiry exactly one caller owns
/// recovery; dropping a cancelled probe releases it even during a stream.
pub(super) struct Primary {
    route: Arc<RouteQuota>,
    generation: u64,
    probe: bool,
}

impl RouteQuota {
    pub(super) fn admit(self: &Arc<Self>) -> Option<Primary> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.probing || state.until.is_some_and(|until| until > Instant::now()) {
            return None;
        }
        let probe = state.until.is_some();
        state.probing = probe;
        Some(Primary {
            route: Arc::clone(self),
            generation: state.generation,
            probe,
        })
    }
}

impl Primary {
    /// A concurrent primary can have recovered while the backup stream was
    /// pending. Never let an older observation resurrect or erase a newer hold.
    pub(super) fn finish(&self, until: Option<Instant>) {
        let mut state = self.route.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.generation == self.generation {
            state.generation = state.generation.wrapping_add(1);
            state.probing = false;
            state.until = until;
        }
    }
}

impl Drop for Primary {
    fn drop(&mut self) {
        if self.probe {
            self.finish(None);
        }
    }
}
