//! Application-scoped WireGuard tunnel, entirely in user space.
//!
//! For addresses that YouTube refuses with "LOGIN_REQUIRED: confirm you're not
//! a bot" whatever the client looks like. The cure is another address.
//!
//! ```text
//! reqwest ─CONNECT→ 127.0.0.1 ─→ smoltcp (TCP/IP) ─→ boringtun (WireGuard) ─UDP→ peer
//! ```
//!
//! Only requests made with [`Tunnel::client`] take this path. There is no TUN
//! device, root, `VpnService` or route change, so the rest of the phone keeps
//! its normal connection. TLS stays end to end between reqwest and the site:
//! neither the loopback hop nor the tunnel provider can read the traffic.

use crate::answer::{Answer, At};
use crate::http::Names;
use crate::models::Text;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::{Socket, dns, tcp};
use smoltcp::wire::{DnsQueryType, HardwareAddress, IpAddress, IpCidr};
use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;
use tokio::time::timeout;

/// WireGuard adds up to 80 bytes. 1280 is the IPv6 minimum and fits every path.
const MTU: usize = 1280;
/// Larger than the bandwidth-delay product of a mobile link, so one
/// connection can fill it.
const RECEIVE_WINDOW: usize = 512 * 1024;
const SEND_WINDOW: usize = 64 * 1024;
/// When an answer takes this long, assume the network changed underneath.
const REDIAL_AFTER: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 4000 });
/// Pace of attempts to open a socket while there is no network.
const RECONNECT_AFTER: Duration = Duration::from_millis(500);
const DNS_TIMEOUT: Duration = Duration::from_secs(6);
const DNS_TTL: Duration = Duration::from_secs(300);

/// Everything needed to reach one WireGuard peer.
#[derive(PartialEq, Serialize, Deserialize)]
pub struct Profile {
    private_key: String,
    peer_key: String,
    addresses: Vec<IpAddr>,
    /// Tried in order. Some networks only let a few UDP ports through.
    endpoints: Vec<SocketAddr>,
    /// Bytes 1..4 of each message. Zero in standard WireGuard.
    #[serde(default)]
    reserved: [u8; 3],
    /// Identify the registration, so that it can be deleted.
    #[serde(default)]
    device: String,
    #[serde(default)]
    token: String,
}

/// Never let the private key or the token reach a log.
impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Profile")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

fn decode_key(text: &str) -> Result<[u8; 32]> {
    BASE64
        .decode(text)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .context("invalid WireGuard key")
}

/// 32 bytes from the operating system.
fn random_secret() -> [u8; 32] {
    let mut secret = [0; 32];
    let filled = SystemRandom::new().fill(&mut secret);
    filled.expect("the system has random numbers");
    secret
}

// ---- Virtual network interface --------------------------------------------

/// Packets one behind another, each written once and right where it is read.
/// The next burst reuses the memory.
#[derive(Default)]
struct Burst {
    /// As long as the largest burst so far.
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Burst {
    fn end(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    /// For another packet, which takes at most `len` bytes.
    fn room(&mut self, len: usize) -> &mut [u8] {
        let start = self.end();
        if self.bytes.len() < start + len {
            self.bytes.resize(start + len, 0);
        }
        &mut self.bytes[start..start + len]
    }

    /// The packet took this much of its room.
    fn keep(&mut self, len: usize) {
        self.ends.push(self.end() + len);
    }

    fn get(&self, index: usize) -> Option<&[u8]> {
        let end = *self.ends.get(index)?;
        let start = index.checked_sub(1).map_or(0, |before| self.ends[before]);
        Some(&self.bytes[start..end])
    }

    fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.ends.len()).filter_map(|index| self.get(index))
    }
}

/// What the driver of the link brings to the stack, and gets from it.
#[derive(Default)]
struct Packets {
    rx: Burst,
    /// How many of them the stack has seen.
    seen: usize,
    tx: Burst,
}

struct Rx<'a>(&'a [u8]);
struct Tx<'a>(&'a mut Burst);

impl phy::RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let result = f(self.0.room(len));
        self.0.keep(len);
        result
    }
}

