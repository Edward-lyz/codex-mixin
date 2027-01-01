//! A public relay is only a WebSocket byte pipe. Trust exactly the certificate
//! fingerprint conveyed by the pairing link, never the outer HTTPS connection.
use super::websocket_proxy::{FirstHop, WebSocketProxy};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use hyper::{StatusCode, client::conn::http2::SendRequest};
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
use tokio_tungstenite_proxy::{
    MaybeTlsStream, WebSocketStream, tungstenite::protocol::WebSocketConfig,
};

pub(crate) const COMMUNITY: &str = "https://mixin.edwardlyz.top/_mixin";
pub(crate) const LINK: &str = "mixin+e2e://mixin.edwardlyz.top/";
// The link identifies the pinned peer, never a caller-selected relay URL.
// Oracle's public HTTPS listener uses port 80 because 443 already serves
// another application. Both outer connections require WebPKI verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Relay {
    Oracle,
    Cloudflare,
}

pub(crate) fn relays() -> &'static [Relay] {
    // A single local fixture must never spill over to either public service.
    #[cfg(debug_assertions)]
    match (
        std::env::var_os("MIXIN_LOCAL_WORKER_PORT"),
        std::env::var_os("MIXIN_LOCAL_BACKUP_PORT"),
    ) {
        (Some(_), None) => return &[Relay::Oracle],
        (None, Some(_)) => return &[Relay::Cloudflare],
        _ => {}
    }
    &[Relay::Oracle, Relay::Cloudflare]
}
// Negotiated only inside the authenticated, pinned HTTP/2 session. Older
// publishers ignore this header and reply with an ordinary conditional GET.
pub(crate) const WATCH: &str = "x-mixin-catalog-watch";
// Keep the H2 connection warm over a 40-minute interactive session.
pub(crate) const IDLE: Duration = Duration::from_secs(2400);
// Activity is just a wake-up hint. Bound the queue to one connection's
// maximum H2 fan-out. Keep no requests, grants or conversation data.
pub(crate) static ACTIVITY: LazyLock<tokio::sync::broadcast::Sender<Activity>> =
    LazyLock::new(|| tokio::sync::broadcast::channel(32).0);

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("community relay returned {status}; retry in {seconds} seconds")]
pub(crate) struct RelayPause {
    pub(crate) status: StatusCode,
    pub(crate) seconds: u64,
}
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

