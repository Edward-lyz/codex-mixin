//! Reverse HTTP/2 over one outbound WebSocket. A trusted relay terminates TLS;
//! device authentication and model limits still run on the publishing gateway.
mod encrypted;
use crate::config::sharing::{Sharing, route_id};
use anyhow::{Context, ensure};
use axum::{
    Router,
    body::Body,
    extract::{
        Path, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, TryStreamExt, future::ready};
use hyper::{client::conn::http2::SendRequest, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch::Receiver};
use tokio_tungstenite_proxy::tungstenite::{Message as Frame, client::IntoClientRequest};
use tokio_util::io::{CopyToBytes, SinkWriter, StreamReader};
use tower::ServiceExt;

// Bound public node resources. HTTP/2 flow control streams bodies without buffering whole turns.
const MAX_HOSTS: usize = 256;
const MAX_STREAMS: u32 = 32;
const HEARTBEAT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
type Hosts = Arc<Mutex<HashMap<String, SendRequest<Body>>>>;

fn node() -> Router {
    Router::new()
        .route("/_mixin/connect", get(register))
        .route("/r/{id}/mixin/v1/{*resource}", any(forward))
        .with_state(Hosts::default())
}

pub async fn serve(bind: SocketAddr) -> anyhow::Result<()> {
    ensure!(
        bind.ip().is_loopback(),
        "bind the relay to loopback behind an HTTPS reverse proxy"
    );
    let listener = TcpListener::bind(bind).await?;
    eprintln!("Mixin relay listening on http://{}", listener.local_addr()?);
    axum::serve(listener, node()).await?;
    Ok(())
}

async fn register(
    State(hosts): State<Hosts>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(secret) =
        crate::gateway_access::bearer_token(&headers).and_then(|s| uuid::Uuid::parse_str(s).ok())
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let id = route_id(secret);
    ws.on_upgrade(move |socket| async move {
        let _ = run_node(socket, hosts, id).await;
    })
}

async fn run_node(socket: WebSocket, hosts: Hosts, id: String) -> anyhow::Result<()> {
    let (tx, rx) = socket.split();
    let rx = rx
        .try_filter_map(|msg| {
            ready(Ok(match msg {
                Message::Binary(data) => Some(data),
                _ => None,
            }))
        })
        .map_err(io::Error::other);
    let tx = tx
        .sink_map_err(io::Error::other)
        .with(|bytes: Bytes| ready(Ok::<_, io::Error>(Message::Binary(bytes))));
    let stream = tokio::io::join(StreamReader::new(rx), SinkWriter::new(CopyToBytes::new(tx)));
    let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(HEARTBEAT)
        .keep_alive_while_idle(true)
        .handshake(TokioIo::new(stream))
        .await?;
    {
        let mut map = hosts.lock().expect("relay registry");
        ensure!(
            map.len() < MAX_HOSTS && !map.contains_key(&id),
            "relay route unavailable"
        );
        map.insert(id.clone(), sender);
    }
    let result = connection.await;
    hosts.lock().expect("relay registry").remove(&id);
    result?;
    Ok(())
}

async fn forward(
    State(hosts): State<Hosts>,
    Path((id, _)): Path<(String, String)>,
    request: Request,
) -> Result<Response, StatusCode> {
    let mut sender = hosts
        .lock()
        .expect("relay registry")
        .get(&id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let path = request
        .uri()
        .path_and_query()
        .ok_or(StatusCode::BAD_REQUEST)?
        .as_str()
        .strip_prefix(&format!("/r/{id}"))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let uri = format!("https://gateway.invalid{path}")
        .parse::<Uri>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    // Forward only Remote Mixin headers, never browser cookies, proxy headers or hop-by-hop fields.
    let mut builder = hyper::Request::builder()
        .method(request.method())
        .uri(uri)
        .version(hyper::Version::HTTP_2);
    for name in [
        "authorization",
        "content-type",
        "accept",
        header::USER_AGENT.as_str(),
        "if-none-match",
        "content-encoding",
        "accept-encoding",
        "anthropic-version",
        "anthropic-beta",
        "openai-beta",
        crate::provider::remote::ROUTE_HEADER,
        "thread-id",
        crate::provider::SESSION_HEADER,
        crate::provider::SESSION_HEADER_ALIAS,
        "x-session-id",
        "x-codex-parent-thread-id",
        crate::provider::OPENCODE_SESSION_HEADER,
    ] {
        if let Some(value) = request.headers().get(name) {
            builder = builder.header(name, value);
        }
    }
    let req = builder
        .body(request.into_body())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    sender.ready().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    let response = sender
        .send_request(req)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut out = Response::builder().status(response.status());
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_ENCODING,
        header::CACHE_CONTROL,
        header::ETAG,
        header::RETRY_AFTER,
    ] {
        if let Some(value) = response.headers().get(&name) {
            out = out.header(name, value);
        }
    }
    out.body(Body::new(response.into_body()))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

// Constrain the ingress on the host even if the relay sends arbitrary H2 requests.
#[derive(Clone)]
pub(super) struct ShareRoute(pub String);

async fn dispatch(
    routes: Receiver<Router>,
    route: ShareRoute,
    mut request: Request,
) -> Result<Response, Infallible> {
    if !request.uri().path().starts_with("/mixin/v1/") {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    request.extensions_mut().insert(route);
    let router = routes.borrow().clone();
    router.oneshot(request).await
}

async fn connect(share: &Sharing, routes: Receiver<Router>) -> anyhow::Result<()> {
    let mut url = url::Url::parse(&share.root())?;
    url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| anyhow::anyhow!("invalid relay scheme"))?;
    url.set_path("/_mixin/connect");
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", share.secret).parse()?,
    );
    // Never send the registration bearer to a local proxy or follow redirects.
    let host = url
        .host_str()
        .context("missing relay host")?
        .trim_matches(['[', ']']);
    let port = url.port_or_known_default().context("missing relay port")?;
    let tcp = tokio::net::TcpStream::connect((host, port)).await?;
    let (socket, _) = tokio_tungstenite_proxy::client_async_tls(request, tcp).await?;
    let (tx, rx) = socket.split();
    let rx = rx
        .try_filter_map(|msg| {
            ready(Ok(match msg {
                Frame::Binary(data) => Some(data),
                _ => None,
            }))
        })
        .map_err(io::Error::other);
    let tx = tx
        .sink_map_err(io::Error::other)
        .with(|bytes: Bytes| ready(Ok::<_, io::Error>(Frame::Binary(bytes))));
    let stream = tokio::io::join(StreamReader::new(rx), SinkWriter::new(CopyToBytes::new(tx)));
    let route = ShareRoute(route_id(share.secret));
    let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
        dispatch(routes.clone(), route.clone(), request.map(Body::new))
    });
    let _live = share.publish()?;
    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(HEARTBEAT)
        .max_concurrent_streams(MAX_STREAMS)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}

