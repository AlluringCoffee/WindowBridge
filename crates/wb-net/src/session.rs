//! quinn endpoints, sessions and transport configuration.

use crate::identity::{Identity, fingerprint_of};
use crate::verify::{
    AnyServerVerifier, PairGate, PinClientVerifier, PinServerVerifier, PinSet, provider,
};
use crate::{ALPN, PAIR_ALPN};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    ClientConfig, Connection, Endpoint, IdleTimeout, RecvStream, SendStream, ServerConfig,
    TransportConfig, VarInt,
};
use rustls::pki_types::CertificateDer;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const KEEPALIVE: Duration = Duration::from_millis(500);
const IDLE: Duration = Duration::from_millis(1500);
const STREAM_WINDOW: u32 = 16 * 1024 * 1024;
const CONN_WINDOW: u32 = 64 * 1024 * 1024;
const SEND_WINDOW: u64 = 64 * 1024 * 1024;
/// How long the listener waits for an authenticated peer to open the control stream.
const CONTROL_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Server name sent in SNI. Ignored by the verifiers; identity is the pinned fingerprint.
const SERVER_NAME: &str = "windowbridge";

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("tls configuration error: {0}")]
    Tls(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("endpoint closed")]
    EndpointClosed,
    #[error("peer did not open the control stream in time")]
    ControlTimeout,
    #[error("peer certificate is not paired")]
    NotPinned,
    #[error("pairing connection refused: no pairing window is open")]
    PairingClosed,
}

/// Transport counters from quinn (UDP payload bytes) and the current RTT estimate.
#[derive(Debug, Clone, Copy)]
pub struct NetStats {
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub rtt: Duration,
}

/// An authenticated connection with its bidirectional control stream.
///
/// The connecting side opens the control stream, but quinn only announces a stream to the peer
/// once data is written to it: **the connector must write its Hello on `control_send`
/// immediately**, otherwise [`Listener::accept`] never returns that session.
pub struct Session {
    pub conn: Connection,
    pub control_send: SendStream,
    pub control_recv: RecvStream,
    _endpoint: Endpoint,
}

impl Session {
    /// Open the per-lease unidirectional frame stream.
    pub async fn open_frames(&self) -> Result<SendStream, NetError> {
        Ok(self.conn.open_uni().await?)
    }

    /// Accept the peer's frame stream.
    pub async fn accept_frames(&self) -> Result<RecvStream, NetError> {
        Ok(self.conn.accept_uni().await?)
    }

    /// Lowercase hex SHA-256 of the peer's certificate (always pinned, since the handshake
    /// would have failed otherwise).
    pub fn peer_fingerprint(&self) -> Option<String> {
        let any = self.conn.peer_identity()?;
        let certs = any.downcast::<Vec<CertificateDer<'static>>>().ok()?;
        certs.first().map(|c| fingerprint_of(c.as_ref()))
    }

    pub fn stats(&self) -> NetStats {
        let s = self.conn.stats();
        NetStats {
            tx_bytes: s.udp_tx.bytes,
            rx_bytes: s.udp_rx.bytes,
            rtt: self.conn.rtt(),
        }
    }
}

/// One multiplexed lease's isolated QUIC streams over an existing persistent [`Connection`].
pub struct MuxLease {
    pub lease_id: u64,
    pub control_send: SendStream,
    pub control_recv: RecvStream,
    pub frames_recv: RecvStream,
}

/// Open a multiplexed lease on an existing QUIC connection: a bidirectional control stream
/// (`ctl_send`, `ctl_recv`) and a unidirectional frame stream (`frames_send`), each prefixed with
/// the 8-byte little-endian `lease_id` so `quinn` announces both streams immediately.
pub async fn open_mux_lease(
    conn: &Connection,
    lease_id: u64,
) -> Result<(SendStream, RecvStream, SendStream), NetError> {
    let (mut ctl_send, ctl_recv) = conn.open_bi().await?;
    let mut frames_send = conn.open_uni().await?;
    let tag = lease_id.to_le_bytes();
    if let Err(e) = ctl_send.write_all(&tag).await {
        return Err(NetError::Io(std::io::Error::other(e)));
    }
    if let Err(e) = frames_send.write_all(&tag).await {
        return Err(NetError::Io(std::io::Error::other(e)));
    }
    Ok((ctl_send, ctl_recv, frames_send))
}

