//! Opt-in ECH transport for official GPT hosts, with explicit direct fallback.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use reqwest::{Client, Url};
use rustls::client::{EchConfig, EchMode, EchStatus};
use rustls::pki_types::{EchConfigListBytes, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

mod dns;

pub(crate) const PLUS_DOH: &str = "https://edge.1molchuan.top/plus";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct EchConnection {
    pub(crate) transport_id: uuid::Uuid,
    pub(crate) client: Client,
    pub(crate) tls: Arc<ClientConfig>,
    pub(crate) addresses: Vec<SocketAddr>,
    expires: Instant,
}

pub(crate) struct OfficialEch {
    // At most two hosts. Serialize refreshes to avoid duplicate DNS work.
    cache: Mutex<HashMap<String, EchConnection>>,
    disabled: AtomicBool,
    config_path: std::path::PathBuf,
    provider_id: Option<String>,
    settings: crate::config::EchSettings,
}

impl Default for OfficialEch {
    fn default() -> Self {
        Self::new(None, crate::config::EchSettings::default())
    }
}

impl OfficialEch {
    pub(crate) fn new(provider_id: Option<String>, settings: crate::config::EchSettings) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            disabled: AtomicBool::new(false),
            config_path: crate::config::stored_config_path(),
            provider_id,
            settings,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.settings.enabled && !self.disabled.load(Ordering::Acquire)
    }

    pub(crate) fn fell_back(&self) -> bool {
        self.disabled.load(Ordering::Acquire) || self.settings.fallback_reason.is_some()
    }

    pub(crate) async fn disable(&self, error: anyhow::Error) -> anyhow::Result<()> {
        if self.disabled.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let reason = format!("{error:#}");
        let config_path = self.config_path.clone();
        let provider_id = self.provider_id.clone();
        let expected = self.settings.clone();
        tracing::warn!(
            provider_id,
            reason,
            "official ECH disabled; restoring the ordinary network policy"
        );
        tokio::task::spawn_blocking(move || {
            crate::config::mutate_stored_config_at_path(&config_path, |stored| {
                if provider_id
                    .as_ref()
                    .is_none_or(|id| stored.providers.iter().any(|provider| &provider.id == id))
                    && stored.ech_settings(provider_id.as_deref()) == expected
                {
                    stored.set_ech_settings(
                        provider_id.as_deref(),
                        crate::config::EchSettings {
                            enabled: false,
                            fallback_reason: Some(reason),
                        },
                    );
                }
                Ok(())
            })
        })
        .await
        .context("persist ECH fallback task")?
        .context("ECH disabled in memory, but saving fallback status failed")
    }
}

pub(crate) fn official_host(url: &Url) -> anyhow::Result<&str> {
    ensure!(
        matches!(url.scheme(), "https" | "wss"),
        "ECH requires HTTPS or WSS"
    );
    ensure!(
        url.port_or_known_default() == Some(443),
        "ECH requires port 443"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "ECH URL must not contain credentials"
    );
    let host = url.host_str().context("ECH URL has no host")?;
    ensure!(
        matches!(host, "chatgpt.com" | "api.openai.com"),
        "ECH is limited to chatgpt.com and api.openai.com"
    );
    Ok(host)
}

pub(crate) fn is_official_url(url: &Url) -> bool {
    matches!(url.host_str(), Some("chatgpt.com" | "api.openai.com"))
}

/// Discovery/probing runs outside the gateway transport. Other hosts keep the
/// supplied client, including its timeout and proxy settings.
pub(crate) async fn provider_http_client(
    default: &Client,
    url: &Url,
    timeout: Duration,
    provider_id: Option<&str>,
) -> anyhow::Result<Client> {
    if !is_official_url(url) {
        return Ok(default.clone());
    }
    let stored = tokio::task::spawn_blocking(crate::config::load_stored_config).await??;
    let Some(stored) = stored else {
        return Ok(default.clone());
    };
    let transport = OfficialEch::new(
        provider_id.map(str::to_owned),
        stored.ech_settings(provider_id),
    );
    if transport.active() {
        let attempt =
            tokio::time::timeout(Duration::from_secs(20), transport.connection(url, timeout))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
        match attempt {
            Ok(connection) => return Ok(connection.client),
            Err(error) => transport.disable(error).await?,
        }
    } else if !transport.fell_back() {
        return Ok(default.clone());
    }
    Ok(crate::platform::proxy::auto_proxy(Client::builder())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?)
}