impl phy::Device for Packets {
    type RxToken<'a> = Rx<'a>;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        let packet = self.rx.get(self.seen)?;
        self.seen += 1;
        Some((Rx(packet), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Tx<'_>> {
        // Leave a burst for the next pass instead of queueing without bound.
        (self.tx.ends.len() < 256).then_some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = MTU;
        capabilities
    }
}

struct Stack {
    iface: Interface,
    sockets: SocketSet<'static>,
    dns: SocketHandle,
    names: HashMap<Text, (IpAddress, Instant)>,
    /// DNS queries without an answer.
    queries: usize,
    /// Aborted sockets still owe the server a RST before removal.
    closing: Vec<SocketHandle>,
    next_port: u16,
}

impl Stack {
    /// Take the packets that arrived and leave those that go out. Returns how
    /// long the stack may sleep.
    fn poll(&mut self, packets: &mut Packets) -> Option<Duration> {
        let now = smoltcp::time::Instant::now();
        packets.tx.ends.clear();
        self.iface.poll(now, packets, &mut self.sockets);
        packets.rx.ends.clear();
        packets.seen = 0;
        for handle in self.closing.drain(..) {
            self.sockets.remove(handle);
        }
        let delay = self.iface.poll_delay(now, &self.sockets);
        delay.map(Into::into)
    }

    fn idle(&self) -> bool {
        // The DNS socket is always present.
        self.sockets.iter().count() <= 1
    }

    /// Some server has to react to what it was sent. Silence is normal on a
    /// connection that is only kept for later.
    fn expects_answer(&self) -> bool {
        self.queries > 0
            || self.sockets.iter().any(|(_, socket)| match socket {
                Socket::Tcp(socket) => {
                    socket.state() == tcp::State::SynSent || socket.send_queue() > 0
                }
                _ => false,
            })
    }

    /// Let the clients reconnect at once instead of waiting for a timeout.
    fn abort_connections(&mut self) {
        for (_, socket) in self.sockets.iter_mut() {
            if let Socket::Tcp(socket) = socket {
                socket.abort();
            }
        }
    }
}

/// Frees the query even if nobody waits for its answer anymore.
struct Query<'a> {
    net: &'a Net,
    pending: Option<dns::QueryHandle>,
}

impl Drop for Query<'_> {
    fn drop(&mut self) {
        let mut stack = self.net.stack.lock().unwrap();
        stack.queries -= 1;
        if let Some(query) = self.pending {
            let handle = stack.dns;
            let socket = stack.sockets.get_mut::<dns::Socket>(handle);
            socket.cancel_query(query);
        }
    }
}

struct Net {
    stack: Mutex<Stack>,
    /// Signals the driver that a socket has data to send or room to receive.
    wake: Notify,
}

