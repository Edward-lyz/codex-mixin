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
    let socket = tokio::time::timeout(tunnel::HANDSHAKE, mux::register(&identity.pin())).await??;
    let _live = share.publish()?;
    mux::run(socket, routes, route, acceptor).await
}
