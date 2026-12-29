//! Generic bounded recovery retrier for short pre-execution rejections.
//!
//! `RequestRetrier` is a plain type with one generic `execute` method. Vendor
//! specialization enters through `ProviderAdapter` (`transient_retry_policy`
//! and `classify_transient_rejection`); standard HTTP concerns (`Retry-After`
//! parsing, single-pass JSON decoding, L2 rejection records) live here.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::Instant;

use crate::error::GatewayError;
use crate::provider::{
    ProviderAdapter, ProviderRuntime, RejectionView, RetryAdvice, RetryAfterHint, RetryPolicySpec,
};

use super::{ANTHROPIC_FAST_BETA, AnthropicByteStream, UpstreamAccess, body, merge_anthropic_beta};

tokio::task_local! {
    static RECOVERY_POST_BUDGET: Arc<RecoveryPostBudget>;
    static ANTHROPIC_RECOVERY_SESSION: Arc<RecoverySession>;
}

/// Session for one Messages operation (initial send plus its outer 413 image
/// fallback). A 429 recovery budget created during this operation stays here so
/// an outer 413 image-compression retry continues to draw from the same budget.
#[derive(Default)]
struct RecoverySession {
    budget: Mutex<Option<Arc<RecoveryPostBudget>>>,
}

impl RecoverySession {
    fn current(&self) -> Option<Arc<RecoveryPostBudget>> {
        self.budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, budget: Arc<RecoveryPostBudget>) {
        *self
            .budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(budget);
    }

    fn reset(&self) {
        *self
            .budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Lightweight handle to share one recovery session across the initial send
/// and its outer 413 image fallback without wrapping a large async block.
#[derive(Clone)]
pub(crate) struct AnthropicRecoverySession(Arc<RecoverySession>);

impl AnthropicRecoverySession {
    pub(crate) fn scope<F: Future>(&self, fut: F) -> impl Future<Output = F::Output> {
        ANTHROPIC_RECOVERY_SESSION.scope(self.0.clone(), fut)
    }
}

pub(crate) fn new_anthropic_recovery_session() -> AnthropicRecoverySession {
    AnthropicRecoverySession(Arc::new(RecoverySession::default()))
}

/// Switch the current operation session to a new independent operation (e.g.
/// forced hosted web search after an accepted generation) by clearing any prior
/// recovery budget on the SAME shared session handle.
pub(super) fn reset_current_recovery_session() {
    let _ = ANTHROPIC_RECOVERY_SESSION.try_with(|session| session.reset());
}

/// Generic `Retry-After` parser (delta-seconds or RFC 2822 HTTP-date).
/// Only an absent header is `Missing`; a present header with undecodable bytes,
/// empty value, or unparseable text is `Invalid` and hands off to routing.
fn parse_retry_after_header(value: Option<&HeaderValue>) -> RetryAfterHint {
    let Some(value) = value else {
        return RetryAfterHint::Missing;
    };
    let Ok(raw) = value.to_str() else {
        return RetryAfterHint::Invalid;
    };
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return RetryAfterHint::Delay(Duration::from_millis(secs.saturating_mul(1_000)));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let diff_ms = (dt.timestamp_millis() - chrono::Utc::now().timestamp_millis()).max(0) as u64;
        return RetryAfterHint::Delay(Duration::from_millis(diff_ms));
    }
    RetryAfterHint::Invalid
}

/// L2-private rejection record carrying headers and single-pass parsed JSON.
/// Converted back into the original `GatewayError` at the transport boundary.
struct Rejection {
    status: StatusCode,
    body: String,
    content_type: Option<HeaderValue>,
    context: String,
    body_json: Option<Value>,
    retry_after: RetryAfterHint,
}

impl Rejection {
    fn view(&self) -> RejectionView<'_> {
        RejectionView {
            status: self.status,
            body_json: self.body_json.as_ref(),
            retry_after: self.retry_after,
        }
    }

    fn into_error(self) -> GatewayError {
        GatewayError::UpstreamStatus {
            status: self.status,
            body: self.body,
            content_type: self.content_type,
            context: self.context,
        }
    }
}

struct RecoveryPostState {
    deadline: Instant,
    remaining_posts: u32,
}

/// Shared real-POST allowance for the recovery phase. Every real POST sent
/// during recovery (including 401 auth-refresh and 415 raw fallbacks) draws
/// from this budget, checked and debited immediately before `charge_send`.
struct RecoveryPostBudget {
    state: Mutex<RecoveryPostState>,
    deadline: Instant,
    fallback: (StatusCode, String, Option<HeaderValue>, String),
}