pub(crate) async fn socket(relay: Relay, path: &str) -> anyhow::Result<Socket> {
    let mut url = url::Url::parse(match relay {
        Relay::Oracle => "https://oracle.edwardlyz.top:80",
        Relay::Cloudflare => COMMUNITY,
    })?;
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid relay URL"))?;
    #[cfg(debug_assertions)]
    if std::env::var_os("MIXIN_LOCAL_WORKER_PORT").is_some()
        || std::env::var_os("MIXIN_LOCAL_BACKUP_PORT").is_some()
    {
        let port = std::env::var(match relay {
            Relay::Oracle => "MIXIN_LOCAL_WORKER_PORT",
            Relay::Cloudflare => "MIXIN_LOCAL_BACKUP_PORT",
        })?;
        url = url::Url::parse(&format!("ws://127.0.0.1:{}/_mixin", port.parse::<u16>()?))?;
    }
    url.set_path(&format!("/_mixin/v2/{path}"));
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
    // The DO prepends the DATA opcode and a big-endian u16 to client frames.
    let limit = if path.starts_with("host/") {
        FRAME + 3
    } else {
        FRAME
    };
    let connector = tokio_tungstenite_proxy::Connector::Rustls(outer);
    let (socket, _) = tokio_tungstenite_proxy::client_async_tls_with_config(
        url.as_str(),
        tcp,
        Some(
            WebSocketConfig::default()
                .max_message_size(Some(limit))
                .max_frame_size(Some(limit)),
        ),
        Some(connector),
    )
    .await
    .map_err(|error| {
        let tokio_tungstenite_proxy::tungstenite::Error::Http(reply) = &error else {
            return anyhow::Error::new(error);
        };
        let status = reply.status();
        let after = reply
            .headers()
            .get(hyper::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let seconds = match (status, after) {
            // The daily reset is never more than one day away. A full room
            // also returns 429, but without a daily reset header.
            (StatusCode::TOO_MANY_REQUESTS, Some(n)) => n.clamp(1, 86_400),
            // A transient failure cannot silence one route past the
            // relay's maximum one-minute rebalance cooldown.
            // Both relays use a five-second offline interval.
            (StatusCode::SERVICE_UNAVAILABLE, n) => n.unwrap_or(5).clamp(1, 60),
            (StatusCode::CONFLICT, n) => n.unwrap_or(1).clamp(1, 60),
            _ => return anyhow::Error::new(error),
        };
        anyhow::Error::new(RelayPause { status, seconds })
    })?;
    Ok(socket)
}

pub(crate) mod codec;
pub(crate) mod events;
pub(crate) mod queue;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use queue::{Budget, Queue, Writer};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio::{sync::OnceCell, time::Instant};
use tokio_tungstenite_proxy::tungstenite::Message;
use tokio_util::{io::StreamReader, task::AbortOnDropHandle};

// V2 wire ceiling. One H2 frame is the bulk send threshold; this amortizes
// Worker invocations without waiting for a full MiB of application data.
pub(crate) const FRAME: usize = 1 << 20;
// Both relay implementations admit at most sixteen clients per room.
pub(crate) const CLIENT_SLOTS: usize = 16;
pub(crate) const BULK: usize = 256 * 1024;
// Several in-flight turns fit in one round trip on high-latency relay paths.
pub(crate) const STREAM_WINDOW: u32 = 4 * FRAME as u32;
pub(crate) const CONNECTION_WINDOW: u32 = 2 * STREAM_WINDOW;
// Bound untrusted WebSocket registration and TLS handshakes alike.
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(15);
pub(crate) const REV: &str = "x-mixin-catalog-rev";
pub(crate) type Activity = (String, Option<String>);

#[derive(Debug)]
struct PinnedCertVerifier {
    pin: String,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity.as_ref()) != self.pin
            || ServerName::try_from(SERVER_NAME).ok().as_ref() != Some(name)
        {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("relay requires TLS 1.3".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn pipe(socket: Socket) -> impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {
    let (mut tx, mut rx) = socket.split();
    let budget = Arc::new(Budget::default());
    let queue = Queue::new(budget.clone());
    let writer = Writer::new(queue.clone());
    let mut sending = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            if let Some(deadline) = queue.deadline() {
                if deadline <= Instant::now() {
                    if let Err(error) = tx.send(Message::Binary(queue.take(FRAME))).await {
                        queue.close();
                        return io::Error::other(error);
                    }
                    continue;
                }
                tokio::select! {
                    _ = budget.wake.notified() => (),
                    _ = tokio::time::sleep_until(deadline) => (),
                }
            } else {
                budget.wake.notified().await;
            }
        }
    }));
    let incoming = async_stream::try_stream! {
        loop {
            let message = tokio::select! {
                result = &mut sending => Err(result.unwrap_or_else(io::Error::other)),
                frame = rx.try_next() => frame.map_err(io::Error::other),
            }?;
            match message {
                Some(Message::Binary(bytes)) if !bytes.is_empty() => yield bytes,
                Some(Message::Ping(_) | Message::Pong(_)) => continue,
                Some(Message::Close(_)) | None => break,
                _ => Err(io::Error::other("invalid client relay frame"))?,
            }
        }
    };
    let read: std::pin::Pin<Box<dyn futures_util::Stream<Item = io::Result<Bytes>> + Send>> =
        Box::pin(incoming);
    tokio::io::join(StreamReader::new(read), writer)
}

