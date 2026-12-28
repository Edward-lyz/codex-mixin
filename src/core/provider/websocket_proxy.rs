//! First-hop transport shared by WebSocket clients. Callers choose the proxy
//! policy; TLS to the destination is independent of TLS to the proxy.
use anyhow::Context;
use rustls::pki_types::ServerName;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite_proxy::tungstenite::proxy::ProxyConfig;
use tokio_util::either::Either;

// Only connections with a TLS first hop need storage for that TLS session.
pub(crate) type FirstHop = Either<TcpStream, Box<TlsStream<TcpStream>>>;

pub(crate) struct WebSocketProxy {
    tunnel: ProxyConfig,
    tls_name: Option<ServerName<'static>>,
}

impl WebSocketProxy {
    pub(crate) fn parse(value: &str) -> anyhow::Result<Self> {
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

    pub(crate) async fn connect(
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