impl RecoveryPostBudget {
    fn deadline_std(&self) -> std::time::Instant {
        // Convert tokio::time::Instant to std::time::Instant for blocking threads.
        self.deadline.into_std()
    }
    fn admit(&self) -> Result<(), GatewayError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.remaining_posts == 0 || Instant::now() >= state.deadline {
            return Err(self.fallback_error());
        }
        state.remaining_posts -= 1;
        Ok(())
    }

    fn remaining_posts(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remaining_posts
    }

    fn fallback_error(&self) -> GatewayError {
        let (status, body, content_type, context) = &self.fallback;
        GatewayError::UpstreamStatus {
            status: *status,
            body: body.clone(),
            content_type: content_type.clone(),
            context: context.clone(),
        }
    }
}

/// Admission hook called on the real-POST path right before `charge_send`.
/// Outside a recovery task-local scope this is a no-op.
pub(super) fn admit_recovery_post() -> Result<(), GatewayError> {
    match RECOVERY_POST_BUDGET.try_with(|budget| budget.admit()) {
        Ok(result) => result,
        Err(_) => Ok(()),
    }
}

/// Snapshot the active recovery budget's deadline (for lock-held re-checks
/// inside `charge_send` blocking workers where task-locals do not propagate).
pub(super) fn recovery_budget_deadline() -> Option<std::time::Instant> {
    RECOVERY_POST_BUDGET
        .try_with(|budget| budget.deadline_std())
        .ok()
}

/// The active recovery budget's fallback 429 error when a queued recovery POST
/// is refused before dispatch (expired window or cancellation).
pub(super) fn recovery_budget_fallback_error() -> Option<GatewayError> {
    RECOVERY_POST_BUDGET
        .try_with(|budget| budget.fallback_error())
        .ok()
}

enum Attempt<T, C> {
    Accepted(T, C),
    Rejected(C, Rejection),
    Fatal(GatewayError),
}

struct RequestRetrier {
    policy: RetryPolicySpec,
    adapter: &'static dyn ProviderAdapter,
    provider_id: String,
}

impl RequestRetrier {
    fn new(
        adapter: &'static dyn ProviderAdapter,
        policy: RetryPolicySpec,
        provider_id: &str,
    ) -> Self {
        Self {
            policy,
            adapter,
            provider_id: provider_id.to_owned(),
        }
    }

    /// First call runs outside the recovery budget. Only after the first
    /// proven recoverable rejection does the recovery budget start (both its
    /// window deadline and real-POST allowance). Context values are passed by
    /// ownership into `send` and returned unchanged on retryable outcomes, so
    /// requests reuse `send_json_retaining`'s retained value without cloning.
    async fn execute<T, C, F, O, Fut>(
        &self,
        initial: C,
        mut on_retry: O,
        mut send: F,
    ) -> Result<(T, C), (Option<C>, GatewayError)>
    where
        F: FnMut(C) -> Fut,
        Fut: Future<Output = Attempt<T, C>>,
        O: FnMut(u16),
    {
        let mut context = initial;
        let first = match Box::pin(send(context)).await {
            Attempt::Accepted(value, ctx) => return Ok((value, ctx)),
            Attempt::Fatal(err) => return Err((None, err)),
            Attempt::Rejected(ctx, rej) => {
                context = ctx;
                rej
            }
        };
        let RetryAdvice::RetryAfter(mut delay) =
            self.adapter.classify_transient_rejection(&first.view())
        else {
            return Err((Some(context), first.into_error()));
        };

        // Time recovery from the first confirmed recoverable rejection.
        let deadline = Instant::now() + self.policy.window;
        let budget = Arc::new(RecoveryPostBudget {
            state: Mutex::new(RecoveryPostState {
                deadline,
                remaining_posts: self.policy.max_extra_posts,
            }),
            deadline,
            fallback: (
                first.status,
                first.body.clone(),
                first.content_type.clone(),
                first.context.clone(),
            ),
        });
        // Publish into the enclosing operation session so an outer 413 image
        // fallback continues from this budget instead of allocating a new one.
        let _ = ANTHROPIC_RECOVERY_SESSION.try_with(|s| s.set(budget.clone()));
        let mut last_rejection = first;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || delay > remaining || budget.remaining_posts() == 0 {
                return Err((Some(context), last_rejection.into_error()));
            }
            tokio::time::sleep(delay).await;

            // Re-check the deadline after backoff and right before dispatch.
            if Instant::now() >= deadline || budget.remaining_posts() == 0 {
                return Err((Some(context), last_rejection.into_error()));
            }

            on_retry(last_rejection.status.as_u16());
            tracing::warn!(
                provider_id = %self.provider_id,
                status = last_rejection.status.as_u16(),
                remaining_posts = budget.remaining_posts(),
                delay_ms = delay.as_millis() as u64,
                "upstream transient rejection; bounded recovery attempt before routing"
            );

            let send_fut = Box::pin(send(context));
            let outcome = RECOVERY_POST_BUDGET.scope(budget.clone(), send_fut).await;
            match outcome {
                Attempt::Accepted(value, ctx) => return Ok((value, ctx)),
                Attempt::Fatal(err) => return Err((None, err)),
                Attempt::Rejected(ctx, rej) => {
                    match self.adapter.classify_transient_rejection(&rej.view()) {
                        RetryAdvice::DoNotRetry => {
                            return Err((Some(ctx), rej.into_error()));
                        }
                        RetryAdvice::RetryAfter(next_delay) => {
                            delay = next_delay;
                            context = ctx;
                            last_rejection = rej;
                        }
                    }
                }
            }
        }
    }
}

