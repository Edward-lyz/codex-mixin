use crate::platform::proxy::ProxySelection;
use anyhow::Context;
use rustls::pki_types::ServerName;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite_proxy::tungstenite::client::IntoClientRequest;
use tokio_tungstenite_proxy::tungstenite::handshake::client::Request;
use tokio_tungstenite_proxy::tungstenite::proxy::ProxyConfig;
use tokio_tungstenite_proxy::{MaybeTlsStream, WebSocketStream, client_async_tls_with_config};
use tokio_util::either::Either;

#[cfg(test)]
#[path = "../../../tests/websocket_proxy/tls.rs"]
mod tls_tests;

// Only connections with a TLS first hop need storage for that TLS session.
type FirstHop = Either<TcpStream, Box<TlsStream<TcpStream>>>;
pub(crate) type UpstreamWebSocket = WebSocketStream<MaybeTlsStream<FirstHop>>;

fn log_official_websocket(
    stream: &UpstreamWebSocket,
    host: &str,
    ech_accepted: bool,
) -> anyhow::Result<()> {
    let socket = match stream.get_ref().get_ref() {
        Either::Left(tcp) => tcp,
        Either::Right(tls) => tls.get_ref().0,
    };
    let peer = socket.peer_addr().context("read official WebSocket peer")?;
    let local = socket
        .local_addr()
        .context("read official WebSocket local address")?;
    tracing::info!(event = "official_websocket_connected", host,
        peer_ip = %peer.ip(), peer_port = peer.port(), local_ip = %local.ip(), local_port = local.port(),
        ech_accepted, transport = if ech_accepted { "ech" } else { "non_ech" },
        phase = "websocket_upgrade", "official WebSocket connected");
    Ok(())
}

pub(crate) async fn connect_official_websocket<R>(
    request: R,
    upstream: &crate::upstream::UpstreamAccess,
    proxy_env: &ProxySelection,
    provider_id: &str,
) -> anyhow::Result<UpstreamWebSocket>
where
    R: IntoClientRequest + Unpin,
{
    let request = request.into_client_request()?;
    let url = reqwest::Url::parse(&request.uri().to_string())?;
    let (stream, ech_accepted) = if let Some(tls) = upstream.official_tls(&url, provider_id).await?
    {
        let accepted = tls.get_ref().1.ech_status() == rustls::client::EchStatus::Accepted;
        let transport = MaybeTlsStream::Plain(Either::Right(Box::new(tls)));
        let (stream, _) = tokio_tungstenite_proxy::client_async(request, transport).await?;
        (stream, accepted)
    } else {
        // After an ECH failure the official path returns to the ordinary
        // network policy (environment, then system static proxy, then direct),
        // matching `official_default_client`. Passing an empty selection here
        // forced a direct WebSocket even when HTTPS_PROXY was set.
        (connect_upstream_websocket(request, proxy_env).await?, false)
    };
    log_official_websocket(
        &stream,
        url.host_str().context("official WebSocket has no host")?,
        ech_accepted,
    )?;
    Ok(stream)
}

pub(crate) async fn connect_upstream_websocket<R>(
    request: R,
    proxy_env: &ProxySelection,
) -> anyhow::Result<UpstreamWebSocket>
where
    R: IntoClientRequest + Unpin,
{
    let request = request
        .into_client_request()
        .context("failed to build websocket request")?;
    // Select aws-lc-rs explicitly because transitive deps also enable ring.
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    })
    .with_no_client_auth();
    connect_websocket(request, proxy_env, Arc::new(tls)).await
}

async fn connect_websocket(
    request: Request,
    proxy_env: &ProxySelection,
    tls: Arc<rustls::ClientConfig>,
) -> anyhow::Result<UpstreamWebSocket> {
    let uri = request.uri();
    let host = uri.host().context("websocket request has no host")?;
    let scheme = uri
        .scheme_str()
        .context("websocket request has no scheme")?;
    let default_port = match scheme {
        "wss" => 443,
        "ws" => 80,
        _ => anyhow::bail!("websocket request has an unsupported scheme"),
    };
    let port = uri.port_u16().unwrap_or(default_port);
    let socket = match proxy_env.select(scheme, host, port) {
        Some(value) => {
            let proxy = WebSocketProxy::parse(&value)?;
            proxy.connect(host, port, tls.clone()).await?
        }
        None => Either::Left(
            TcpStream::connect(format!("{host}:{port}"))
                .await
                .context("failed to connect to websocket upstream")?,
        ),
    };
    let connector = tokio_tungstenite_proxy::Connector::Rustls(tls);
    let (stream, _) = client_async_tls_with_config(request, socket, None, Some(connector))
        .await
        .context("websocket handshake failed")?;
    Ok(stream)
}

struct WebSocketProxy {
    tunnel: ProxyConfig,
    tls_name: Option<ServerName<'static>>,
}

impl WebSocketProxy {
    fn parse(value: &str) -> anyhow::Result<Self> {
        // The fork's parse errors can contain raw userinfo. Discard their payload.
        let parse_tunnel = |address: &str| {
            ProxyConfig::parse(address)
                .map_err(|_| anyhow::anyhow!("invalid or unsupported websocket proxy URL"))
        };
        let value = value.trim();
        if !value
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
        {
            return Ok(Self {
                tunnel: parse_tunnel(value)?,
                tls_name: None,
            });
        }
        // An HTTPS proxy speaks the fork's ordinary HTTP CONNECT protocol inside TLS.
        let mut url = reqwest::Url::parse(value).context("invalid HTTPS proxy URL")?;
        let port = url.port().unwrap_or(443);
        url.set_scheme("http")
            .map_err(|()| anyhow::anyhow!("invalid HTTPS proxy URL"))?;
        let mut tunnel = parse_tunnel(url.as_str())?;
        tunnel.port = port;
        let name = ServerName::try_from(tunnel.host.trim_matches(['[', ']']).to_owned())
            .context("invalid websocket proxy TLS hostname")?;
        Ok(Self {
            tunnel,
            tls_name: Some(name),
        })
    }

    async fn connect(
        self,
        host: &str,
        port: u16,
        tls: Arc<rustls::ClientConfig>,
    ) -> anyhow::Result<FirstHop> {
        let tcp = TcpStream::connect(self.tunnel.authority())
            .await
            .context("failed to connect to websocket proxy")?;
        let transport = match self.tls_name {
            Some(name) => {
                let socket = TlsConnector::from(tls)
                    .connect(name, tcp)
                    .await
                    .context("websocket proxy TLS handshake failed")?;
                Either::Right(Box::new(socket))
            }
            None => Either::Left(tcp),
        };
        tokio_tungstenite_proxy::proxy::connect_via_proxy(transport, &self.tunnel, host, port)
            .await
            .context("failed to establish websocket proxy tunnel")
    }
}
