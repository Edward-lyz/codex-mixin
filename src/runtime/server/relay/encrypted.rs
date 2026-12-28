//! The Worker routes sockets by a public certificate fingerprint. Neither
//! pairing tickets nor device keys are included in WebSocket URLs or headers.
use super::{MAX_STREAMS, ShareRoute, Sharing, dispatch, route_id};
use crate::provider::tunnel;
use anyhow::{Context, ensure};
use axum::{Router, body::Body};
use futures_util::{SinkExt, TryStreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::time::Duration;
use tokio::sync::watch::Receiver;
use tokio_tungstenite_proxy::tungstenite::Message;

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
    let mut connections = tokio::task::JoinSet::new();
    // Cloudflare answers this heartbeat without waking a hibernating object.
    let mut heartbeat = tokio::time::interval(Duration::from_secs(60));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut awaiting = false;
    loop {
        tokio::select! {
            _=heartbeat.tick()=>{
                ensure!(!awaiting,"relay heartbeat expired");
                socket.send(Message::Text("ping".into())).await?;
                awaiting=true;
            }
            _=connections.join_next(),if !connections.is_empty()=>{}
            frame=socket.try_next()=>{
                let Some(message)=frame? else{anyhow::bail!("relay closed")};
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
                        dispatch(routes.clone(),route.clone(),request.map(Body::new))
                    });
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .max_concurrent_streams(MAX_STREAMS).serve_connection(TokioIo::new(tls),service).await?;
                    Ok::<_,anyhow::Error>(())
                });
            }
        }
    }
}
