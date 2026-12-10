use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite_proxy::tungstenite::Message;
use tokio_tungstenite_proxy::tungstenite::client::IntoClientRequest;
use tokio_tungstenite_proxy::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite_proxy::tungstenite::http::header;

use super::{UpstreamWebSocket, connect_websocket};
use crate::platform::proxy::ProxySelection;

const PROXY_CERT: &[u8] = include_bytes!("fixtures/proxy.der");
const ORIGIN_CERT: &[u8] = include_bytes!("fixtures/origin.der");
const USERINFO: &str = "proxy%40fixture:pass%3A%2Ffixture";
// The decoded Basic user and password are "proxy@fixture" and "pass:/fixture".
const BASIC: &str = "Basic cHJveHlAZml4dHVyZTpwYXNzOi9maXh0dXJl";
const ORIGIN_AUTH: &str = "Bearer origin-fixture";
const ORIGIN_URL: &str = "wss://origin.test/v1/responses?turn=1";
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";
const DEADLINE: Duration = Duration::from_secs(10);

fn tls_server(cert: &'static [u8]) -> TlsAcceptor {
    let key = PrivatePkcs8KeyDer::from(include_bytes!("fixtures/server-key.der").as_slice());
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(cert)], key.into())
            .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

async fn open(proxy_url: &str, trust_test_ca: bool) -> anyhow::Result<UpstreamWebSocket> {
    let mut roots = RootCertStore::empty();
    if trust_test_ca {
        roots
            .add(CertificateDer::from(
                include_bytes!("fixtures/ca.der").as_slice(),
            ))
            .unwrap();
    }
    let tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let proxy =
        ProxySelection::from_lookup(&|name| (name == "HTTPS_PROXY").then(|| proxy_url.to_owned()));
    let mut request = ORIGIN_URL.into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, ORIGIN_AUTH.parse().unwrap());
    connect_websocket(request, &proxy, Arc::new(tls)).await
}

async fn connection_error(proxy_url: &str, trust_test_ca: bool) -> String {
    let Err(error) = open(proxy_url, trust_test_ca).await else {
        panic!("connection unexpectedly succeeded");
    };
    let chain = format!("{error:#}");
    for value in [
        "proxy%40fixture",
        "proxy@fixture",
        "pass%3A%2Ffixture",
        "pass:/fixture",
        BASIC.strip_prefix("Basic ").unwrap(),
    ] {
        assert!(
            !chain.contains(value),
            "proxy credentials appeared in the error chain"
        );
    }
    chain
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

fn proxy_url(listener: &TcpListener, host: &str) -> String {
    format!(
        "https://{USERINFO}@{host}:{}",
        listener.local_addr().unwrap().port()
    )
}

async fn accept_connect(listener: TcpListener) -> tokio_rustls::server::TlsStream<TcpStream> {
    let socket = listener.accept().await.unwrap().0;
    let mut tls = tls_server(PROXY_CERT).accept(socket).await.unwrap();
    assert_eq!(tls.get_ref().1.server_name(), Some("localhost"));
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert!(head.len() < 8192, "unterminated CONNECT request");
        head.push(tls.read_u8().await.unwrap());
    }
    let head = String::from_utf8(head).unwrap();
    assert_eq!(
        head.lines().next(),
        Some("CONNECT origin.test:443 HTTP/1.1")
    );
    let header = |key: &str| {
        head.lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim())
    };
    assert_eq!(header("Host"), Some("origin.test:443"));
    assert_eq!(header("Proxy-Authorization"), Some(BASIC));
    assert_eq!(header("Authorization"), None);
    tls
}

struct CheckOriginRequest;

impl Callback for CheckOriginRequest {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        assert_eq!(
            request.uri().path_and_query().unwrap().as_str(),
            "/v1/responses?turn=1"
        );
        assert_eq!(request.headers()[header::AUTHORIZATION], ORIGIN_AUTH);
        assert!(!request.headers().contains_key(header::PROXY_AUTHORIZATION));
        Ok(response)
    }
}

