//! A public relay is only a WebSocket byte pipe. Trust exactly the certificate
//! fingerprint conveyed by the pairing link, never the outer HTTPS connection.
use super::websocket_proxy::{FirstHop, WebSocketProxy};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, TryStreamExt, future::ready};
use hyper::client::conn::http2::SendRequest;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{net::TcpStream, sync::Mutex};
use tokio_tungstenite_proxy::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
use tokio_util::io::{CopyToBytes, SinkWriter, StreamReader};

pub(crate) const COMMUNITY: &str = "https://mixin.edwardlyz.top/_mixin";
pub(crate) const LINK: &str = "mixin+e2e://mixin.edwardlyz.top/";
// Negotiated only inside the authenticated, pinned HTTP/2 session. Older
// publishers ignore this header and reply with an ordinary conditional GET.
pub(crate) const WATCH: &str = "x-mixin-catalog-watch";
pub(crate) const IDLE: Duration = Duration::from_secs(600);
// Activity is just a wake-up hint. Bound the queue to one connection's
// maximum H2 fan-out. Keep no requests, grants or conversation data.
pub(crate) static ACTIVITY: LazyLock<tokio::sync::broadcast::Sender<String>> =
    LazyLock::new(|| tokio::sync::broadcast::channel(32).0);

#[derive(Debug, thiserror::Error)]
#[error("community relay daily budget exhausted; retry in {0} seconds")]
pub(crate) struct BudgetPause(pub u64);
// This origin must never resolve through ordinary DNS, including on old clients.
const INTERNAL: &str = "https://relay.mixin.invalid/";
const SERVER_NAME: &str = "relay.mixin.invalid";

// Require the hybrid group on the end-to-end connection, independently of
// which TLS groups Cloudflare negotiates on its two outer WebSockets.
fn hybrid_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
}

pub(crate) fn verify_session(state: &rustls::CommonState) -> anyhow::Result<()> {
    let group = state
        .negotiated_key_exchange_group()
        .context("missing tunnel key exchange")?
        .name();
    ensure!(
        group == rustls::NamedGroup::X25519MLKEM768 && state.alpn_protocol() == Some(b"h2"),
        "encrypted relay requires TLS 1.3 with X25519MLKEM768 and HTTP/2"
    );
    tracing::debug!(?group, "remote sharing handshake verified");
    Ok(())
}
pub(crate) fn is_tunnel(url: &str) -> bool {
    url.starts_with(INTERNAL)
}
pub(crate) fn relay_pin(base: &str) -> Option<&str> {
    base.strip_prefix(INTERNAL)?
        .strip_suffix(super::remote::MOUNT)
}
pub(crate) fn root(pin: &str) -> String {
    format!("{INTERNAL}{pin}")
}
pub(crate) fn validate_pin(pin: &str) -> anyhow::Result<()> {
    ensure!(
        URL_SAFE_NO_PAD
            .decode(pin)
            .is_ok_and(|v| v.len() == ring::digest::SHA256.output_len()),
        "invalid pairing fingerprint"
    );
    Ok(())
}
fn fingerprint(der: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, der))
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Identity {
    certificate: Vec<u8>,
    private_key: Vec<u8>,
}
impl Identity {
    pub(crate) fn generate() -> anyhow::Result<Self> {
        let key = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()])?;
        Ok(Self {
            certificate: key.cert.der().to_vec(),
            private_key: key.signing_key.serialize_der(),
        })
    }
    pub(crate) fn pin(&self) -> String {
        fingerprint(&self.certificate)
    }
    pub(crate) fn acceptor(&self) -> anyhow::Result<tokio_rustls::TlsAcceptor> {
        let mut cfg = rustls::ServerConfig::builder_with_provider(hybrid_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(self.certificate.clone())],
                PrivatePkcs8KeyDer::from(self.private_key.clone()).into(),
            )?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
    }
    pub(crate) fn certificate(&self) -> Bytes {
        Bytes::copy_from_slice(&self.certificate)
    }
}

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<FirstHop>>;