/// Accepts multiplexed `(control_bi, frames_uni)` stream pairs on a persistent [`Connection`]
/// and pairs them by their 8-byte `lease_id` prefix.
pub struct MuxAcceptor {
    rx: tokio::sync::mpsc::UnboundedReceiver<MuxLease>,
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for MuxAcceptor {
    fn drop(&mut self) {
        self._task.abort();
    }
}

impl MuxAcceptor {
    pub fn new(conn: Connection) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            use std::collections::HashMap;
            use std::time::Instant;

            struct AbortGuard(tokio::task::AbortHandle);
            impl Drop for AbortGuard {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }

            enum Half {
                Bi(SendStream, RecvStream, Instant),
                Uni(RecvStream, Instant),
            }

            let mut pending: HashMap<u64, Half> = HashMap::new();
            let (bi_tx, mut bi_rx) =
                tokio::sync::mpsc::unbounded_channel::<(u64, SendStream, RecvStream)>();
            let (uni_tx, mut uni_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, RecvStream)>();

            let c_bi = conn.clone();
            let bi_task = tokio::spawn(async move {
                while let Ok((send, mut recv)) = c_bi.accept_bi().await {
                    let bt = bi_tx.clone();
                    tokio::spawn(async move {
                        let mut tag = [0u8; 8];
                        if recv.read_exact(&mut tag).await.is_ok() {
                            let _ = bt.send((u64::from_le_bytes(tag), send, recv));
                        }
                    });
                }
            });

            let c_uni = conn;
            let uni_task = tokio::spawn(async move {
                while let Ok(mut recv) = c_uni.accept_uni().await {
                    let ut = uni_tx.clone();
                    tokio::spawn(async move {
                        let mut tag = [0u8; 8];
                        if recv.read_exact(&mut tag).await.is_ok() {
                            let _ = ut.send((u64::from_le_bytes(tag), recv));
                        }
                    });
                }
            });

            let _bi_g = AbortGuard(bi_task.abort_handle());
            let _uni_g = AbortGuard(uni_task.abort_handle());

            let prune = |map: &mut HashMap<u64, Half>| {
                if map.len() > 32 {
                    let now = Instant::now();
                    map.retain(|_, h| {
                        let t = match h {
                            Half::Bi(_, _, t) | Half::Uni(_, t) => *t,
                        };
                        now.duration_since(t) < Duration::from_secs(5)
                    });
                }
            };

            loop {
                tokio::select! {
                    Some((id, send, recv)) = bi_rx.recv() => {
                        match pending.remove(&id) {
                            Some(Half::Uni(frames_recv, _)) => {
                                if tx.send(MuxLease { lease_id: id, control_send: send, control_recv: recv, frames_recv }).is_err() {
                                    break;
                                }
                            }
                            _ => {
                                prune(&mut pending);
                                pending.insert(id, Half::Bi(send, recv, Instant::now()));
                            }
                        }
                    }
                    Some((id, frames_recv)) = uni_rx.recv() => {
                        match pending.remove(&id) {
                            Some(Half::Bi(control_send, control_recv, _)) => {
                                if tx.send(MuxLease { lease_id: id, control_send, control_recv, frames_recv }).is_err() {
                                    break;
                                }
                            }
                            _ => {
                                prune(&mut pending);
                                pending.insert(id, Half::Uni(frames_recv, Instant::now()));
                            }
                        }
                    }
                    else => break,
                }
            }
            bi_task.abort();
            uni_task.abort();
        });
        Self { rx, _task: task }
    }

    pub async fn accept(&mut self) -> Option<MuxLease> {
        self.rx.recv().await
    }
}