impl Net {
    fn new(addresses: &[IpAddr]) -> Self {
        let seed = random_secret();
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = u64::from_le_bytes(seed[..8].try_into().unwrap());
        let now = smoltcp::time::Instant::now();
        // It only asks what kind of packets there are.
        let mut iface = Interface::new(config, &mut Packets::default(), now);
        iface.update_ip_addrs(|list| {
            for address in addresses {
                let bits = if address.is_ipv4() { 32 } else { 128 };
                let _ = list.push(IpCidr::new((*address).into(), bits));
            }
        });
        // Point-to-point link: the gateway is never resolved nor contacted.
        let routes = iface.routes_mut();
        let _ = routes.add_default_ipv4_route(Ipv4Addr::new(172, 16, 0, 1));
        let _ = routes.add_default_ipv6_route(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1));
        let mut sockets = SocketSet::new(Vec::new());
        let resolvers = [IpAddress::v4(1, 1, 1, 1), IpAddress::v4(1, 0, 0, 1)];
        let dns = sockets.add(dns::Socket::new(&resolvers, Vec::new()));
        Self {
            stack: Mutex::new(Stack {
                iface,
                sockets,
                dns,
                names: HashMap::new(),
                queries: 0,
                closing: Vec::new(),
                next_port: 49152 + u16::from(seed[8]),
            }),
            wake: Notify::new(),
        }
    }

    /// Resolve inside the tunnel. The answer depends on where the question
    /// leaves from, and the local network does not learn the host names.
    async fn resolve(&self, host: &str) -> Result<IpAddress> {
        if let Ok(address) = host.parse::<IpAddr>() {
            return Ok(address.into());
        }
        if let Some((address, since)) = self.stack.lock().unwrap().names.get(host)
            && since.elapsed() < DNS_TTL
        {
            return Ok(*address);
        }
        // IPv4 exits are shared by many devices, and YouTube refuses them
        // like the network this tunnel works around. Use one only for hosts
        // without IPv6.
        let address = match self.query(host, DnsQueryType::Aaaa).await? {
            Some(address) => address,
            None => self
                .query(host, DnsQueryType::A)
                .await?
                .with_context(|| format!("no address for {host}"))?,
        };
        let known = (address, Instant::now());
        let names = &mut self.stack.lock().unwrap().names;
        match names.get_mut(host) {
            Some(expired) => *expired = known,
            None => {
                names.insert(host.into(), known);
            }
        }
        Ok(address)
    }

    /// `None` means that the host has no record of this kind.
    async fn query(&self, host: &str, kind: DnsQueryType) -> Result<Option<IpAddress>> {
        let mut query = {
            let mut stack = self.stack.lock().unwrap();
            let Stack {
                iface,
                sockets,
                dns,
                queries,
                ..
            } = &mut *stack;
            let query = sockets
                .get_mut::<dns::Socket>(*dns)
                .start_query(iface.context(), host, kind)
                .map_err(|e| anyhow!("resolve {host}: {e}"))?;
            *queries += 1;
            Query {
                net: self,
                pending: Some(query),
            }
        };
        self.wake.notify_one();
        let answer = poll_fn(|cx| {
            let Some(pending) = query.pending else {
                return Poll::Ready(None);
            };
            let mut stack = self.stack.lock().unwrap();
            let handle = stack.dns;
            let socket = stack.sockets.get_mut::<dns::Socket>(handle);
            let address = match socket.get_query_result(pending) {
                Err(dns::GetQueryResultError::Pending) => {
                    socket.register_query_waker(pending, cx.waker());
                    return Poll::Pending;
                }
                Err(dns::GetQueryResultError::Failed) => None,
                Ok(addresses) => addresses.first().copied(),
            };
            query.pending = None;
            Poll::Ready(address)
        });
        timeout(DNS_TIMEOUT, answer)
            .await
            .with_context(|| format!("resolve {host}: timed out"))
    }

    async fn connect(self: &Arc<Self>, address: IpAddress, port: u16) -> Result<Stream> {
        let stream = {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; RECEIVE_WINDOW]),
                tcp::SocketBuffer::new(vec![0; SEND_WINDOW]),
            );
            socket.set_nagle_enabled(false);
            // Release connections whose server vanished during a redial.
            socket.set_timeout(Some(smoltcp::time::Duration::from_secs(20)));
            socket.set_keep_alive(Some(smoltcp::time::Duration::from_secs(15)));
            let mut stack = self.stack.lock().unwrap();
            stack.next_port = stack.next_port.checked_add(1).unwrap_or(49152);
            let Stack {
                iface,
                sockets,
                next_port,
                ..
            } = &mut *stack;
            socket
                .connect(iface.context(), (address, port), *next_port)
                .map_err(|e| anyhow!("connect: {e}"))?;
            Stream {
                net: Arc::clone(self),
                handle: sockets.add(socket),
            }
        };
        self.wake.notify_one();
        poll_fn(|cx| {
            let mut stack = self.stack.lock().unwrap();
            let socket = stack.sockets.get_mut::<tcp::Socket>(stream.handle);
            match socket.state() {
                tcp::State::SynSent | tcp::State::SynReceived => {
                    socket.register_send_waker(cx.waker());
                    Poll::Pending
                }
                tcp::State::Closed => Poll::Ready(Err(anyhow!("connection refused"))),
                _ => Poll::Ready(Ok(())),
            }
        })
        .await?;
        Ok(stream)
    }
}

/// A TCP connection inside the tunnel.
struct Stream {
    net: Arc<Net>,
    handle: SocketHandle,
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        {
            let mut stack = self.net.stack.lock().unwrap();
            let socket = stack.sockets.get_mut::<tcp::Socket>(self.handle);
            if !socket.can_recv() {
                if !socket.may_recv() {
                    return Poll::Ready(Ok(())); // The server finished.
                }
                socket.register_recv_waker(cx.waker());
                return Poll::Pending;
            }
            let n = socket.recv_slice(buf.initialize_unfilled()).unwrap_or(0);
            buf.advance(n);
        }
        // Reading reopens the receive window, which the driver must announce.
        self.net.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = {
            let mut stack = self.net.stack.lock().unwrap();
            let socket = stack.sockets.get_mut::<tcp::Socket>(self.handle);
            if !socket.may_send() {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            if !socket.can_send() {
                socket.register_send_waker(cx.waker());
                return Poll::Pending;
            }
            socket.send_slice(data).unwrap_or(0)
        };
        self.net.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.net
            .stack
            .lock()
            .unwrap()
            .sockets
            .get_mut::<tcp::Socket>(self.handle)
            .close();
        self.net.wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut stack = self.net.stack.lock().unwrap();
        stack.sockets.get_mut::<tcp::Socket>(self.handle).abort();
        stack.closing.push(self.handle);
        drop(stack);
        self.net.wake.notify_one();
    }
}

