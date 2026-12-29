//! The Worker routes sockets by a public certificate fingerprint. Neither
//! pairing tickets nor device keys are included in WebSocket URLs or headers.
use super::{MAX_STREAMS, ShareRoute, Sharing, dispatch, route_id};
use crate::provider::tunnel;
use anyhow::{Context, ensure};
use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::time::Duration;
use tokio::sync::watch::Receiver;
use tokio_tungstenite_proxy::tungstenite::Message;

// Keep the first bytes prompt, then group small SSE writes before H2/TLS.
// A half-record target leaves room for H2 framing; a slow reader stops the
// upstream poll instead of accumulating a queue of tokens in another task.
fn batch_events(response: Response) -> Response {
    const DELAY: Duration = Duration::from_millis(40);
    const LIMIT: usize = 8 * 1024;
    let (parts, body) = response.into_parts();
    let mut incoming = body.into_data_stream();
    let batched = async_stream::stream! {
        let mut buffer = BytesMut::new();
        let mut deadline = tokio::time::Instant::now();
        loop {
            let item = if buffer.is_empty() {
                incoming.next().await
            } else {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => {
                        yield Ok(buffer.split().freeze());
                        deadline = tokio::time::Instant::now() + DELAY;
                        continue;
                    }
                    item = incoming.next() => item,
                }
            };
            let Some(Ok(bytes)) = item else {
                if !buffer.is_empty() {
                    yield Ok(buffer.freeze());
                }
                if let Some(Err(error)) = item {
                    yield Err(error);
                }
                break;
            };
            if !buffer.is_empty() && bytes.len() > LIMIT - buffer.len() {
                yield Ok(buffer.split().freeze());
                deadline = tokio::time::Instant::now() + DELAY;
            }
            if bytes.len() >= LIMIT || tokio::time::Instant::now() >= deadline {
                if !buffer.is_empty() {
                    yield Ok(buffer.split().freeze());
                }
                yield Ok(bytes);
                deadline = tokio::time::Instant::now() + DELAY;
            } else {
                buffer.extend_from_slice(&bytes);
                if buffer.len() == LIMIT {
                    yield Ok(buffer.split().freeze());
                    deadline = tokio::time::Instant::now() + DELAY;
                }
            }
        }
    };
    Response::from_parts(parts, Body::from_stream(batched))
}

async fn forward(
    mut routes: Receiver<Router>,
    route: ShareRoute,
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
    let response = dispatch(routes.clone(), route, request.map(Body::new)).await?;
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
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
    {
        return Ok(batch_events(response));
    }
    Ok(response)
}

pub(super) async fn publish(share: &Sharing, routes: Receiver<Router>) -> anyhow::Result<()> {
    let identity = share
        .identity
        .as_ref()
        .context("missing sharing identity")?;
    let pin = identity.pin();
    let acceptor = identity.acceptor()?;
    let route = ShareRoute(route_id(share.secret));
    let mut socket = tunnel::socket(&format!("host/{pin}")).await?;
    ensure!(
        matches!(socket.try_next().await?,Some(Message::Text(data)) if data=="ready"),
        "relay registration failed"
    );
    let _live = share.publish()?;
    let mut connections = tokio::task::JoinSet::<anyhow::Result<()>>::new();
    // Cloudflare answers this heartbeat without waking a hibernating object.
    let mut heartbeat = tokio::time::interval(Duration::from_secs(60));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut awaiting = false;
    loop {
        tokio::select! {
            _=heartbeat.tick()=>{
                ensure!(!awaiting,"relay heartbeat expired");
                socket.send(Message::Ping(Bytes::new())).await?;
                awaiting=true;
            }
            finished=connections.join_next(),if !connections.is_empty()=>{
                if let Some(Ok(Err(error))) = finished
                    && error.is::<tunnel::BudgetPause>()
                {
                    // Current relays prepay paired sockets. Older/intermediate
                    // deployments can still reject the second upgrade.
                    return Err(error);
                }
            }
            frame=socket.try_next()=>{
                let Some(message)=frame? else{anyhow::bail!("relay closed")};
                if matches!(message, Message::Pong(_)) {awaiting=false;continue}
                let Message::Text(data)=message else{continue};
                if data=="pong"{awaiting=false;continue}
                let Ok(id)=uuid::Uuid::parse_str(&data) else{continue};
                if connections.len()>=16{continue}
                let route=route.clone();
                let routes=routes.clone();
                let acceptor=acceptor.clone();
                let path=format!("accept/{pin}/{id}");
                let cert=identity.certificate();
                connections.spawn(async move{
                    let tls=tokio::time::timeout(Duration::from_secs(15),async {
                        let mut peer=tunnel::socket(&path).await?;
                        peer.send(Message::Binary(cert)).await?;
                        Ok::<_,anyhow::Error>(acceptor.accept(tunnel::pipe(peer)).await?)
                    }).await??;
                    tunnel::verify_session(tls.get_ref().1)?;
                    let service=hyper::service::service_fn(move |request:hyper::Request<hyper::body::Incoming>|{
                        forward(routes.clone(),route.clone(),request)
                    });
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .max_concurrent_streams(MAX_STREAMS).serve_connection(TokioIo::new(tls),service).await?;
                    Ok::<_,anyhow::Error>(())
                });
            }
        }
    }
}
