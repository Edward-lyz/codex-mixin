//! Private H2 ingress over the pinned relay session.
mod mux;
use super::{MAX_STREAMS, ShareRoute, Sharing, dispatch, route_id};
use crate::provider::tunnel::{self, codec};
use anyhow::Context;
use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch::Receiver;
async fn forward(
    mut routes: Receiver<Router>,
    route: ShareRoute,
    history: codec::History,
    request: hyper::Request<hyper::body::Incoming>,
) -> Result<Response, std::convert::Infallible> {
    // A conditional GET that opts into notifications is authenticated like
    // every directory read. Arm the receiver before dispatch to avoid losing
    // a reload between the validator check and the start of the stream.
    let watching = request.method() == Method::GET
        && request.uri().path() == "/mixin/v1/models"
        && request.headers().contains_key(header::IF_NONE_MATCH)
        && request
            .headers()
            .get(tunnel::WATCH)
            .is_some_and(|v| v == "1");
    if watching {
        drop(routes.borrow_and_update());
    }
    let compress = request
        .headers()
        .get(codec::RESPONSE)
        .is_some_and(|v| v == "zstd");
    let mut request = request.map(Body::new);
    request.extensions_mut().insert(history);
    let response = dispatch(routes.clone(), route, request).await?;
    if watching && matches!(response.status(), StatusCode::NOT_MODIFIED | StatusCode::OK) {
        // Only a one-byte invalidation goes over the encrypted session.
        // Never stream updated metadata using the previous authorization.
        let current = response.status() == StatusCode::NOT_MODIFIED;
        let stream = futures_util::stream::once(async move {
            if current {
                routes.changed().await?;
            }
            Ok::<_, tokio::sync::watch::error::RecvError>(Bytes::from_static(b"1"))
        });
        return Ok(([(tunnel::WATCH, "1")], Body::from_stream(stream)).into_response());
    }
    Ok(codec::wrap(response, compress && !watching))
}

pub(super) async fn publish(share: &Sharing, routes: Receiver<Router>) -> anyhow::Result<()> {
    let identity = share
        .identity
        .as_ref()
        .context("missing sharing identity")?;
    let acceptor = identity.acceptor()?;
    let route = ShareRoute(route_id(share.secret));
    let pin = identity.pin();
    // Hold exactly one readiness lock while at least one route is registered.
    // Both futures belong to the publisher: unshare drops both multiplexers.
    let live = Mutex::new(Weak::<std::fs::File>::new());
    futures_util::future::try_join_all(
        tunnel::relays()
            .iter()
            .map(|&relay| publish_route(relay, &pin, share, &live, &routes, &route, &acceptor)),
    )
    .await?;
    Ok(())
}

async fn publish_route(
    relay: tunnel::Relay,
    pin: &str,
    share: &Sharing,
    live: &Mutex<Weak<std::fs::File>>,
    routes: &Receiver<Router>,
    route: &ShareRoute,
    acceptor: &tokio_rustls::TlsAcceptor,
) -> anyhow::Result<()> {
    let mut delay = super::POLL;
    loop {
        let result = match tokio::time::timeout(tunnel::HANDSHAKE, mux::register(relay, pin)).await
        {
            Ok(Ok(socket)) => {
                let _ready = {
                    let mut active = live
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match active.upgrade() {
                        Some(guard) => guard,
                        None => {
                            let guard = Arc::new(share.publish()?);
                            *active = Arc::downgrade(&guard);
                            guard
                        }
                    }
                };
                tracing::info!(?relay, "community relay registered");
                delay = super::POLL;
                mux::run(socket, routes.clone(), route.clone(), acceptor.clone()).await
            }
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.into()),
        };
        let pause = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<tunnel::BudgetPause>())
            .map(|p| std::time::Duration::from_secs(p.0));
        let wait = pause.unwrap_or(delay);
        tracing::warn!(
            ?relay,
            seconds = wait.as_secs(),
            daily_budget = pause.is_some(),
            "community relay reconnect scheduled"
        );
        tokio::time::sleep(wait).await;
        delay = (delay * 2).min(super::MAX_BACKOFF);
    }
}
