//! Secure WebSocket (WSS) controller client for casting to remote TIDAL Connect receivers.
//!
//! Connects to a discovered `_tidalconnect._tcp` receiver, starts a session, hands over Sonora's
//! queue via `loadCloudQueue` + `respondQueueItems`, forwards transport/volume controls, and
//! translates incoming status notifications back into a [`Snapshot`] for Sonora's device roster.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use futures::{SinkExt as _, StreamExt as _};
use music::connect::{Command, QueuedTrack, Repeat, Shuffle, Snapshot};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::Message;

use super::mdns::DiscoveredReceiver;

/// Events emitted by an active [`Controller`] back to the TIDAL Connect worker.
#[derive(Debug)]
pub(super) enum ControllerEvent {
    /// Updated playback state reported by the remote receiver.
    State {
        device_id: String,
        volume: f32,
        snapshot: Arc<Snapshot>,
    },
    /// The remote session ended or the WebSocket connection closed.
    Closed { device_id: String },
}

/// Commands sent from the worker to the background controller task.
enum Action {
    Load(Arc<Snapshot>),
    Command(Command),
    End,
}

/// Active controller connection to one remote TIDAL Connect receiver.
pub(super) struct Controller {
    device_id: String,
    actions: UnboundedSender<Action>,
    task: Option<JoinHandle<()>>,
}

impl Controller {
    /// Opens a WSS connection to `target`, starts a TIDAL Connect session, and optionally hands
    /// over `initial` playback state once `notifySessionStarted` arrives.
    pub(super) async fn connect(
        target: DiscoveredReceiver,
        own_id: String,
        own_name: String,
        initial: Option<Arc<Snapshot>>,
        events: UnboundedSender<ControllerEvent>,
    ) -> Result<Self> {
        let addr = SocketAddr::new(target.addr, target.port);
        let url = format!("wss://{addr}/");
        let tls = Connector::Rustls(permissive_tls_config()?);

        // Connect TCP first with a short timeout so an unreachable mDNS entry fails fast.
        let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .context("timed out connecting to tidal connect receiver")?
            .with_context(|| format!("cannot connect to tidal connect receiver at {addr}"))?;
        let _ = tcp.set_nodelay(true);

        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_tungstenite::client_async_tls_with_config(&url, tcp, None, Some(tls)),
        )
        .await
        .context("timed out during tidal connect tls/websocket handshake")?
        .with_context(|| format!("cannot open tidal connect websocket at {url}"))?;

        let (actions_tx, actions_rx) = unbounded_channel();
        let device_id = target.id.clone();
        let task = tokio::spawn(run_session(
            target, own_id, own_name, ws, initial, actions_rx, events,
        ));

        Ok(Self {
            device_id,
            actions: actions_tx,
            task: Some(task),
        })
    }

    pub(super) fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Loads a new snapshot onto the remote receiver.
    pub(super) fn load(&self, snapshot: Arc<Snapshot>) {
        let _ = self.actions.send(Action::Load(snapshot));
    }

    /// Forwards a playback or volume command to the remote receiver.
    pub(super) fn send_command(&self, command: Command) {
        let _ = self.actions.send(Action::Command(command));
    }

    /// Gracefully ends the remote session and disconnects, letting the background task flush
    /// `endSession` and the WebSocket close frame before exiting.
    pub(super) fn end(mut self) {
        let _ = self.actions.send(Action::End);
        let _ = self.task.take();
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = self.actions.send(Action::End);
            task.abort();
        }
    }
}

struct SessionState {
    device_id: String,
    session_id: Option<String>,
    next_req_id: i64,
    pending_load: Option<Arc<Snapshot>>,
    /// The local queue items handed to the receiver, answered when it sends `requestQueueItems`.
    queue_items: Vec<Value>,
    snapshot: Snapshot,
    volume: f32,
}

impl SessionState {
    fn new(device_id: String, initial: Option<Arc<Snapshot>>) -> Self {
        let snapshot = initial.as_deref().cloned().unwrap_or_default();
        Self {
            device_id,
            session_id: None,
            next_req_id: 1,
            pending_load: initial,
            queue_items: Vec::new(),
            snapshot,
            volume: 1.0,
        }
    }