#[tokio::test]
async fn wss_frames_cross_an_authenticated_https_proxy() {
    let proxy = listener().await;
    let url = proxy_url(&proxy, "localhost");
    let origin = listener().await;
    let origin_addr = origin.local_addr().unwrap();
    let forward = async {
        let mut tunnel = accept_connect(proxy).await;
        let mut target = TcpStream::connect(origin_addr).await.unwrap();
        tunnel.write_all(ESTABLISHED).await.unwrap();
        // The peers drop their sockets once both ends have observed the frames.
        let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut target).await;
    };
    let serve = async {
        let socket = origin.accept().await.unwrap().0;
        let tls = tls_server(ORIGIN_CERT).accept(socket).await.unwrap();
        assert_eq!(tls.get_ref().1.server_name(), Some("origin.test"));
        let mut ws = tokio_tungstenite_proxy::accept_hdr_async(tls, CheckOriginRequest)
            .await
            .unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("request"));
        ws.send(Message::text("response")).await.unwrap();
    };
    let client = async {
        let mut ws = open(&url, true).await.unwrap();
        ws.send(Message::text("request")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("response"));
    };
    timeout(DEADLINE, async { tokio::join!(forward, serve, client) })
        .await
        .unwrap();
}

#[tokio::test]
async fn https_proxy_rejection_preserves_status_and_redacts_credentials() {
    let proxy = listener().await;
    let url = proxy_url(&proxy, "localhost");
    let reject = async {
        let mut tls = accept_connect(proxy).await;
        let response = concat!(
            "HTTP/1.1 407 Proxy Authentication Required\r\n",
            "Proxy-Authenticate: Basic realm=\"loopback\"\r\n",
            "Content-Length: 0\r\n\r\n",
        );
        tls.write_all(response.as_bytes()).await.unwrap();
    };
    let (_, error) = timeout(DEADLINE, async {
        tokio::join!(reject, connection_error(&url, true))
    })
    .await
    .unwrap();
    assert!(error.contains("407"), "{error}");
}

#[tokio::test]
async fn https_proxy_certificate_must_be_trusted_and_match_the_proxy_host() {
    for (host, trust_ca, reason) in [
        ("localhost", false, "UnknownIssuer"),
        ("127.0.0.1", true, "certificate not valid for name"),
    ] {
        let proxy = listener().await;
        let url = proxy_url(&proxy, host);
        let handshake = async {
            let (socket, _) = proxy.accept().await.unwrap();
            // A real TLS ClientHello must precede any CONNECT or credentials.
            let hello =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), socket)
                    .await
                    .unwrap();
            let result = hello
                .into_stream(tls_server(PROXY_CERT).config().clone())
                .await;
            assert!(
                result.is_err(),
                "client accepted the invalid proxy certificate"
            );
        };
        let (_, error) = timeout(DEADLINE, async {
            tokio::join!(handshake, connection_error(&url, trust_ca))
        })
        .await
        .unwrap();
        assert!(error.contains(reason), "{error}");
        assert!(
            matches!(proxy.into_std().unwrap().accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "client retried the failed proxy TLS connection"
        );
    }
}

#[tokio::test]
async fn wss_rejects_a_proxy_certificate_presented_as_the_origin() {
    let proxy = listener().await;
    let url = proxy_url(&proxy, "localhost");
    let impersonate = async {
        let mut tunnel = accept_connect(proxy).await;
        tunnel.write_all(ESTABLISHED).await.unwrap();
        assert!(tls_server(PROXY_CERT).accept(tunnel).await.is_err());
    };
    let (_, error) = timeout(DEADLINE, async {
        tokio::join!(impersonate, connection_error(&url, true))
    })
    .await
    .unwrap();
    assert!(
        error.contains("certificate not valid for name") && error.contains("origin.test"),
        "{error}"
    );
}

#[tokio::test]
async fn invalid_proxy_urls_redact_userinfo_from_the_entire_error_chain() {
    for invalid in [
        format!("http://{USERINFO}@invalid host/"),
        format!("https://{USERINFO}@invalid host/"),
        // The inner CONNECT parser rejects truncated percent-encoding in the password.
        format!("https://{USERINFO}%@127.0.0.1:0"),
    ] {
        let error = timeout(DEADLINE, connection_error(&invalid, true))
            .await
            .unwrap();
        assert!(error.to_ascii_lowercase().contains("invalid"), "{error}");
    }
}