// ---- WireGuard link --------------------------------------------------------

struct Link {
    wg: Tunn,
    /// `None` when the network under it went away.
    udp: Option<UdpSocket>,
    profile: Arc<Profile>,
    /// Which of its endpoints, counted on after the last one.
    current: usize,
    out: Vec<u8>,
    /// Since when the peer owes an answer.
    waiting: Option<Instant>,
}

async fn open_socket(endpoint: SocketAddr) -> io::Result<UdpSocket> {
    let local: IpAddr = if endpoint.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let udp = UdpSocket::bind((local, 0)).await?;
    udp.connect(endpoint).await?;
    Ok(udp)
}

async fn receive(udp: &Option<UdpSocket>, buf: &mut [u8]) -> io::Result<usize> {
    match udp {
        Some(udp) => udp.recv(buf).await,
        None => std::future::pending().await,
    }
}

impl Link {
    /// Complete a handshake before reporting the tunnel as usable.
    async fn dial(profile: Arc<Profile>) -> Result<Self> {
        let wg = Tunn::new(
            StaticSecret::from(decode_key(&profile.private_key)?),
            PublicKey::from(decode_key(&profile.peer_key)?),
            None,
            None,
            0,
            None,
        );
        let first = *profile.endpoints.first().context("no WireGuard endpoint")?;
        let mut link = Self {
            wg,
            udp: Some(open_socket(first).await?),
            profile,
            current: 0,
            out: vec![0; 65536],
            waiting: None,
        };
        let mut buf = vec![0; 2048];
        for attempt in 0..link.profile.endpoints.len().max(3) {
            if attempt > 0 {
                link.redial().await;
            } else {
                link.handshake().await;
            }
            let answer = async {
                while link.wg.time_since_last_handshake().is_none() {
                    let Ok(n) = receive(&link.udp, &mut buf).await else {
                        // An ICMP refusal. Keep the pace of a silent endpoint.
                        return std::future::pending().await;
                    };
                    // Nobody has asked for a packet yet.
                    link.receive(&mut buf[..n], &mut Burst::default()).await;
                }
            };
            if timeout(Duration::from_millis(1500), answer).await.is_ok() {
                return Ok(link);
            }
            log::debug!("WireGuard endpoint {} did not answer", link.endpoint());
        }
        bail!("no WireGuard endpoint answered")
    }

    fn endpoint(&self) -> SocketAddr {
        let endpoints = &self.profile.endpoints;
        endpoints[self.current % endpoints.len()]
    }

    async fn transmit(udp: &Option<UdpSocket>, reserved: [u8; 3], packet: &mut [u8]) {
        packet[1..4].copy_from_slice(&reserved);
        if let Some(udp) = udp {
            // Losing a datagram is normal. TCP inside the tunnel retransmits.
            let _ = udp.send(packet).await;
        }
    }

    async fn handshake(&mut self) {
        if let TunnResult::WriteToNetwork(packet) =
            self.wg.format_handshake_initiation(&mut self.out, true)
        {
            Self::transmit(&self.udp, self.profile.reserved, packet).await;
        }
    }

    /// A socket opened on Wi-Fi does not survive a switch to mobile data.
    async fn redial(&mut self) {
        self.current += 1;
        self.udp = match open_socket(self.endpoint()).await {
            Ok(udp) => Some(udp),
            Err(e) => {
                log::debug!("WireGuard redial: {e}");
                None
            }
        };
        self.waiting = None;
        self.handshake().await;
    }

    async fn send(&mut self, packet: &[u8]) {
        if let TunnResult::WriteToNetwork(data) = self.wg.encapsulate(packet, &mut self.out) {
            Self::transmit(&self.udp, self.profile.reserved, data).await;
        }
    }

