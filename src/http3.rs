//! A small HTTP/3 client for JSON requests.
//!
//! From an address it distrusts, YouTube answers LOGIN_REQUIRED to every song
//! requested over TCP, whichever the TLS library, and serves the same request
//! over QUIC, the transport of its own apps. `cargo run --example youtube --
//! --network` compares both on the current network.

use anyhow::{Context, Result, ensure};
use bytes::{BufMut, Bytes};
use h3::client::SendRequest;
use h3_quinn::OpenStreams;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::udp::{RecvMeta, Transmit};
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::{Method, StatusCode};
use std::future::poll_fn;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as Task, Poll, ready};
use std::time::Duration;
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::time::timeout;

/// Some networks drop UDP without a word.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

pub struct Http3 {
    config: quinn::ClientConfig,
}

impl Http3 {
    pub fn new() -> Result<Self> {
        Self::with_tls(crate::http::tls()?)
    }

    fn with_tls(mut tls: rustls::ClientConfig) -> Result<Self> {
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic = QuicClientConfig::try_from(tls)?;
        Ok(Self {
            config: quinn::ClientConfig::new(Arc::new(quic)),
        })
    }

    pub async fn connect(&self, host: &str) -> Result<Connection> {
        let connect = async {
            let addresses = tokio::net::lookup_host((host, 443))
                .await?
                .collect::<Vec<_>>();
            // Networks announce IPv6 that leads nowhere. Take whichever
            // family answers first.
            let attempts = [SocketAddr::is_ipv4, SocketAddr::is_ipv6]
                .iter()
                .filter_map(|family| addresses.iter().find(|address| family(address)))
                .map(|address| Box::pin(self.dial(*address, host)))
                .collect::<Vec<_>>();
            ensure!(!attempts.is_empty(), "no address for {host}");
            let (connection, _) = futures::future::select_ok(attempts).await?;
            Ok(connection)
        };
        timeout(CONNECT_TIMEOUT, connect)
            .await
            .context("HTTP/3 connection timed out")?
    }

    async fn dial(&self, address: SocketAddr, host: &str) -> Result<Connection> {
        let local: IpAddr = match address {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let socket = Arc::new(Socket(UdpSocket::bind((local, 0)).await?));
        let runtime = Arc::new(quinn::TokioRuntime);
        let endpoint =
            quinn::Endpoint::new_with_abstract_socket(Default::default(), None, socket, runtime)?;
        let link = endpoint
            .connect_with(self.config.clone(), address, host)?
            .await?;
        let (mut driver, requests) = h3::client::new(h3_quinn::Connection::new(link)).await?;
        // Ends, and closes the connection, when `requests` is dropped.
        tokio::spawn(async move { poll_fn(|cx| driver.poll_close(cx)).await });
        Ok(Connection { requests })
    }
}

/// Takes packets one by one. On a phone, the socket of quinn lets the system
/// join up to 64 of them, and reads 32 times that at once. It reserves 3 MB for
/// it, whatever arrives, and an answer has some hundred packets.
#[derive(Debug)]
struct Socket(UdpSocket);

impl quinn::AsyncUdpSocket for Socket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        Box::pin(Room(self))
    }

    fn try_send(&self, packet: &Transmit<'_>) -> io::Result<()> {
        let sent = self.0.try_send_to(packet.contents, packet.destination);
        sent.map(drop)
    }

    fn poll_recv(
        &self,
        cx: &mut Task<'_>,
        rooms: &mut [IoSliceMut<'_>],
        packets: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut room = ReadBuf::new(&mut rooms[0]);
        let addr = ready!(self.0.poll_recv_from(cx, &mut room))?;
        let len = room.filled().len();
        packets[0] = RecvMeta {
            addr,
            len,
            stride: len,
            ecn: None,
            dst_ip: None,
        };
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// Waits until the socket takes another packet.
#[derive(Debug)]
struct Room(Arc<Socket>);

impl quinn::UdpPoller for Room {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Task<'_>) -> Poll<io::Result<()>> {
        self.0.0.poll_send_ready(cx)
    }
}

/// Meant for a few related requests. It does not survive a network change.
pub struct Connection {
    requests: SendRequest<OpenStreams, Bytes>,
}

impl Connection {
    pub async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, &str)],
        body: Vec<u8>,
    ) -> Result<Reply> {
        let exchange = async {
            let mut request = http::Request::builder()
                .method(Method::POST)
                .uri(url)
                .header(CONTENT_TYPE, "application/json");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let mut stream = self
                .requests
                .clone()
                .send_request(request.body(())?)
                .await?;
            stream.send_data(body.into()).await?;
            stream.finish().await?;
            let (head, ()) = stream.recv_response().await?.into_parts();
            let mut body = Vec::new();
            while let Some(data) = stream.recv_data().await? {
                body.put(data);
            }
            Ok(Reply {
                status: head.status,
                headers: head.headers,
                body: body.into(),
            })
        };
        timeout(REQUEST_TIMEOUT, exchange)
            .await
            .context("HTTP/3 request timed out")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::PrivateKeyDer;

    /// Answers each request with its path, one header and its body.
    fn echo_server() -> (SocketAddr, Http3, tokio::task::JoinHandle<()>) {
        let provider = Arc::new(crate::http::provider());
        let identity = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let certificate = identity.cert.der().clone();
        let key = PrivateKeyDer::try_from(identity.signing_key.serialize_der()).unwrap();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let config = quinn::ServerConfig::with_crypto(Arc::new(tls));
        let endpoint = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let address = endpoint.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let link = endpoint.accept().await.unwrap().await.unwrap();
            let link = h3_quinn::Connection::new(link);
            let mut link = h3::server::Connection::<_, Bytes>::new(link).await.unwrap();
            while let Ok(Some(request)) = link.accept().await {
                tokio::spawn(async move {
                    let (request, mut stream) = request.resolve_request().await.unwrap();
                    let mut body = request.uri().path().as_bytes().to_vec();
                    body.extend(request.headers()["x-test"].as_bytes());
                    while let Some(data) = stream.recv_data().await.unwrap() {
                        body.put(data);
                    }
                    let head = http::Response::builder()
                        .status(429)
                        .header("retry-after", "7");
                    stream.send_response(head.body(()).unwrap()).await.unwrap();
                    stream.send_data(body.into()).await.unwrap();
                    stream.finish().await.unwrap();
                });
            }
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (address, Http3::with_tls(tls).unwrap(), server)
    }

    #[tokio::test]
    async fn requests_share_a_connection_that_closes_after_them() {
        let (address, http3, server) = echo_server();
        let connection = http3.dial(address, "localhost").await.unwrap();
        let bodies = [vec![b'a'; 3], vec![b'b'; 300_000]];
        let replies = futures::future::join_all(bodies.iter().map(|body| {
            connection.post(
                "https://localhost/path?query",
                &[("x-test", "!")],
                body.clone(),
            )
        }))
        .await;
        for (reply, body) in replies.into_iter().zip(&bodies) {
            let reply = reply.unwrap();
            assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(reply.headers["retry-after"], "7");
            assert!(reply.body == [b"/path!", body.as_slice()].concat());
        }
        // The phone must not keep a connection per song.
        drop(connection);
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_stranger_cannot_pose_as_the_server() {
        let (address, _, _server) = echo_server();
        let result = Http3::new().unwrap().dial(address, "localhost").await;
        assert!(result.is_err());
    }
}