    fn req_id(&mut self) -> i64 {
        let id = self.next_req_id;
        self.next_req_id += 1;
        id
    }

    fn build_load_packet(&mut self, snap: &Snapshot) -> Option<Value> {
        let current = snap.track.as_ref()?;
        let mut items = Vec::with_capacity(snap.previous.len() + 1 + snap.upcoming.len());
        for track in &snap.previous {
            items.push(track_to_media_info(track, 0));
        }
        let current_info = track_to_media_info(current, snap.duration.as_millis() as u64);
        items.push(current_info.clone());
        for track in &snap.upcoming {
            items.push(track_to_media_info(track, 0));
        }
        self.queue_items = items;
        self.snapshot = snap.clone();

        let repeat = match snap.repeat.unwrap_or(Repeat::Off) {
            Repeat::Off => "OFF",
            Repeat::One => "ONE",
            Repeat::All => "ALL",
        };
        let shuffled = snap.shuffle.is_some_and(Shuffle::shuffles);
        let req_id = self.req_id();

        Some(json!({
            "command": "loadCloudQueue",
            "requestId": req_id,
            "autoplay": snap.playing,
            "position": snap.live_position().as_millis() as u64,
            "currentMediaInfo": current_info,
            "queueInfo": {
                "queueId": "sonora-local",
                "repeatMode": repeat,
                "shuffled": shuffled,
                "maxBeforeSize": 50,
                "maxAfterSize": 50,
            }
        }))
    }
}