fn transport() -> Result<Arc<TransportConfig>, NetError> {
    let mut t = TransportConfig::default();
    t.initial_rtt(Duration::from_millis(2));
    t.keep_alive_interval(Some(KEEPALIVE));
    t.max_idle_timeout(Some(
        IdleTimeout::try_from(IDLE).map_err(|e| NetError::Tls(e.to_string()))?,
    ));
    t.stream_receive_window(VarInt::from_u32(STREAM_WINDOW));
    t.receive_window(VarInt::from_u32(CONN_WINDOW));
    t.send_window(SEND_WINDOW);
    t.datagram_receive_buffer_size(Some(1024 * 1024));
    t.datagram_send_buffer_size(1024 * 1024);
    Ok(Arc::new(t))
}

fn tls_err(e: impl std::fmt::Display) -> NetError {
    NetError::Tls(e.to_string())
}

fn server_config(
    id: &Identity,
    pins: PinSet,
    gate: Option<PairGate>,
) -> Result<ServerConfig, NetError> {
    let prov = provider();
    let pairing = gate.is_some();
    let mut tls = rustls::ServerConfig::builder_with_provider(prov.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .with_client_cert_verifier(Arc::new(PinClientVerifier::new(pins, gate, &prov)))
        .with_single_cert(vec![id.cert_der()], id.key_der().into())
        .map_err(tls_err)?;
    tls.alpn_protocols = if pairing {
        vec![ALPN.to_vec(), PAIR_ALPN.to_vec()]
    } else {
        vec![ALPN.to_vec()]
    };
    let mut cfg =
        ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).map_err(tls_err)?));
    cfg.transport_config(transport()?);
    Ok(cfg)
}

fn client_config(id: &Identity, pins: PinSet) -> Result<ClientConfig, NetError> {
    let prov = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(prov.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinServerVerifier::new(pins, &prov)))
        .with_client_auth_cert(vec![id.cert_der()], id.key_der().into())
        .map_err(tls_err)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).map_err(tls_err)?));
    cfg.transport_config(transport()?);
    Ok(cfg)
}

pub struct Listener {
    endpoint: Endpoint,
    pins: PinSet,
    gate: Option<PairGate>,
}

fn bind_udp(addr: SocketAddr) -> Result<std::net::UdpSocket, NetError> {
    let domain = if addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

/// Bind a QUIC listener. Must be called inside a tokio runtime.
pub fn listen(addr: SocketAddr, id: &Identity, pins: PinSet) -> Result<Listener, NetError> {
    let endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server_config(id, pins.clone(), None)?),
        bind_udp(addr)?,
        Arc::new(quinn::TokioRuntime),
    )?;
    Ok(Listener {
        endpoint,
        pins,
        gate: None,
    })
}

/// Desk mode: bind a listener that also speaks the pairing ALPN [`PAIR_ALPN`] on the same port.
/// Pairing connections are only admitted while `gate` is open; use [`Listener::accept_any`].
pub fn listen_with_pairing(
    addr: SocketAddr,
    id: &Identity,
    pins: PinSet,
    gate: PairGate,
) -> Result<Listener, NetError> {
    let endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server_config(id, pins.clone(), Some(gate.clone()))?),
        bind_udp(addr)?,
        Arc::new(quinn::TokioRuntime),
    )?;
    Ok(Listener {
        endpoint,
        pins,
        gate: Some(gate),
    })
}

/// QUIC application close codes of a pairing connection (`wb-pair/1`); the joiner maps them to
/// its error codes. A wrong PIN is reported as [`pair_close::FAILED`], like every other failure.
pub mod pair_close {
    /// No pairing window is open on that computer.
    pub const NOT_ACCEPTING: u32 = 0x10;
    /// Too many failed attempts: pairing is locked for a minute.
    pub const LOCKED: u32 = 0x11;
    /// Pairing failed (wrong PIN, protocol error, timeout, tampering).
    pub const FAILED: u32 = 0x12;
    /// Another pairing attempt is in progress.
    pub const BUSY: u32 = 0x13;
    /// Success (sent after the final `Done` message).
    pub const DONE: u32 = 0;
}

/// Close code of a `windowbridge/1` connection whose (unpinned) certificate was only admitted by
/// an open pairing window.
const CLOSE_NOT_PINNED: u32 = 0x20;