type Sender = SendRequest<reqwest::Body>;
#[derive(Clone)]
struct Live {
    sender: Sender,
    history: codec::History,
    relay: Relay,
}
#[derive(Default)]
struct Channel {
    live: Arc<OnceCell<Live>>,
    history: codec::History,
    // Keep both the deadline and its cause local to this pin and route.
    retry: [Option<(Instant, StatusCode)>; 2],
    probe: Option<Instant>,
    last: Option<Instant>,
}
type Session = Arc<Mutex<Channel>>;
static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(Default::default);

async fn channel(pin: &str) -> anyhow::Result<Live> {
    let slot = {
        let mut sessions = SESSIONS.lock().await;
        sessions.retain(|_, s| {
            Arc::strong_count(s) > 1
                || s.try_lock().is_ok_and(|cached| {
                    cached
                        .retry
                        .iter()
                        .flatten()
                        .any(|(end, _)| *end > Instant::now())
                        || cached.live.initialized()
                        || cached.last.is_some_and(|at| at.elapsed() < IDLE)
                })
        });
        sessions.entry(pin.to_owned()).or_default().clone()
    };
    let cell = {
        let mut cached = slot.lock().await;
        if cached
            .live
            .get()
            .is_some_and(|live| live.sender.is_closed())
        {
            cached.live = Arc::default();
        }
        if cached.last.is_some_and(|at| at.elapsed() >= IDLE) {
            cached.history = codec::History::default();
        }
        cached.last = Some(Instant::now());
        // While the backup is healthy, probe the preferred route on activity
        // only. Existing streams continue on the old H2 connection.
        if cached
            .live
            .get()
            .is_some_and(|live| live.relay == Relay::Cloudflare)
            && relays().contains(&Relay::Oracle)
            && cached.retry[Relay::Oracle as usize].is_none_or(|(until, _)| until <= Instant::now())
            && cached.probe.is_none_or(|at| at <= Instant::now())
        {
            cached.probe = Some(Instant::now() + PROBE_INTERVAL);
            let previous = cached.live.clone();
            let slot = slot.clone();
            let pin = pin.to_owned();
            tokio::spawn(async move {
                let next = Arc::new(OnceCell::new());
                if let Ok(live) = dial(&pin, Relay::Oracle, &slot, &next).await {
                    let mut cached = slot.lock().await;
                    if Arc::ptr_eq(&cached.live, &previous) && next.set(live).is_ok() {
                        cached.live = next;
                        tracing::info!("preferred community relay restored");
                    }
                }
            });
        }
        cached.live.clone()
    };
    // OnceCell coordinates concurrent first requests without holding the
    // pool or the session mutex during either WebSocket or TLS negotiation.
    let live = cell
        .get_or_try_init(|| async {
            // Select a verified channel before dispatch. Never replay a model
            // request or a one-time pairing ticket after sending its body.
            let mut failure = None;
            let mut pause: Option<RelayPause> = None;
            for &relay in relays() {
                match dial(pin, relay, &slot, &cell).await {
                    Ok(live) => {
                        if relay == Relay::Cloudflare {
                            slot.lock().await.probe = Some(Instant::now() + PROBE_INTERVAL);
                            tracing::info!("using backup community relay");
                        }
                        return Ok(live);
                    }
                    Err(error) => {
                        if let Some(wait) = error.downcast_ref::<RelayPause>() {
                            if pause.is_none_or(|old| wait.seconds < old.seconds) {
                                pause = Some(*wait);
                            }
                        } else {
                            failure = Some(error);
                        }
                    }
                }
            }
            Err(failure
                .or_else(|| pause.map(anyhow::Error::new))
                .context("no community relay configured")?)
        })
        .await?;
    Ok(live.clone())
}

// Leave time for the backup within the share command's 12 s readiness check.
const ROUTE_TIMEOUT: Duration = Duration::from_secs(5);
// Match the publisher's maximum reconnect interval without idle probes.
const PROBE_INTERVAL: Duration = Duration::from_secs(30);