    async fn tick(&mut self) {
        if let TunnResult::WriteToNetwork(packet) = self.wg.update_timers(&mut self.out) {
            Self::transmit(&self.udp, self.profile.reserved, packet).await;
        }
    }

    /// Decrypt one datagram to where the stack reads the IP packet it carries,
    /// if any.
    async fn receive(&mut self, datagram: &mut [u8], arrived: &mut Burst) {
        if datagram.len() < 4 {
            return;
        }
        datagram[1..4].fill(0);
        // Every answer is shorter than the message that it is for.
        let room = arrived.room(datagram.len());
        match self.wg.decapsulate(None, datagram, room) {
            TunnResult::WriteToTunnelV4(packet, _) | TunnResult::WriteToTunnelV6(packet, _) => {
                self.waiting = None;
                let len = packet.len();
                arrived.keep(len);
            }
            TunnResult::WriteToNetwork(packet) => {
                self.waiting = None;
                Self::transmit(&self.udp, self.profile.reserved, packet).await;
                // Packets queued while the handshake was in progress.
                while let TunnResult::WriteToNetwork(packet) =
                    self.wg.decapsulate(None, &[], &mut self.out)
                {
                    Self::transmit(&self.udp, self.profile.reserved, packet).await;
                }
            }
            TunnResult::Done => self.waiting = None,
            TunnResult::Err(e) => log::debug!("WireGuard: {e:?}"),
        }
    }

    /// Move packets between the virtual interface and the peer.
    async fn drive(mut self, net: Arc<Net>) {
        let mut buf = vec![0; 65536];
        let mut packets = Packets::default();
        let mut dialed = Instant::now();
        loop {
            let (delay, idle, expects_answer) = {
                let mut stack = net.stack.lock().unwrap();
                let delay = stack.poll(&mut packets);
                (delay, stack.idle(), stack.expects_answer())
            };
            let silent = self.waiting.is_some_and(|t| t.elapsed() > REDIAL_AFTER);
            if silent {
                log::info!("WireGuard peer is silent, dialing again");
                // The provider treats the new socket as another client and
                // does not know the connections of the old one.
                net.stack.lock().unwrap().abort_connections();
            }
            let offline = self.udp.is_none() && dialed.elapsed() > RECONNECT_AFTER;
            if silent || (offline && expects_answer) {
                dialed = Instant::now();
                self.redial().await;
            }
            for packet in packets.tx.iter() {
                self.send(packet).await;
            }
            if !expects_answer {
                self.waiting = None;
            } else if !packets.tx.ends.is_empty() {
                self.waiting.get_or_insert_with(Instant::now);
            }
            // Do not wake the phone's CPU while nothing is open.
            let tick = match (idle, expects_answer) {
                (true, _) => Duration::from_secs(3600),
                (false, true) => Duration::from_millis(250),
                (false, false) => Duration::from_secs(1),
            };
            tokio::select! {
                received = receive(&self.udp, &mut buf) => match received {
                    Ok(mut n) => {
                        // Drain a burst before polling TCP once for all of it.
                        for _ in 0..64 {
                            self.receive(&mut buf[..n], &mut packets.rx).await;
                            match self.udp.as_ref().map(|udp| udp.try_recv(&mut buf)) {
                                Some(Ok(next)) => n = next,
                                _ => break,
                            }
                        }
                    }
                    Err(e) => {
                        log::info!("WireGuard lost its network: {e}");
                        self.udp = None;
                        self.waiting = None;
                        net.stack.lock().unwrap().abort_connections();
                    }
                },
                () = net.wake.notified() => {}
                () = tokio::time::sleep(delay.unwrap_or(tick).min(tick)) => {}
            }
            self.tick().await;
        }
    }
}

// ---- Loopback proxy --------------------------------------------------------

/// The client says nothing else before it has an answer.
async fn read_request(local: &mut TcpStream) -> Result<String> {
    let mut request = Vec::with_capacity(512);
    while !request.ends_with(b"\r\n\r\n") {
        ensure!(request.len() < 8192, "oversized request");
        ensure!(local.read_buf(&mut request).await? > 0, "half a request");
    }
    Ok(String::from_utf8(request)?)
}