async fn publish(mut share: Sharing, routes: Receiver<Router>) -> anyhow::Result<()> {
    if share.identity.is_some() {
        return encrypted::publish(&share, routes).await;
    }
    ensure!(
        share.target == "local"
            || share.target.starts_with("lan:")
            || url::Url::parse(&share.target)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.trim_matches(['[', ']']).to_owned()))
                .and_then(|s| s.parse::<std::net::IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback()),
        "legacy unencrypted relay disabled"
    );
    if let Some(bind) = share.bind {
        let listener = TcpListener::bind(bind).await?;
        share.bound(listener.local_addr()?)?;
        if share.target == "local" {
            // Local preview uses the actual relay protocol with no external traffic.
            tokio::select! {
                result=axum::serve(listener,node()) => result?,
                result=connect(&share,routes) => result?,
            }
        } else {
            let _live = share.publish()?;
            let route = ShareRoute(route_id(share.secret));
            let app = Router::new().fallback_service(tower::service_fn(move |request| {
                dispatch(routes.clone(), route.clone(), request)
            }));
            axum::serve(listener, app).await?;
        }
    } else {
        connect(&share, routes).await?;
    }
    Ok(())
}

pub(super) async fn watch(routes: Receiver<Router>) {
    let mut delay = POLL;
    loop {
        let Ok(Some(share)) = Sharing::read() else {
            tokio::time::sleep(POLL).await;
            continue;
        };
        // One publisher per state directory, even when remote-only and managed gateways coexist.
        let owner = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(crate::config::stored_config_path().with_added_extension("sharing.owner"))
            .and_then(|f| {
                f.try_lock()?;
                Ok(f)
            });
        let Ok(_owner) = owner else {
            tokio::time::sleep(POLL).await;
            continue;
        };
        let mut interval = tokio::time::interval(POLL);
        let attempt = publish(share.clone(), routes.clone());
        tokio::pin!(attempt);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let current=Sharing::read().ok().flatten().filter(|s|s.secret==share.secret);
                    let Some(current)=current else {
                        delay = POLL;
                        break;
                    };
                    if current.ready() { delay = POLL; }
                }
                result = &mut attempt => {
                    let pause = result.as_ref().err()
                        .and_then(|e| e.downcast_ref::<crate::provider::tunnel::RelayPause>())
                        .filter(|p| p.status == StatusCode::TOO_MANY_REQUESTS)
                        .map(|p| Duration::from_secs(p.seconds));
                    let wait = pause.unwrap_or(delay);
                    tracing::warn!(seconds = wait.as_secs(), daily_budget = pause.is_some(), "sharing disconnected; backing off");
                    let retry = tokio::time::Instant::now() + wait;
                    // Only a daily budget refusal warrants a long pause.
                    delay = (delay * 2).min(MAX_BACKOFF);
                    while tokio::time::Instant::now() < retry {
                        tokio::time::sleep(POLL).await;
                        if Sharing::read().ok().flatten().as_ref() != Some(&share) {
                            delay = POLL;
                            break;
                        }
                    }
                    break;
                }
            }
        }
    }
}