async fn dial(
    pin: &str,
    relay: Relay,
    slot: &Session,
    cell: &Arc<OnceCell<Live>>,
) -> anyhow::Result<Live> {
    if let Some((until, status)) = slot.lock().await.retry[relay as usize]
        && let Some(remaining) = until.checked_duration_since(Instant::now())
        && !remaining.is_zero()
    {
        return Err(RelayPause {
            status,
            seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
        }
        .into());
    }
    let result = tokio::time::timeout(ROUTE_TIMEOUT, async {
        let ws = socket(relay, &format!("client/{pin}")).await?;
        connect(pin, relay, ws, slot, cell).await
    })
    .await
    .context("community relay handshake timed out")?;
    if let Err(error) = &result
        && let Some(pause) = error.downcast_ref::<RelayPause>()
    {
        slot.lock().await.retry[relay as usize] = Some((
            Instant::now() + Duration::from_secs(pause.seconds),
            pause.status,
        ));
    }
    result
}

async fn connect(
    pin: &str,
    relay: Relay,
    ws: Socket,
    slot: &Session,
    cell: &Arc<OnceCell<Live>>,
) -> anyhow::Result<Live> {
    let provider = hybrid_provider();
    let verifier = PinnedCertVerifier {
        pin: pin.to_owned(),
        algorithms: provider.signature_verification_algorithms,
    };
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from(SERVER_NAME)?, pipe(ws))
        .await?;
    verify_session(tls.get_ref().1)?;
    let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_frame_size(BULK as u32)
        .handshake(TokioIo::new(tls))
        .await?;
    let weak = Arc::downgrade(slot);
    let current = Arc::downgrade(cell);
    tokio::spawn(async move {
        tokio::pin!(connection);
        let mut deadline = Instant::now() + IDLE;
        let completed = loop {
            let closed = tokio::select! {
                _ = &mut connection => true,
                _ = tokio::time::sleep_until(deadline) => false,
            };
            let Some(slot) = weak.upgrade() else {
                break closed;
            };
            let mut cached = slot.lock().await;
            if !current.ptr_eq(&Arc::downgrade(&cached.live)) {
                break closed;
            }
            deadline = cached.last.unwrap_or_else(Instant::now) + IDLE;
            if closed || deadline <= Instant::now() {
                cached.live = Arc::default();
                break closed;
            }
        };
        // Dropping the pool entry permits active response streams to finish.
        if !completed {
            let _ = connection.await;
        }
    });
    Ok(Live {
        sender,
        history: slot.lock().await.history.clone(),
        relay,
    })
}

pub(crate) async fn execute(
    request: reqwest::Request,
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
    let activity =
        !matches!(resource, "mixin/v1/models" | "mixin/v1/pair") && ACTIVITY.receiver_count() > 0;
    let pin = pin.to_owned();
    let uri = format!("https://{SERVER_NAME}/{resource}").parse()?;
    let live = tokio::time::timeout(HANDSHAKE, channel(&pin))
        .await
        .context("relay handshake timed out")??;
    let mut response = tokio::time::timeout(timeout, codec::send(live, uri, request))
        .await
        .context("remote gateway timed out")??;
    let rev = response.headers_mut().remove(REV);
    if activity {
        let _ = ACTIVITY.send((
            pin,
            rev.and_then(|value| value.to_str().ok().map(str::to_owned)),
        ));
    }
    let subscription = watching && response.headers().get(WATCH).is_some_and(|v| v == "1");
    let (parts, body) = response.into_parts();
    let body = axum::body::Body::new(body);
    if subscription {
        return Ok(hyper::Response::from_parts(
            parts,
            reqwest::Body::wrap_stream(body.into_data_stream()),
        )
        .into());
    }
    codec::receive(parts, body, timeout)
}