impl UpstreamAccess {
    /// Single Messages send entry with optional adapter-driven short recovery.
    /// Providers with default (zero) policy use the original single request
    /// path untouched; enabled providers run `RequestRetrier`.
    pub(crate) async fn send_anthropic_with_recovery(
        &self,
        provider: &ProviderRuntime,
        request: crate::anthropic::MessageRequest,
        hash_key: Option<&str>,
        client_beta: Option<&str>,
        native_body: &mut Option<Value>,
    ) -> Result<(AnthropicByteStream, crate::anthropic::MessageRequest), GatewayError> {
        let adapter = provider.adapter();
        let policy = adapter.transient_retry_policy(provider.definition());
        let definition = provider.definition();
        if policy.max_extra_posts == 0
            || definition.native_plugin_id.is_some()
            || definition.preset_id.as_deref() == Some("kiro")
        {
            return self
                .send_anthropic_request(provider, request, hash_key, client_beta, native_body)
                .await;
        }

        let provider_beta = if request.speed.as_deref() == Some("fast") {
            Some(match definition.anthropic_beta.as_deref() {
                Some(configured)
                    if configured
                        .split(',')
                        .any(|item| item.trim() == ANTHROPIC_FAST_BETA) =>
                {
                    configured.to_owned()
                }
                Some(configured) if !configured.trim().is_empty() => {
                    format!("{configured},{ANTHROPIC_FAST_BETA}")
                }
                _ => ANTHROPIC_FAST_BETA.to_owned(),
            })
        } else {
            definition.anthropic_beta.clone()
        };
        let beta = merge_anthropic_beta(provider_beta.as_deref(), client_beta);
        let retrier = RequestRetrier::new(adapter, policy, provider.id());
        let model_for_retry = request.model.clone();
        let context_label = format!("provider {} messages endpoint", provider.id());
        let label = context_label.as_str();
        let beta_ref = beta.as_deref();

        // If this operation already entered 429 recovery, this send is a
        // continuation (e.g. outer 413 image fallback). Draw from the SAME
        // remaining real-POST budget and deadline via send_official admission;
        // never open a fresh budget or reset the window.
        let existing_budget = ANTHROPIC_RECOVERY_SESSION
            .try_with(|s| s.current())
            .ok()
            .flatten();
        if let Some(existing_budget) = existing_budget {
            let send_fut = Box::pin(self.post_anthropic_with_auth_refresh(
                provider,
                request,
                hash_key,
                beta_ref,
                native_body,
            ));
            return match RECOVERY_POST_BUDGET.scope(existing_budget, send_fut).await {
                Ok((response, req_back)) => {
                    if response.status().is_success() {
                        Ok((response.bytes_stream().boxed(), req_back))
                    } else {
                        Err(body::response_error(
                            response,
                            format!("provider {} messages endpoint", provider.id()),
                        )
                        .await?)
                    }
                }
                Err(err) => Err(err),
            };
        }

        let outcome = retrier
            .execute(
                (request, native_body.take()),
                |status| {
                    self.plugins
                        .record_retry(provider.id(), &model_for_retry, status)
                },
                |(req, mut body)| async move {
                    match self
                        .post_anthropic_with_auth_refresh(
                            provider, req, hash_key, beta_ref, &mut body,
                        )
                        .await
                    {
                        Ok((response, req_back)) => {
                            let status = response.status();
                            if status.is_success() {
                                return Attempt::Accepted(
                                    response.bytes_stream().boxed(),
                                    (req_back, body),
                                );
                            }
                            let retry_after = parse_retry_after_header(
                                response.headers().get(header::RETRY_AFTER),
                            );
                            let content_type =
                                response.headers().get(header::CONTENT_TYPE).cloned();
                            match body::read_error_text(response).await {
                                Ok(text) => {
                                    let body_json = serde_json::from_str::<Value>(&text).ok();
                                    Attempt::Rejected(
                                        (req_back, body),
                                        Rejection {
                                            status,
                                            body: text,
                                            content_type,
                                            context: label.to_owned(),
                                            body_json,
                                            retry_after,
                                        },
                                    )
                                }
                                Err(err) => Attempt::Fatal(err),
                            }
                        }
                        Err(err) => Attempt::Fatal(err),
                    }
                },
            )
            .await;
        match outcome {
            Ok((stream, (req_out, body_out))) => {
                *native_body = body_out;
                Ok((stream, req_out))
            }
            Err((returned_ctx, err)) => {
                if let Some((_, body)) = returned_ctx {
                    *native_body = body;
                }
                Err(err)
            }
        }
    }
}