// Keep proxy credentials out of CLI arguments, child environments, exported
// configuration, and HTTP clients that talk to model providers.
async fn relay_proxy() -> anyhow::Result<Option<WebSocketProxy>> {
    use tokio::io::AsyncReadExt;
    let path = crate::platform::mixin_config_path().with_added_extension("relay-proxy");
    let entry = match tokio::fs::symlink_metadata(&path).await {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("cannot inspect relay proxy configuration"),
    };
    // Avoid blocking on pipes and treating a dangling link as direct access.
    ensure!(entry.is_file(), "expected a regular relay proxy file");
    if crate::platform::owner_only_status(&entry) == crate::platform::OwnerOnlyStatus::NotApplicable
    {
        // POSIX mode bits cannot establish privacy on ACL-based filesystems.
        let private_path = path.clone();
        tokio::task::spawn_blocking(move || {
            crate::platform::restrict_owner_only_file(&private_path)
        })
        .await??;
    }
    let file = tokio::fs::File::open(path)
        .await
        .context("cannot open relay proxy configuration")?;
    let metadata = file.metadata().await?;
    ensure!(
        metadata.is_file()
            && !matches!(
                crate::platform::owner_only_status(&metadata),
                crate::platform::OwnerOnlyStatus::TooOpen(_)
            ),
        "relay proxy configuration must be a private regular file"
    );
    // One URL, bounded even if a concurrent writer grows the file.
    const MAX_PROXY_BYTES: u64 = 4096;
    let mut value = String::new();
    file.take(MAX_PROXY_BYTES + 1)
        .read_to_string(&mut value)
        .await?;
    ensure!(
        value.len() as u64 <= MAX_PROXY_BYTES,
        "relay proxy URL is too long"
    );
    let value = value.trim();
    let url = url::Url::parse(value).context("invalid relay proxy URL")?;
    ensure!(
        url.has_host()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && !value.chars().any(char::is_control)
            && (url.scheme() == "https"
                || (url.scheme() == "http"
                    && url.username().is_empty()
                    && url.password().is_none())),
        "use an HTTPS proxy or an HTTP CONNECT proxy without credentials"
    );
    Ok(Some(WebSocketProxy::parse(url.as_str())?))
}

pub(crate) async fn socket(path: &str) -> anyhow::Result<Socket> {
    let mut url = url::Url::parse(COMMUNITY)?;
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid relay URL"))?;
    #[cfg(debug_assertions)]
    if let Ok(port) = std::env::var("MIXIN_LOCAL_WORKER_PORT") {
        url = url::Url::parse(&format!("ws://127.0.0.1:{}/_mixin", port.parse::<u16>()?))?;
    }
    url.set_path(&format!("/_mixin/{path}"));
    let host = url.host_str().context("relay host")?;
    let port = url.port_or_known_default().context("relay port")?;
    let outer = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
    .with_no_client_auth();
    let outer = Arc::new(outer);
    // The debug loopback simulator always stays local. A configured proxy
    // failure must not silently fall back to direct access.
    let tcp = if url.scheme() == "wss"
        && let Some(proxy) = relay_proxy().await?
    {
        proxy.connect(host, port, outer.clone()).await?
    } else {
        FirstHop::Left(TcpStream::connect((host, port)).await?)
    };
    let connector = tokio_tungstenite_proxy::Connector::Rustls(outer);
    let (socket, _) = tokio_tungstenite_proxy::client_async_tls_with_config(
        url.as_str(),
        tcp,
        None,
        Some(connector),
    )
    .await
    .map_err(|error| {
        if let tokio_tungstenite_proxy::tungstenite::Error::Http(reply) = &error
            && reply.status().as_u16() == 429
            && let Some(seconds) = reply
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
        {
            // The daily reset is never more than one day away.
            return anyhow::Error::new(BudgetPause(seconds.clamp(1, 86_400)));
        }
        anyhow::Error::new(error)
    })?;
    Ok(socket)
}

pub(crate) fn pipe(
    socket: Socket,
) -> impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {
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
        .with(|data: Bytes| ready(Ok::<_, io::Error>(Message::Binary(data))));
    tokio::io::join(StreamReader::new(rx), SinkWriter::new(CopyToBytes::new(tx)))
}

type Sender = SendRequest<reqwest::Body>;
#[derive(Default)]
struct Channel {
    live: Option<(Sender, tokio::time::Instant)>,
    retry: Option<tokio::time::Instant>,
}
type Session = Arc<Mutex<Channel>>;
// Reuse a multiplexed encrypted session for discovery, quotas and inference.
// Clone the per-host lock before doing I/O so unrelated hosts do not block.
static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);

