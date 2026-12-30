use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::sync::Weak;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt;

pub(super) struct RequestActivity {
    admission: Option<std::fs::File>,
    inner: Mutex<ActivityState>,
    // The activity tracker survives live router replacement. Weak handles
    // ensure an idle or revoked grant cannot accumulate in memory.
    devices: Mutex<HashMap<String, Weak<Semaphore>>>,
}

struct ActivityState {
    active: usize,
    last_activity: Instant,
}

impl Default for RequestActivity {
    fn default() -> Self {
        // Only the CLI serving this listener creates its private generation file.
        let path = crate::config::stored_config_path()
            .with_added_extension(format!("admission-{}", std::process::id()));
        Self {
            admission: std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .ok()
                // Some config volumes cannot lock files. Keep serving normally
                // there, and never advertise automatic handoff support.
                .filter(|f| f.try_lock_shared().is_ok() && f.unlock().is_ok()),
            inner: Mutex::default(),
            devices: Mutex::default(),
        }
    }
}

pub(super) fn upgrading() -> Response {
    use axum::response::IntoResponse as _;
    let error = serde_json::json!({"error": {
        "code": "gateway_updating", "message": "Gateway is updating; retry shortly."
    }});
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        [(axum::http::header::RETRY_AFTER, "1")],
        axum::Json(error),
    )
        .into_response()
}

impl Default for ActivityState {
    fn default() -> Self {
        Self {
            active: 0,
            last_activity: Instant::now(),
        }
    }
}

impl RequestActivity {
    pub(super) fn try_device(&self, id: &str, limit: u32) -> Option<OwnedSemaphorePermit> {
        let mut devices = self.devices.lock().ok()?;
        let slots = match devices.get(id).and_then(Weak::upgrade) {
            Some(slots) => slots,
            None => {
                devices.retain(|_, slots| slots.strong_count() != 0);
                let slots = Arc::new(Semaphore::new(limit as usize));
                devices.insert(id.to_owned(), Arc::downgrade(&slots));
                slots
            }
        };
        slots.try_acquire_owned().ok()
    }

    pub(super) fn begin(self: &Arc<Self>) -> Option<RequestGuard> {
        // Poisoning must never make the updater consider the gateway idle.
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active == 0
            && let Some(file) = &self.admission
        {
            if file.try_lock_shared().is_err() {
                return None;
            }
            if Self::flag(file) != Some(b'+') {
                let _ = file.unlock();
                return None;
            }
        }
        state.active += 1;
        state.last_activity = Instant::now();
        Some(RequestGuard(Arc::clone(self)))
    }

    // The first byte belongs to this process generation. A controller crash
    // releases its advisory lock, not a retirement that it already committed.
    fn flag(mut file: &std::fs::File) -> Option<u8> {
        let mut byte = [0u8];
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_exact(&mut byte))
            .ok()?;
        Some(byte[0])
    }

    pub(super) fn retired(&self) -> bool {
        let _state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.admission
            .as_ref()
            .is_some_and(|file| Self::flag(file) == Some(b'!'))
    }

    pub(super) fn snapshot(&self) -> serde_json::Value {
        let Ok(state) = self.inner.lock() else {
            return serde_json::Value::Null;
        };
        serde_json::json!({
            "active_requests":state.active,
            "handoff_ready":self.admission.is_some(),
            "idle_seconds":if state.active == 0 { Some(state.last_activity.elapsed().as_secs()) } else { None },
        })
    }
}

pub(super) struct RequestGuard(Arc<RequestActivity>);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut state = self
            .0
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active -= 1;
        if state.active == 0
            && let Some(file) = &self.0.admission
        {
            let _ = file.unlock();
        }
        state.last_activity = Instant::now();
    }
}

pub(super) async fn track_requests(
    State(activity): State<Arc<RequestActivity>>,
    request: Request,
    next: Next,
) -> Response {
    // Model/usage/status polling is control traffic and must not prevent updates.
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let Some(guard) = activity.begin() else {
        return upgrading();
    };
    let response = next.run(request).await;
    let (parts, body) = response.into_parts();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut body = body.into_data_stream();
        while let Some(chunk) = body.next().await {
            yield chunk;
        }
    };
    Response::from_parts(parts, Body::from_stream(stream))
}