/// One accepted connection: an authenticated session, or a pairing attempt.
pub enum Accepted {
    Session(Session),
    Pair(PairConn),
}

/// A pairing connection (`wb-pair/1`): the peer certificate was NOT checked against the pin set;
/// its fingerprint is captured from the TLS session for the PAKE.
pub struct PairConn {
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    /// Lowercase hex SHA-256 of the peer certificate as seen in this TLS session.
    pub peer_fingerprint: String,
    _endpoint: Endpoint,
}

fn peer_fp(conn: &Connection) -> Option<String> {
    let any = conn.peer_identity()?;
    let certs = any.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    certs.first().map(|c| fingerprint_of(c.as_ref()))
}

fn negotiated_alpn(conn: &Connection) -> Option<Vec<u8>> {
    let hd = conn.handshake_data()?;
    let hd = hd.downcast::<quinn::crypto::rustls::HandshakeData>().ok()?;
    hd.protocol
}

impl Listener {
    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Wait for one authenticated peer and its control stream. A handshake failure (unpinned
    /// peer, missing client certificate, bad signature) returns `Err` for that attempt only;
    /// callers should simply call `accept` again. Pairing connections are refused here.
    pub async fn accept(&self) -> Result<Session, NetError> {
        match self.accept_any().await? {
            Accepted::Session(s) => Ok(s),
            Accepted::Pair(p) => {
                p.conn
                    .close(pair_close::NOT_ACCEPTING.into(), b"not accepting");
                Err(NetError::PairingClosed)
            }
        }
    }

    /// [`Listener::accept`] that also returns pairing connections (desk mode). A `wb-pair/1`
    /// connection outside an open pairing window is closed at once (`NOT_ACCEPTING`).
    pub async fn accept_any(&self) -> Result<Accepted, NetError> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or(NetError::EndpointClosed)?;
        let conn = incoming.await?;
        let fp = peer_fp(&conn);
        if negotiated_alpn(&conn).as_deref() == Some(PAIR_ALPN) {
            if !self.gate.as_ref().is_some_and(PairGate::is_open) {
                conn.close(pair_close::NOT_ACCEPTING.into(), b"not accepting");
                return Err(NetError::PairingClosed);
            }
            let Some(fp) = fp else {
                conn.close(pair_close::FAILED.into(), b"no certificate");
                return Err(NetError::NotPinned);
            };
            let (send, recv) = tokio::time::timeout(CONTROL_OPEN_TIMEOUT, conn.accept_bi())
                .await
                .map_err(|_| NetError::ControlTimeout)??;
            return Ok(Accepted::Pair(PairConn {
                conn,
                send,
                recv,
                peer_fingerprint: fp,
                _endpoint: self.endpoint.clone(),
            }));
        }
        // An open pairing window lets unpinned certificates through TLS: re-check the pin.
        if !fp.as_deref().is_some_and(|f| self.pins.contains(f)) {
            conn.close(CLOSE_NOT_PINNED.into(), b"not paired");
            return Err(NetError::NotPinned);
        }
        let (control_send, control_recv) =
            tokio::time::timeout(CONTROL_OPEN_TIMEOUT, conn.accept_bi())
                .await
                .map_err(|_| NetError::ControlTimeout)??;
        Ok(Accepted::Session(Session {
            conn,
            control_send,
            control_recv,
            _endpoint: self.endpoint.clone(),
        }))
    }
}

fn pair_client_config(id: &Identity) -> Result<ClientConfig, NetError> {
    let prov = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(prov.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServerVerifier::new(&prov)))
        .with_client_auth_cert(vec![id.cert_der()], id.key_der().into())
        .map_err(tls_err)?;
    tls.alpn_protocols = vec![PAIR_ALPN.to_vec()];
    let mut cfg = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).map_err(tls_err)?));
    cfg.transport_config(transport()?);
    Ok(cfg)
}