/// Host and port of an authenticated `CONNECT host:port` request.
fn parse_connect<'a>(request: &'a str, authorization: &str) -> Result<(&'a str, u16)> {
    let mut lines = request.split("\r\n");
    let target = lines
        .next()
        .and_then(|line| line.strip_prefix("CONNECT "))
        .and_then(|rest| rest.split(' ').next())
        .context("not a CONNECT request")?;
    // Other apps on the phone can reach the loopback port.
    let allowed = lines
        .filter_map(|line| line.split_once(": "))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization") && value == authorization
        });
    ensure!(allowed, "unauthenticated client");
    let (host, port) = target.rsplit_once(':').context("missing port")?;
    Ok((host.trim_matches(['[', ']']), port.parse()?))
}

async fn relay(mut local: TcpStream, net: Arc<Net>, authorization: &str) -> Result<()> {
    let request = timeout(Duration::from_secs(5), read_request(&mut local)).await??;
    let (host, port) = match parse_connect(&request, authorization) {
        Ok(target) => target,
        Err(e) => {
            local.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await?;
            return Err(e);
        }
    };
    let connected = async {
        let address = net.resolve(host).await?;
        timeout(Duration::from_secs(10), net.connect(address, port))
            .await
            .context("connection timed out")?
    };
    let mut remote = match connected.await {
        Ok(remote) => remote,
        Err(e) => {
            local.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await?;
            return Err(e.context(format!("connect to {host}")));
        }
    };
    local.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
    local.set_nodelay(true)?;
    tokio::io::copy_bidirectional_with_sizes(&mut local, &mut remote, 16 * 1024, 64 * 1024).await?;
    Ok(())
}

/// A running tunnel. Dropping it closes every connection it carries.
pub struct Tunnel {
    proxy: SocketAddr,
    password: String,
    tasks: [tokio::task::AbortHandle; 2],
}

impl Tunnel {
    pub async fn open(profile: &Arc<Profile>) -> Result<Self> {
        let link = Link::dial(Arc::clone(profile)).await?;
        log::info!("WireGuard tunnel up through {}", link.endpoint());
        let net = Arc::new(Net::new(&profile.addresses));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let proxy = listener.local_addr()?;
        let password = BASE64.encode(random_secret());
        let authorization: Arc<str> =
            format!("Basic {}", BASE64.encode(format!("esound:{password}"))).into();
        let driver = tokio::spawn(link.drive(Arc::clone(&net)));
        let server = tokio::spawn(async move {
            // Dropping the set with this task also closes its connections.
            let mut relays = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((local, _)) => {
                            let net = Arc::clone(&net);
                            let authorization = Arc::clone(&authorization);
                            relays.spawn(async move {
                                if let Err(e) = relay(local, net, &authorization).await {
                                    log::debug!("tunnel connection: {e:#}");
                                }
                            });
                        }
                        Err(e) => {
                            log::debug!("tunnel accept: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                    Some(_) = relays.join_next() => {}
                }
            }
        });
        Ok(Self {
            proxy,
            password,
            tasks: [driver.abort_handle(), server.abort_handle()],
        })
    }