async fn channel(pin: &str) -> anyhow::Result<Sender> {
    let slot = {
        let mut sessions = SESSIONS.lock().await;
        sessions.retain(|_, s| {
            Arc::strong_count(s) > 1
                || s.try_lock().is_ok_and(|cached| {
                    cached
                        .retry
                        .is_some_and(|end| end > tokio::time::Instant::now())
                        || cached
                            .live
                            .as_ref()
                            .is_some_and(|(sender, _)| !sender.is_closed())
                })
        });
        sessions.entry(pin.to_owned()).or_default().clone()
    };
    let mut cached = slot.lock().await;
    if let Some((sender, last)) = cached.live.as_mut().filter(|(s, _)| !s.is_closed()) {
        *last = tokio::time::Instant::now();
        return Ok(sender.clone());
    }
    if let Some(end) = cached.retry
        && let Some(remaining) = end.checked_duration_since(tokio::time::Instant::now())
    {
        return Err(BudgetPause(remaining.as_secs().max(1)).into());
    }
    let mut ws = socket(&format!("client/{pin}"))
        .await
        .inspect_err(|error| {
            if let Some(pause) = error.downcast_ref::<BudgetPause>() {
                cached.retry = Some(tokio::time::Instant::now() + Duration::from_secs(pause.0));
            }
        })?;
    let Some(Message::Binary(der)) = ws.try_next().await? else {
        anyhow::bail!("publisher unavailable")
    };
    // The relay may replace any packet. Check the out-of-band pin before the
    // normal WebPKI chain, name, time and TLS proof-of-possession checks.
    ensure!(
        fingerprint(&der) == pin,
        "publisher certificate does not match the invitation"
    );
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(der.to_vec()))?;
    let mut cfg = rustls::ClientConfig::builder_with_provider(hybrid_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from(SERVER_NAME)?, pipe(ws))
        .await?;
    verify_session(tls.get_ref().1)?;
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let now = tokio::time::Instant::now();
    cached.live = Some((sender.clone(), now));
    cached.retry = None;
    // Do not leave a socket subscribed indefinitely after a provider is removed.
    // Dropping the pool's handle still permits active response bodies to finish.
    let weak = Arc::downgrade(&slot);
    tokio::spawn(async move {
        // Sessions stay warm across nearby turns without a network keepalive.
        loop {
            tokio::time::sleep(IDLE).await;
            let Some(slot) = weak.upgrade() else { break };
            let mut session = slot.lock().await;
            let Some((sender, last)) = session.live.as_ref() else {
                break;
            };
            if sender.is_closed() || last.elapsed() >= IDLE {
                session.live.take();
                break;
            }
        }
    });
    Ok(sender)
}

pub(crate) async fn execute(
    mut request: reqwest::Request,
    timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    let raw = request
        .url()
        .as_str()
        .strip_prefix(INTERNAL)
        .context("invalid relay origin")?;
    let (pin, resource) = raw.split_once('/').context("missing relay route")?;
    validate_pin(pin)?;
    ensure!(resource.starts_with("mixin/v1/"), "invalid relay resource");
    let watching =
        resource == "mixin/v1/models" && request.headers().get(WATCH).is_some_and(|v| v == "1");
    let activity = (!matches!(resource, "mixin/v1/models" | "mixin/v1/pair")
        && ACTIVITY.receiver_count() > 0)
        .then(|| pin.to_owned());
    let uri = format!("https://{SERVER_NAME}/{resource}");
    let mut sender = tokio::time::timeout(Duration::from_secs(15), channel(pin))
        .await
        .context("relay handshake timed out")??;
    let mut inner = hyper::Request::builder()
        .method(request.method())
        .uri(uri)
        .version(hyper::Version::HTTP_2)
        .body(
            request
                .body_mut()
                .take()
                .unwrap_or_else(|| reqwest::Body::from(Bytes::new())),
        )?;
    *inner.headers_mut() = std::mem::take(request.headers_mut());
    inner.headers_mut().remove(hyper::header::HOST);
    inner.headers_mut().remove(hyper::header::ACCEPT_ENCODING);
    let response = tokio::time::timeout(timeout, async {
        sender.ready().await?;
        sender.send_request(inner).await
    })
    .await
    .context("remote gateway timed out")??;
    if let Some(pin) = activity {
        let _ = ACTIVITY.send(pin);
    }
    let subscription = watching && response.headers().get(WATCH).is_some_and(|v| v == "1");
    // An idle peer must not keep a disconnected recipient's stream alive.
    let (parts, body) = response.into_parts();
    let mut body = axum::body::Body::new(body).into_data_stream();
    if subscription {
        // The catalog follower owns this stream's idle deadline. Waiting for
        // one invalidation should never turn into periodic request timeouts.
        return Ok(hyper::Response::from_parts(parts, reqwest::Body::wrap_stream(body)).into());
    }
    let stream = async_stream::stream! {
        loop {
            match tokio::time::timeout(timeout,body.next()).await {
                Ok(Some(chunk))=>yield chunk.map_err(io::Error::other),
                Ok(None)=>break,
                Err(error)=>{yield Err(io::Error::other(error)); break;}
            }
        }
    };
    Ok(hyper::Response::from_parts(parts, reqwest::Body::wrap_stream(stream)).into())
}