async fn run_session<S>(
    target: DiscoveredReceiver,
    own_id: String,
    own_name: String,
    ws: tokio_tungstenite::WebSocketStream<S>,
    initial: Option<Arc<Snapshot>>,
    mut actions: UnboundedReceiver<Action>,
    events: UnboundedSender<ControllerEvent>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let mut state = SessionState::new(target.id.clone(), initial);

    let start = json!({
        "command": "startSession",
        "requestId": state.req_id(),
        "sessionCredential": "",
        "deviceInfo": {
            "id": own_id,
            "name": own_name,
        },
    });
    if sink
        .send(Message::Text(start.to_string().into()))
        .await
        .is_err()
    {
        let _ = events.send(ControllerEvent::Closed {
            device_id: state.device_id,
        });
        return;
    }

    loop {
        tokio::select! {
            action = actions.recv() => {
                let Some(action) = action else { break };
                match action {
                    Action::Load(snap) => {
                        if state.session_id.is_some() {
                            if let Some(pkt) = state.build_load_packet(&snap)
                                && sink.send(Message::Text(pkt.to_string().into())).await.is_err()
                            {
                                break;
                            }
                        } else {
                            state.pending_load = Some(snap);
                        }
                    }
                    Action::Command(cmd) => {
                        if let Some(pkt) = command_packet(&mut state, cmd)
                            && sink.send(Message::Text(pkt.to_string().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Action::End => {
                        if let Some(sid) = state.session_id.as_deref() {
                            let end = json!({
                                "command": "endSession",
                                "sessionId": sid,
                                "stopCasting": true,
                            });
                            let _ = sink.send(Message::Text(end.to_string().into())).await;
                        }
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(packet) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let reply = handle_inbound(&mut state, &packet, &events);
                        if let Some(pkt) = reply
                            && sink.send(Message::Text(pkt.to_string().into())).await.is_err()
                        {
                            break;
                        }
                        if packet["command"].as_str() == Some("notifySessionEnded") {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        log::debug!("tidal: connect: controller read error: {error}");
                        break;
                    }
                }
            }
        }
    }

    let _ = events.send(ControllerEvent::Closed {
        device_id: state.device_id,
    });
}

fn handle_inbound(
    state: &mut SessionState,
    packet: &Value,
    events: &UnboundedSender<ControllerEvent>,
) -> Option<Value> {
    let command = packet["command"].as_str().unwrap_or_default();
    match command {
        "notifySessionStarted" | "notifySessionResumed" => {
            if let Some(sid) = packet["sessionId"].as_str() {
                state.session_id = Some(sid.to_owned());
            }
            if let Some(pending) = state.pending_load.take() {
                return state.build_load_packet(&pending);
            }
            emit_state(state, events);
        }
        "requestQueueItems" => {
            let queue_req_id = packet["queueRequestId"].as_u64().unwrap_or(0);
            let req_id = state.req_id();
            return Some(json!({
                "command": "respondQueueItems",
                "requestId": req_id,
                "queueRequestId": queue_req_id,
                "hasBegin": true,
                "hasEnd": true,
                "mediaInfos": state.queue_items,
            }));
        }
        "notifyMediaChanged" => {
            let info = &packet["mediaInfo"];
            let media_id = info["mediaId"].as_str().unwrap_or_default().to_owned();
            let item_id = info["itemId"].as_str().unwrap_or_default().to_owned();
            let duration_ms = info["metadata"]["duration"].as_u64().unwrap_or(0);
            if !media_id.is_empty() {
                state.snapshot.track = Some(QueuedTrack {
                    uid: item_id,
                    ..QueuedTrack::new(media_id, false)
                });
            }
            if duration_ms > 0 {
                state.snapshot.duration = Duration::from_millis(duration_ms);
            }
            emit_state(state, events);
        }
        "notifyPlayerStatusChanged" => {
            let player_state = packet["playerState"].as_str().unwrap_or("IDLE");
            state.snapshot.playing = player_state == "PLAYING";
            if let Some(progress) = packet["progress"].as_u64() {
                state.snapshot.position = Duration::from_millis(progress);
            }
            if let Some(duration) = packet["duration"].as_u64()
                && duration > 0
            {
                state.snapshot.duration = Duration::from_millis(duration);
            }
            state.snapshot.stamp = Some(SystemTime::now());
            emit_state(state, events);
        }
        "notifyDeviceStatusChanged" => {
            let muted = packet["volume"]["mute"].as_bool().unwrap_or(false);
            if let Some(level) = packet["volume"]["level"].as_f64() {
                state.volume = if muted {
                    0.0
                } else {
                    (level as f32).clamp(0.0, 1.0)
                };
                state.snapshot.volume = state.volume;
            }
            emit_state(state, events);
        }
        "notifyQueueChanged" | "notifyQueueItemsChanged" => {
            let info = &packet["queueInfo"];
            if let Some(mode) = info["repeatMode"].as_str() {
                state.snapshot.repeat = Some(match mode {
                    "ONE" => Repeat::One,
                    "ALL" => Repeat::All,
                    _ => Repeat::Off,
                });
            }
            if let Some(shuffled) = info["shuffled"].as_bool() {
                state.snapshot.shuffle = Some(match shuffled {
                    true => Shuffle::On,
                    false => Shuffle::Off,
                });
            }
            emit_state(state, events);
        }
        _ => {}
    }
    None
}

fn emit_state(state: &SessionState, events: &UnboundedSender<ControllerEvent>) {
    let _ = events.send(ControllerEvent::State {
        device_id: state.device_id.clone(),
        volume: state.volume,
        snapshot: Arc::new(state.snapshot.clone()),
    });
}

fn command_packet(state: &mut SessionState, command: Command) -> Option<Value> {
    let req_id = state.req_id();
    match command {
        Command::Play => Some(json!({ "command": "play", "requestId": req_id })),
        Command::Pause => Some(json!({ "command": "pause", "requestId": req_id })),
        Command::Next => Some(json!({ "command": "next", "requestId": req_id })),
        Command::Previous => Some(json!({ "command": "previous", "requestId": req_id })),
        Command::Seek(at) => Some(json!({
            "command": "seek",
            "requestId": req_id,
            "position": at.as_millis() as u64,
        })),
        Command::Volume(level) => Some(json!({
            "command": "setVolume",
            "requestId": req_id,
            "level": level.clamp(0.0, 1.0) as f64,
        })),
        Command::Repeat(mode) => Some(json!({
            "command": "setRepeatMode",
            "requestId": req_id,
            "repeatMode": match mode {
                Repeat::Off => "OFF",
                Repeat::One => "ONE",
                Repeat::All => "ALL",
            }
        })),
        Command::Shuffle(shuffle) => Some(json!({
            "command": "setShuffle",
            "requestId": req_id,
            "shuffled": shuffle.shuffles(),
        })),
        Command::SelectQueue(uid) => Some(json!({
            "command": "selectQueueItem",
            "requestId": req_id,
            "itemId": uid,
        })),
        Command::Start(start) => state.build_load_packet(&start.state),
        Command::SetQueue { upcoming } => {
            let mut next = state.snapshot.clone();
            next.upcoming = upcoming;
            state.build_load_packet(&next)
        }
        Command::Enqueue { id, .. } => {
            let mut next = state.snapshot.clone();
            next.upcoming.push(QueuedTrack {
                uid: format!("sonora-{}", fastrand::u32(1..=u32::MAX)),
                ..QueuedTrack::new(id, true)
            });
            state.build_load_packet(&next)
        }
        Command::Released => None,
    }
}

fn track_to_media_info(track: &QueuedTrack, duration_ms: u64) -> Value {
    let item_id = if track.uid.is_empty() {
        format!("sonora-{}", track.id)
    } else {
        track.uid.clone()
    };
    let mut meta = serde_json::Map::new();
    meta.insert("title".to_owned(), json!(""));
    if duration_ms > 0 {
        meta.insert("duration".to_owned(), json!(duration_ms));
    }
    json!({
        "itemId": item_id,
        "mediaId": track.id,
        "mediaType": 0,
        "metadata": Value::Object(meta),
    })
}

/// TLS verifier for LAN TIDAL Connect receivers, whose device certificates are issued by TIDAL's
/// private device CA and do not match the receiver's LAN IP address.
#[derive(Debug)]
struct TidalDeviceCertVerifier;

impl ServerCertVerifier for TidalDeviceCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn permissive_tls_config() -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("cannot configure tls protocol versions for tidal connect controller")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TidalDeviceCertVerifier))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_start_loads_queue_and_answers_queue_item_requests() {
        let initial = Snapshot {
            track: Some(QueuedTrack {
                uid: "u1".to_owned(),
                ..QueuedTrack::new("111".to_owned(), false)
            }),
            upcoming: vec![QueuedTrack {
                uid: "u2".to_owned(),
                ..QueuedTrack::new("222".to_owned(), false)
            }],
            playing: true,
            position: Duration::from_secs(12),
            duration: Duration::from_secs(180),
            ..Snapshot::default()
        };
        let (tx, mut rx) = unbounded_channel();
        let mut state = SessionState::new("dev-1".to_owned(), Some(Arc::new(initial)));

        let load = handle_inbound(
            &mut state,
            &json!({ "command": "notifySessionStarted", "sessionId": "sid-1" }),
            &tx,
        )
        .expect("loadCloudQueue packet");
        assert_eq!(load["command"], "loadCloudQueue");
        assert_eq!(load["currentMediaInfo"]["mediaId"], "111");
        assert_eq!(load["autoplay"], true);

        let reply = handle_inbound(
            &mut state,
            &json!({ "command": "requestQueueItems", "queueRequestId": 7 }),
            &tx,
        )
        .expect("respondQueueItems packet");
        assert_eq!(reply["command"], "respondQueueItems");
        assert_eq!(reply["queueRequestId"], 7);
        assert_eq!(reply["mediaInfos"].as_array().unwrap().len(), 2);

        handle_inbound(
            &mut state,
            &json!({
                "command": "notifyPlayerStatusChanged",
                "playerState": "PLAYING",
                "progress": 15000,
                "duration": 180000
            }),
            &tx,
        );
        let Some(ControllerEvent::State { snapshot, .. }) = rx.try_recv().ok() else {
            panic!("expected state event");
        };
        assert!(snapshot.playing);
        assert_eq!(snapshot.position, Duration::from_millis(15_000));
    }
}