    /// A client whose HTTPS requests all leave through this tunnel.
    pub fn client(&self, builder: reqwest::ClientBuilder) -> reqwest::Result<reqwest::Client> {
        let proxy = reqwest::Proxy::https(format!("http://{}", self.proxy))?
            .basic_auth("esound", &self.password);
        builder
            .proxy(proxy)
            // The tunnel sleeps when nothing is open.
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
impl Tunnel {
    /// For a test that only needs to know who asks.
    pub(crate) fn to_nowhere() -> Self {
        let task = || tokio::spawn(async {}).abort_handle();
        Self {
            proxy: (Ipv4Addr::LOCALHOST, 0).into(),
            password: String::new(),
            tasks: [task(), task()],
        }
    }
}

// ---- Cloudflare WARP -------------------------------------------------------

pub const WARP_TERMS: &str = "https://www.cloudflare.com/application/terms/";
const WARP_API: &str = "https://api.cloudflareclient.com/v0a5641/reg";

/// Create a device on Cloudflare's free WARP network, without an account. The request
/// records acceptance of [`WARP_TERMS`], so ask the user before calling this.
pub async fn register_warp(http: &reqwest::Client) -> Result<Profile> {
    let secret = StaticSecret::from(random_secret());
    let public = BASE64.encode(PublicKey::from(&secret).as_bytes());
    let device = [
        ("key", &*public),
        ("key_type", "curve25519"),
        ("tunnel_type", "wireguard"),
        ("install_id", ""),
        ("fcm_token", ""),
        ("serial_number", ""),
        ("model", std::env::consts::OS),
        ("locale", "en_US"),
        ("tos", &rfc3339(std::time::SystemTime::now())),
    ];
    let response = http
        .post(WARP_API)
        .timeout(Duration::from_secs(15))
        // They only need to know that it is some WireGuard device.
        .header(reqwest::header::USER_AGENT, "wireguard")
        .json(&Names(&device))
        .send()
        .await
        .context("register WARP device")?
        .error_for_status()
        .context("WARP registration refused")?;
    let answer = Answer::read(response.bytes().await?).context("decode WARP registration")?;
    parse_warp(&answer, BASE64.encode(secret.to_bytes()))
}

/// Remove the device that [`register_warp`] created.
pub async fn unregister_warp(http: &reqwest::Client, profile: &Profile) -> Result<()> {
    ensure!(!profile.device.is_empty(), "unknown WARP device");
    http.delete(format!("{WARP_API}/{}", profile.device))
        .header(reqwest::header::USER_AGENT, "wireguard")
        .timeout(Duration::from_secs(15))
        .bearer_auth(&profile.token)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    Ok(())
}

fn parse_warp(answer: &Answer, private_key: String) -> Result<Profile> {
    let answer = answer.root();
    let text = |path| answer.at(path).and_then(At::text);
    let host: IpAddr = text("config/peers/0/endpoint/v4")
        .and_then(|v| v.rsplit_once(':').map_or(v, |(ip, _)| ip).parse().ok())
        .context("WARP reply without endpoint")?;
    let ports = answer.list("config/peers/0/endpoint/ports").iter();
    let ports = ports.filter_map(|port| port.number()?.try_into().ok());
    let mut endpoints: Vec<_> = ports.map(|port| (host, port).into()).collect();
    if endpoints.is_empty() {
        endpoints.extend([2408, 500, 1701, 4500].map(|port| SocketAddr::from((host, port))));
    }
    let addresses = [
        "config/interface/addresses/v4",
        "config/interface/addresses/v6",
    ];
    let addresses = addresses.iter().filter_map(|path| {
        let address = text(path)?.split('/').next()?;
        address.parse().ok()
    });
    let addresses: Vec<IpAddr> = addresses.collect();
    ensure!(!addresses.is_empty(), "WARP reply without addresses");
    let peer_key = text("config/peers/0/public_key").context("WARP reply without key")?;
    let reserved = text("config/client_id").and_then(|id| BASE64.decode(id).ok()?.try_into().ok());
    Ok(Profile {
        private_key,
        peer_key: peer_key.into(),
        addresses,
        endpoints,
        reserved: reserved.unwrap_or_default(),
        device: text("id").unwrap_or_default().into(),
        token: text("token").unwrap_or_default().into(),
    })
}

/// Seconds-resolution UTC timestamp, avoiding a date crate for one field.
fn rfc3339(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days, for dates after 1970.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_warp_registration() {
        let reply = serde_json::json!({
            "id": "device-id",
            "token": "secret-token",
            "config": {
                "client_id": "AQID",
                "peers": [{
                    "public_key": "peer",
                    "endpoint": {"v4": "162.159.192.7:0", "ports": [2408, 500]}
                }],
                "interface": {"addresses": {"v4": "172.16.0.2", "v6": "2606:4700:110::2/128"}}
            }
        });
        let profile = parse_warp(&reply.into(), "private".into()).unwrap();
        assert_eq!(profile.reserved, [1, 2, 3]);
        assert_eq!(
            profile.endpoints,
            [
                "162.159.192.7:2408".parse().unwrap(),
                "162.159.192.7:500".parse().unwrap()
            ]
        );
        assert_eq!(profile.addresses.len(), 2);
        assert!(profile.addresses[1].is_ipv6());
        let stored = serde_json::to_string(&profile).unwrap();
        assert!(serde_json::from_str::<Profile>(&stored).unwrap() == profile);
        let logged = format!("{profile:?}");
        assert!(!logged.contains("private") && !logged.contains("secret"));
        let refused = serde_json::json!({"success": false}).into();
        assert!(parse_warp(&refused, String::new()).is_err());
    }

    #[test]
    fn formats_utc_timestamps() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_798_761_599, "2026-12-31T23:59:59Z"),
        ] {
            let time = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(rfc3339(time), expected);
        }
    }

    #[test]
    fn the_loopback_port_only_serves_this_app() {
        let request = "CONNECT www.youtube.com:443 HTTP/1.1\r\nHost: www.youtube.com:443\r\n\
                       Proxy-Authorization: Basic key\r\n\r\n";
        assert_eq!(
            parse_connect(request, "Basic key").unwrap(),
            ("www.youtube.com", 443)
        );
        assert!(parse_connect(request, "Basic other").is_err());
        assert!(parse_connect("CONNECT a:443 HTTP/1.1\r\n\r\n", "Basic key").is_err());
        assert!(parse_connect("GET / HTTP/1.1\r\n\r\n", "Basic key").is_err());
        let v6 = request.replace("www.youtube.com:443 ", "[2001:db8::1]:443 ");
        assert_eq!(
            parse_connect(&v6, "Basic key").unwrap(),
            ("2001:db8::1", 443)
        );
    }

    /// Two WireGuard peers on this computer. The far one answers TCP itself.
    #[tokio::test]
    async fn carries_a_connection_to_the_peer() {
        let keys = [random_secret(), random_secret()].map(StaticSecret::from);
        let public = [PublicKey::from(&keys[0]), PublicKey::from(&keys[1])];
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer = |own: &StaticSecret, other: &PublicKey, endpoint, reserved| {
            Arc::new(Profile {
                private_key: BASE64.encode(own.to_bytes()),
                peer_key: BASE64.encode(other.as_bytes()),
                addresses: vec!["10.0.0.2".parse().unwrap()],
                endpoints: vec![endpoint],
                reserved,
                device: String::new(),
                token: String::new(),
            })
        };
        let profile = peer(
            &keys[0],
            &public[1],
            server.local_addr().unwrap(),
            [1, 2, 3],
        );
        let far = tokio::spawn(async move {
            let mut buf = vec![0; 2048];
            let (len, client) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(buf[1..4], [1, 2, 3]);
            server.connect(client).await.unwrap();
            let mut link = Link {
                profile: peer(&keys[1], &public[0], client, [0; 3]),
                wg: Tunn::new(keys[1].clone(), public[0], None, None, 1, None),
                udp: Some(server),
                current: 0,
                out: vec![0; 65536],
                waiting: None,
            };
            link.receive(&mut buf[..len], &mut Burst::default()).await;
            let net = Arc::new(Net::new(&["10.0.0.1".parse().unwrap()]));
            let handle = {
                let mut socket = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; 4096]),
                    tcp::SocketBuffer::new(vec![0; 4096]),
                );
                socket.listen(80).unwrap();
                net.stack.lock().unwrap().sockets.add(socket)
            };
            tokio::spawn(link.drive(Arc::clone(&net)));
            let mut stream = Stream { net, handle };
            let mut heard = [0; 5];
            poll_fn(|cx| {
                let mut stack = stream.net.stack.lock().unwrap();
                let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                socket.register_recv_waker(cx.waker());
                if socket.can_recv() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
            while stream.read_exact(&mut heard).await.is_ok() {
                stream.write_all(&heard.repeat(100_000)).await.unwrap();
            }
        });
        let tunnel = Tunnel::open(&profile).await.unwrap();
        let mut local = TcpStream::connect(tunnel.proxy).await.unwrap();
        let key = BASE64.encode(format!("esound:{}", tunnel.password));
        local
            .write_all(
                format!("CONNECT 10.0.0.1:80 HTTP/1.1\r\nProxy-Authorization: Basic {key}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = [0; 19];
        local.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"HTTP/1.1 200 OK\r\n\r\n");
        // The far side only accepts its first client. A needless redial during
        // the pause would leave the second exchange without an answer.
        for _ in 0..2 {
            local.write_all(b"hello").await.unwrap();
            let mut echo = vec![0; 500_000];
            timeout(Duration::from_secs(10), local.read_exact(&mut echo))
                .await
                .unwrap()
                .unwrap();
            assert!(echo == b"hello".repeat(100_000));
            tokio::time::sleep(REDIAL_AFTER * 3).await;
        }
        // A request must not hang when the peer is really gone.
        far.abort();
        local.write_all(b"hello").await.unwrap();
        let end = timeout(Duration::from_secs(5), local.read(&mut reply)).await;
        assert!(matches!(end, Ok(Ok(0) | Err(_))), "{end:?}");
    }
}