impl OfficialEch {
    pub(crate) async fn connection(
        &self,
        url: &Url,
        timeout: Duration,
    ) -> anyhow::Result<EchConnection> {
        let host = official_host(url)?;
        let mut cache = self.cache.lock().await;
        if let Some(connection) = cache
            .get(host)
            .filter(|entry| entry.expires > Instant::now())
        {
            return Ok(connection.clone());
        }
        // Refresh expired keys; the caller persists and reports a failed refresh.
        cache.remove(host);
        let resolution = dns::resolve(host)
            .await
            .with_context(|| format!("resolve ECH for {host}"))?;
        let tls = tls_config(&resolution.ech, resolution.alpn)?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &resolution.addresses)
            .use_preconfigured_tls(tls.clone())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(timeout)
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .context("build official ECH HTTP client")?;
        let connection = EchConnection {
            transport_id: uuid::Uuid::new_v4(),
            client,
            tls: Arc::new(tls),
            addresses: resolution.addresses,
            expires: Instant::now() + Duration::from_secs(u64::from(resolution.ttl.min(3600))),
        };
        // Prove ECH acceptance before any credential or model body is sent.
        connect_tls(host, &connection, false).await?;
        tracing::info!(event = "ech_client_ready", host, transport_id = %connection.transport_id,
            doh_url = PLUS_DOH, dns_address_count = connection.addresses.len(),
            dns_ttl_seconds = resolution.ttl, "official ECH client ready");
        cache.insert(host.to_owned(), connection.clone());
        Ok(connection)
    }
}

fn tls_config(ech: &[u8], alpn: Vec<Vec<u8>>) -> anyhow::Result<ClientConfig> {
    let config = EchConfig::new(
        EchConfigListBytes::from(ech),
        rustls::crypto::aws_lc_rs::hpke::ALL_SUPPORTED_SUITES,
    )
    .context("DoH returned no compatible ECH configuration")?;
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_ech(EchMode::Enable(config))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = alpn;
    // Disable resumption so each new connection proves ECH acceptance.
    tls.resumption = rustls::client::Resumption::disabled();
    Ok(tls)
}

pub(crate) async fn connect_tls(
    host: &str,
    connection: &EchConnection,
    websocket: bool,
) -> anyhow::Result<(tokio_rustls::client::TlsStream<TcpStream>, SocketAddr)> {
    let mut tls = (*connection.tls).clone();
    if websocket {
        ensure!(
            tls.alpn_protocols
                .iter()
                .any(|protocol| protocol == b"http/1.1"),
            "DoH HTTPS record does not support HTTP/1.1 WebSocket"
        );
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    let connector = TlsConnector::from(Arc::new(tls));
    let name = ServerName::try_from(host.to_owned())?;
    let mut last_error = None;
    for address in &connection.addresses {
        let attempt = async {
            let socket = TcpStream::connect(address)
                .await
                .context("connect to DoH address")?;
            let stream = connector
                .connect(name.clone(), socket)
                .await
                .context("ECH TLS handshake rejected or failed")?;
            ensure!(
                stream.get_ref().1.ech_status() == EchStatus::Accepted,
                "server did not accept ECH"
            );
            let peer = stream
                .get_ref()
                .0
                .peer_addr()
                .context("read ECH peer address")?;
            let local = stream
                .get_ref()
                .0
                .local_addr()
                .context("read ECH local address")?;
            let alpn = stream
                .get_ref()
                .1
                .alpn_protocol()
                .map(String::from_utf8_lossy);
            tracing::info!(event = "ech_tls_accepted", host, transport_id = %connection.transport_id,
                peer_ip = %peer.ip(), peer_port = peer.port(), local_ip = %local.ip(),
                ech_accepted = true, alpn = ?alpn,
                connection_kind = if websocket { "websocket" } else { "preflight" },
                "server accepted ECH TLS handshake");
            Ok::<_, anyhow::Error>((stream, *address))
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = Some(error),
            Err(error) => last_error = Some(error.into()),
        }
    }
    Err(last_error.context("DoH returned no connection addresses")?)
        .context("all ECH connection addresses failed")
}