/// Pairing joiner: connect with ALPN [`PAIR_ALPN`] (any server certificate; its fingerprint is
/// captured) and open the pairing stream. As with [`connect`], the caller must write first.
/// A host outside its pairing window rejects the handshake or closes the connection, which
/// surfaces on the first read.
pub async fn connect_pair(addr: SocketAddr, id: &Identity) -> Result<PairConn, NetError> {
    let bind: SocketAddr = if addr.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let mut endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        bind_udp(bind)?,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(pair_client_config(id)?);
    let conn = endpoint
        .connect(addr, SERVER_NAME)
        .map_err(NetError::Connect)?
        .await?;
    let peer_fingerprint = peer_fp(&conn).ok_or(NetError::NotPinned)?;
    let (send, recv) = conn.open_bi().await?;
    Ok(PairConn {
        conn,
        send,
        recv,
        peer_fingerprint,
        _endpoint: endpoint,
    })
}

/// Connect to a listener and open the control stream. **The caller must write Hello on
/// `control_send` immediately** (see [`Session`]).
///
/// With TLS 1.3 the client finishes its handshake before the server has validated the client
/// certificate, so a server-side rejection surfaces as a closed connection on the first use of
/// the session rather than from this function.
pub async fn connect(addr: SocketAddr, id: &Identity, pins: PinSet) -> Result<Session, NetError> {
    let bind: SocketAddr = if addr.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let mut endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        bind_udp(bind)?,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(client_config(id, pins)?);
    let conn = endpoint
        .connect(addr, SERVER_NAME)
        .map_err(NetError::Connect)?
        .await?;
    let (control_send, control_recv) = conn.open_bi().await?;
    Ok(Session {
        conn,
        control_send,
        control_recv,
        _endpoint: endpoint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::time::timeout;

    const LO: &str = "127.0.0.1:0";

    struct Rig {
        _d: tempfile::TempDir,
        a: Identity,
        b: Identity,
    }

    fn rig() -> Rig {
        let d = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(&d.path().join("a")).unwrap();
        let b = Identity::load_or_create(&d.path().join("b")).unwrap();
        Rig { _d: d, a, b }
    }

    fn pin(id: &Identity) -> PinSet {
        PinSet::new([id.fingerprint()])
    }

    #[test]
    fn identity_persists_and_fingerprint_is_hex() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("id");
        let a = Identity::load_or_create(&p).unwrap();
        let b = Identity::load_or_create(&p).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint().len(), 64);
        assert!(
            a.fingerprint()
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(p.join("key.der"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn handshake_and_control_round_trip() {
        let r = rig();
        let l = listen(LO.parse().unwrap(), &r.a, pin(&r.b)).unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut s = l.accept().await.unwrap();
            let mut buf = [0u8; 5];
            s.control_recv.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            s.control_send.write_all(b"world").await.unwrap();
            let fp = s.peer_fingerprint();
            // Keep the session alive until the client has read the reply.
            let _ = timeout(Duration::from_secs(2), s.conn.closed()).await;
            fp
        });
        let mut c = connect(addr, &r.b, pin(&r.a)).await.unwrap();
        c.control_send.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        c.control_recv.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");
        assert_eq!(c.peer_fingerprint().unwrap(), r.a.fingerprint());
        let st = c.stats();
        assert!(st.tx_bytes > 0 && st.rx_bytes > 0);
        c.conn.close(0u32.into(), b"done");
        assert_eq!(server.await.unwrap().unwrap(), r.b.fingerprint());
    }

    #[tokio::test]
    async fn wrong_pin_on_client_fails() {
        let r = rig();
        let other = rig();
        let l = listen(LO.parse().unwrap(), &r.a, pin(&r.b)).unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move { l.accept().await.is_err() });
        // Client pins a different server fingerprint.
        let res = connect(addr, &r.b, pin(&other.a)).await;
        assert!(res.is_err(), "client must reject an unpinned server");
        assert!(server.await.unwrap(), "server must not deliver a session");
    }

    #[tokio::test]
    async fn wrong_pin_on_server_fails_and_no_data_delivered() {
        let r = rig();
        let other = rig();
        // Server pins a different client fingerprint than the one the client presents.
        let l = listen(LO.parse().unwrap(), &r.a, pin(&other.b)).unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move { l.accept().await.is_err() });
        let res = timeout(Duration::from_secs(5), async {
            let mut c = connect(addr, &r.b, pin(&r.a)).await?;
            // TLS 1.3: the client may finish first; any use of the session must then fail.
            c.control_send
                .write_all(b"secret-input")
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            let mut buf = [0u8; 1];
            c.control_recv
                .read_exact(&mut buf)
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            Ok::<(), NetError>(())
        })
        .await
        .unwrap();
        assert!(res.is_err(), "client cert must be rejected");
        assert!(
            server.await.unwrap(),
            "no session or application data may be delivered"
        );
    }

    #[tokio::test]
    async fn pairing_alpn_gated_and_unpinned_session_refused() {
        let r = rig();
        let gate = PairGate::default();
        // Server pins nobody.
        let l = listen_with_pairing(LO.parse().unwrap(), &r.a, PinSet::default(), gate.clone())
            .unwrap();
        let addr = l.local_addr().unwrap();
        let l = Arc::new(l);
        // Gate closed: the unpinned joiner is refused (TLS or close on first use).
        let l1 = l.clone();
        let srv = tokio::spawn(async move { l1.accept_any().await.is_err() });
        let res = timeout(Duration::from_secs(5), async {
            let mut p = connect_pair(addr, &r.b).await?;
            p.send
                .write_all(b"x")
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            let mut b = [0u8; 1];
            p.recv
                .read_exact(&mut b)
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            Ok::<(), NetError>(())
        })
        .await
        .unwrap();
        assert!(res.is_err());
        assert!(srv.await.unwrap());
        // Gate open: the pairing connection is delivered with both fingerprints captured.
        gate.set(true);
        let l2 = l.clone();
        let srv = tokio::spawn(async move {
            match l2.accept_any().await {
                Ok(Accepted::Pair(mut p)) => {
                    let mut b = [0u8; 2];
                    p.recv.read_exact(&mut b).await.unwrap();
                    p.send.write_all(b"ok").await.unwrap();
                    let _ = timeout(Duration::from_secs(2), p.conn.closed()).await;
                    Some(p.peer_fingerprint)
                }
                _ => None,
            }
        });
        let mut p = connect_pair(addr, &r.b).await.unwrap();
        assert_eq!(p.peer_fingerprint, r.a.fingerprint());
        p.send.write_all(b"hi").await.unwrap();
        let mut b = [0u8; 2];
        p.recv.read_exact(&mut b).await.unwrap();
        p.conn.close(0u32.into(), b"done");
        assert_eq!(srv.await.unwrap().unwrap(), r.b.fingerprint());
        // Gate open, but an unpinned peer on the session ALPN is still refused.
        let l3 = l.clone();
        let srv = tokio::spawn(async move { l3.accept_any().await.is_err() });
        let res = timeout(Duration::from_secs(5), async {
            let mut c = connect(addr, &r.b, pin(&r.a)).await?;
            c.control_send
                .write_all(b"x")
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            let mut b = [0u8; 1];
            c.control_recv
                .read_exact(&mut b)
                .await
                .map_err(|_| NetError::EndpointClosed)?;
            Ok::<(), NetError>(())
        })
        .await
        .unwrap();
        assert!(res.is_err());
        assert!(srv.await.unwrap());
    }

    #[test]
    fn pin_set_is_shared_and_mutable() {
        let p = PinSet::new(["AB".repeat(32)]);
        let q = p.clone();
        assert!(q.contains(&"ab".repeat(32)));
        p.insert(&"cd".repeat(32));
        assert!(q.contains(&"CD".repeat(32)));
        q.remove(&"ab".repeat(32));
        assert!(!p.contains(&"ab".repeat(32)));
        assert_eq!(p.len(), 1);
    }

    #[tokio::test]
    async fn transfer_32_mib_uni_stream() {
        let r = rig();
        let l = listen(LO.parse().unwrap(), &r.a, pin(&r.b)).unwrap();
        let addr = l.local_addr().unwrap();
        const N: usize = 32 * 1024 * 1024;
        let pattern = |i: usize| ((i * 31 + (i >> 8)) & 0xff) as u8;
        // Allocate the 32 MiB test payload before opening the QUIC connection so an unoptimized
        // debug loop does not starve the single-threaded Tokio runtime past the 1.5 s idle timer.
        let buf: Vec<u8> = (0..N).map(pattern).collect();
        let server = tokio::spawn(async move {
            let s = l.accept().await.unwrap();
            let mut rx = s.accept_frames().await.unwrap();
            let data = rx.read_to_end(N + 1).await.unwrap();
            // Echo a confirmation so the client keeps the connection until done.
            let mut cs = s.control_send;
            cs.write_all(b"ok").await.unwrap();
            let _ = timeout(Duration::from_secs(5), s.conn.closed()).await;
            data
        });
        let mut c = connect(addr, &r.b, pin(&r.a)).await.unwrap();
        c.control_send.write_all(b"hi").await.unwrap();
        let mut tx = c.open_frames().await.unwrap();
        tx.write_all(&buf).await.unwrap();
        tx.finish().unwrap();
        let mut ok = [0u8; 2];
        timeout(Duration::from_secs(30), c.control_recv.read_exact(&mut ok))
            .await
            .unwrap()
            .unwrap();
        c.conn.close(0u32.into(), b"done");
        let got = server.await.unwrap();
        assert_eq!(got.len(), N);
        assert!(got == buf, "payload corrupted");
    }

    #[tokio::test]
    async fn dead_peer_detected_within_two_seconds() {
        let r = rig();
        let l = listen(LO.parse().unwrap(), &r.a, pin(&r.b)).unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut s = l.accept().await.unwrap();
            let mut b = [0u8; 1];
            s.control_recv.read_exact(&mut b).await.unwrap();
            // Dropping the session and the listener tears the server side down.
        });
        let mut c = connect(addr, &r.b, pin(&r.a)).await.unwrap();
        c.control_send.write_all(b"x").await.unwrap();
        server.await.unwrap();
        let t = Instant::now();
        timeout(Duration::from_millis(2500), c.conn.closed())
            .await
            .expect("client did not notice the dead peer");
        assert!(
            t.elapsed() < Duration::from_millis(2100),
            "took {:?}",
            t.elapsed()
        );
    }

    #[tokio::test]
    async fn mux_leases_share_one_connection() {
        let r = rig();
        let l = listen(LO.parse().unwrap(), &r.a, pin(&r.b)).unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut s = l.accept().await.unwrap();
            let mut hello = [0u8; 2];
            s.control_recv.read_exact(&mut hello).await.unwrap();
            let mut acc = MuxAcceptor::new(s.conn.clone());
            let mut seen = Vec::new();
            for _ in 0..4 {
                let mut m = timeout(Duration::from_secs(5), acc.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut b = [0u8; 4];
                m.frames_recv.read_exact(&mut b).await.unwrap();
                m.control_send.write_all(&b).await.unwrap();
                let _ = m.control_send.finish();
                seen.push((m.lease_id, b));
            }
            seen.sort_by_key(|x| x.0);
            assert!(s.conn.close_reason().is_none());
            (seen, s)
        });
        let mut c = connect(addr, &r.b, pin(&r.a)).await.unwrap();
        c.control_send.write_all(b"hi").await.unwrap();
        let mut futs = Vec::new();
        for i in 1u64..=4 {
            let conn = c.conn.clone();
            futs.push(tokio::spawn(async move {
                let (mut cs, mut cr, mut fs) = open_mux_lease(&conn, i * 10).await.unwrap();
                let payload = (i as u32).to_le_bytes();
                fs.write_all(&payload).await.unwrap();
                fs.finish().unwrap();
                let mut echo = [0u8; 4];
                cr.read_exact(&mut echo).await.unwrap();
                let _ = cs.finish();
                assert_eq!(echo, payload);
            }));
        }
        for f in futs {
            f.await.unwrap();
        }
        let (seen, _s) = server.await.unwrap();
        assert!(c.conn.close_reason().is_none());
        assert_eq!(seen.len(), 4);
        c.conn.close(0u32.into(), b"done");
    }
}
