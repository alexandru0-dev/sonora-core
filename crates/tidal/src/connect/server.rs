//! Secure WebSocket (WSS) server for TIDAL Connect clients.
//!
//! Presents the user-supplied TIDAL Connect device certificate PEM over TLS and exchanges JSON
//! text frames with connected TIDAL apps.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::{SinkExt as _, StreamExt as _};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;

/// Default TIDAL Connect WebSocket port.
pub(super) const DEFAULT_PORT: u16 = 2019;
/// Idle timeout before a WebSocket keepalive ping is sent.
const PING_EVERY: Duration = Duration::from_secs(30);
/// Time to wait for a pong or any frame before considering the peer dead.
const HANGUP_AFTER: Duration = Duration::from_secs(90);

/// Events produced by the WebSocket server for the protocol worker.
pub(super) enum ServerEvent {
    Open(u32),
    Packet(u32, Value),
    Close {
        socket_id: u32,
        server_initiated: bool,
    },
}

/// Outbound command queued for a single client socket.
enum Outbound {
    Text(String),
    Close,
}

/// Running WSS server accepting TIDAL Connect clients until dropped.
pub(super) struct WssServer {
    port: u16,
    accept_task: JoinHandle<()>,
    peers: Arc<Mutex<HashMap<u32, UnboundedSender<Outbound>>>>,
}

impl WssServer {
    /// Loads the device certificate PEM and binds the WSS listener on `preferred_port` (falling
    /// back to an OS-assigned port if `preferred_port` is already in use).
    pub(super) async fn start(
        cert_path: &Path,
        preferred_port: u16,
    ) -> Result<(Self, UnboundedReceiver<ServerEvent>)> {
        let tls_config = load_tls_config(cert_path)?;
        let acceptor = TlsAcceptor::from(tls_config);

        let listener = match TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], preferred_port)))
            .await
        {
            Ok(listener) => listener,
            Err(error) if preferred_port != 0 => {
                log::warn!(
                    "tidal: connect: port {preferred_port} unavailable ({error}), binding ephemeral port"
                );
                TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 0)))
                    .await
                    .context("cannot bind tidal connect websocket listener")?
            }
            Err(error) => {
                return Err(error).context("cannot bind tidal connect websocket listener");
            }
        };
        let port = listener
            .local_addr()
            .context("cannot read tidal connect listener address")?
            .port();

        let (events_tx, events_rx) = unbounded_channel();
        let peers: Arc<Mutex<HashMap<u32, UnboundedSender<Outbound>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let peers_loop = peers.clone();

        let accept_task = tokio::spawn(async move {
            log::info!("tidal: connect: wss server listening on port {port}");
            loop {
                let (stream, addr) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        log::warn!("tidal: connect: accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let acceptor = acceptor.clone();
                let events_tx = events_tx.clone();
                let peers = peers_loop.clone();
                tokio::spawn(async move {
                    handle_connection(stream, addr, acceptor, events_tx, peers).await;
                });
            }
        });

        Ok((
            Self {
                port,
                accept_task,
                peers,
            },
            events_rx,
        ))
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    /// Queues a JSON text frame for `socket_id`.
    pub(super) fn send(&self, socket_id: u32, text: String) {
        let peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = peers.get(&socket_id) {
            let _ = tx.send(Outbound::Text(text));
        }
    }

    /// Queues a graceful WebSocket close for `socket_id` after any already-queued text frames.
    pub(super) fn close(&self, socket_id: u32) {
        let peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = peers.get(&socket_id) {
            let _ = tx.send(Outbound::Close);
        }
    }
}

impl Drop for WssServer {
    fn drop(&mut self) {
        self.accept_task.abort();
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, tx) in peers.drain() {
            let _ = tx.send(Outbound::Close);
        }
    }
}

/// Loads a combined PEM file containing the certificate chain and private key into a `ServerConfig`.
pub(super) fn load_tls_config(cert_path: &Path) -> Result<Arc<ServerConfig>> {
    let pem = std::fs::read(cert_path).with_context(|| {
        format!(
            "cannot read tidal connect certificate {}",
            cert_path.display()
        )
    })?;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("cannot parse certificate chain from tidal connect pem")?;
    if certs.is_empty() {
        bail!("tidal connect pem contains no certificates");
    }

    let key = PrivateKeyDer::from_pem_slice(&pem)
        .context("cannot parse private key from tidal connect pem")?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("cannot configure tls protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("tidal connect certificate and private key do not match")?;

    Ok(Arc::new(config))
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    addr: SocketAddr,
    acceptor: TlsAcceptor,
    events_tx: UnboundedSender<ServerEvent>,
    peers: Arc<Mutex<HashMap<u32, UnboundedSender<Outbound>>>>,
) {
    let _ = stream.set_nodelay(true);
    let tls_stream = match acceptor.accept(stream).await {
        Ok(stream) => stream,
        Err(error) => {
            log::debug!("tidal: connect: tls handshake from {addr} failed: {error}");
            return;
        }
    };
    let ws = match tokio_tungstenite::accept_async(tls_stream).await {
        Ok(ws) => ws,
        Err(error) => {
            log::debug!("tidal: connect: websocket upgrade from {addr} failed: {error}");
            return;
        }
    };

    let (out_tx, mut out_rx) = unbounded_channel();
    let socket_id = {
        let mut map = peers.lock().unwrap_or_else(PoisonError::into_inner);
        let id = loop {
            let candidate = fastrand::u32(1..=u32::MAX);
            if !map.contains_key(&candidate) {
                break candidate;
            }
        };
        map.insert(id, out_tx);
        id
    };

    log::info!("tidal: connect: {socket_id}: open ({addr})");
    let _ = events_tx.send(ServerEvent::Open(socket_id));

    let (mut sink, mut stream) = ws.split();
    let mut ping_interval = tokio::time::interval(PING_EVERY);
    ping_interval.tick().await;
    let mut last_seen = tokio::time::Instant::now();
    let mut server_initiated = false;

    loop {
        tokio::select! {
            outbound = out_rx.recv() => {
                match outbound {
                    Some(Outbound::Text(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Outbound::Close) => {
                        server_initiated = true;
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    None => {
                        server_initiated = true;
                        break;
                    }
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_seen = tokio::time::Instant::now();
                        match serde_json::from_str::<Value>(&text) {
                            Ok(packet) => {
                                let _ = events_tx.send(ServerEvent::Packet(socket_id, packet));
                            }
                            Err(error) => {
                                log::warn!("tidal: connect: {socket_id}: invalid json: {error}");
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_seen = tokio::time::Instant::now();
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_seen = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {
                        last_seen = tokio::time::Instant::now();
                    }
                    Some(Err(error)) => {
                        log::debug!("tidal: connect: {socket_id}: read error: {error}");
                        break;
                    }
                }
            }
            _ = ping_interval.tick() => {
                if last_seen.elapsed() >= HANGUP_AFTER {
                    log::info!("tidal: connect: {socket_id}: idle timeout");
                    break;
                }
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }

    {
        let mut map = peers.lock().unwrap_or_else(PoisonError::into_inner);
        map.remove(&socket_id);
    }
    log::info!("tidal: connect: {socket_id}: close");
    let _ = events_tx.send(ServerEvent::Close {
        socket_id,
        server_initiated,
    });
}
