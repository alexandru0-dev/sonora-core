//! TIDAL Connect receiver reimplementation (modeled after `tidal-connect-ng`).
//!
//! Advertises Sonora on the local network via mDNS (`_tidalconnect._tcp`), accepts secure
//! WebSocket connections from official TIDAL apps using a user-supplied device certificate PEM,
//! and translates TIDAL Connect session, queue, playback, and volume commands into Sonora's
//! [`music::connect::Connect`] channel.

mod controller;
mod device;
mod mdns;
mod queue;
mod server;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use music::connect::{
    Command, Connect, Device, DeviceKind, Elsewhere, Event, Invite, Mode, Naming, Repeat, Request,
    Roster, Shuffle, Snapshot, Start,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;

use self::controller::{Controller, ControllerEvent};
use self::device::{device_id, device_name};
use self::mdns::{DiscoveredReceiver, DiscoveryEvent, MdnsAdvertisement, MdnsBrowser};
use self::queue::{
    CloudError, NavReport, QueueItem, QueueServerInfo, QueueWindow, delete_cloud_active_before,
    fetch_cloud_window, put_cloud_repeat, put_cloud_shuffle, repeat_from_wire,
};
use self::server::{DEFAULT_PORT, ServerEvent, WssServer};

const RESULT_SUCCESS: i32 = 0;
const RESULT_NO_MORE_ITEMS: i32 = 1001;
const RESULT_ILLEGAL_STATE: i32 = 1002;
const RESULT_SUPERSEDED: i32 = 1003;
const RESULT_CANCELLED: i32 = 1004;
const RESULT_INVALID_ITEMS: i32 = 1097;
const ERROR_NO_SESSION: i32 = 1101;
const ERROR_INVALID_SESSION_ID: i32 = 1102;
const ERROR_QUEUE_NETWORK: i32 = 1011;
const ERROR_QUEUE_SERVER: i32 = 1012;

/// How often the receiver pushes playback progress while a TIDAL app is connected and playing.
const PROGRESS_TICK: Duration = Duration::from_secs(1);
/// Minimum volume delta that triggers a `notifyDeviceStatusChanged` broadcast.
const VOLUME_EPSILON: f32 = 0.005;
/// Commands allowed on a freshly opened socket before a session is started or resumed.
const NON_BLOCKING_COMMANDS: [&str; 4] = [
    "startSession",
    "resumeSession",
    "endSession",
    "notifySessionError",
];

/// Handle to the running TIDAL Connect worker, pairing its public [`Connect`] channel with an
/// internal quality feed from Tidal playback.
pub(crate) struct Handle {
    connect: Arc<Connect>,
    quality: UnboundedSender<(String, String)>,
}

impl Handle {
    pub(crate) fn connect(&self) -> Arc<Connect> {
        self.connect.clone()
    }

    /// Tells the receiver which Tidal `audioQuality` (e.g. `"HI_RES_LOSSLESS"`, `"LOSSLESS"`)
    /// is playing for `track_id`, so casting apps show the quality badge.
    pub(crate) fn report_quality(&self, track_id: &str, quality: String) {
        let _ = self.quality.send((track_id.to_owned(), quality));
    }
}

/// Starts the TIDAL Connect worker, idle until enabled and given a device certificate PEM.
pub(crate) fn open(http: reqwest::Client) -> Handle {
    let id = device_id();
    let (connect, requests, out) = Connect::new(id.clone());
    let (quality_tx, quality_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(Worker::new(id, http, out).run(requests, quality_rx));
    Handle {
        connect: Arc::new(connect.without_jams().with_certificate()),
        quality: quality_tx,
    }
}

/// Identity of the remote TIDAL app currently casting to Sonora, shown in the Devices menu
/// so the listener can release playback back to it from Sonora.
#[derive(Clone, Debug)]
struct RemoteController {
    id: String,
    /// When the controller is itself a TIDAL Connect receiver (e.g. another Sonora instance), its
    /// receiver device id so we don't list it twice alongside its mDNS entry.
    peer_id: Option<String>,
    name: String,
    kind: DeviceKind,
}

/// Active casting session shared by one or more connected TIDAL app sockets.
struct Session {
    id: String,
    credential: String,
    controller: RemoteController,
    sockets: Vec<u32>,
}

impl Session {
    fn new(credential: String, packet: &Value) -> Self {
        let id = fastrand::u32(1..=u32::MAX).to_string();
        let controller = parse_controller(&id, packet);
        Self {
            id,
            credential,
            controller,
            sockets: Vec::new(),
        }
    }

    fn bind(&mut self, socket_id: u32) {
        if !self.sockets.contains(&socket_id) {
            self.sockets.push(socket_id);
        }
    }

    fn unbind(&mut self, socket_id: u32) {
        self.sockets.retain(|&id| id != socket_id);
    }
}

fn parse_controller(session_id: &str, packet: &Value) -> RemoteController {
    let info = &packet["deviceInfo"];
    let name = info["name"]
        .as_str()
        .or_else(|| info["deviceName"].as_str())
        .or_else(|| packet["deviceName"].as_str())
        .or_else(|| packet["appName"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("TIDAL app")
        .to_owned();
    let lower = name.to_ascii_lowercase();
    let kind = if lower.contains("ipad") || lower.contains("tablet") {
        DeviceKind::Tablet
    } else if lower.contains("mac")
        || lower.contains("windows")
        || lower.contains("linux")
        || lower.contains("desktop")
        || lower.contains("sonora")
    {
        DeviceKind::Computer
    } else {
        DeviceKind::Phone
    };
    let peer_id = info["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    RemoteController {
        id: format!("tidal-controller:{session_id}"),
        peer_id,
        name,
        kind,
    }
}

/// Pending request awaiting a cloud or local queue window response.
struct PendingLoad {
    socket_id: u32,
    request_id: Option<i64>,
    window: QueueWindow,
    /// When set, the reason to broadcast via `notifyQueueItemsChanged` once the mutation lands.
    notify_reason: Option<&'static str>,
}

/// Result of an in-flight async cloud queue operation.
struct CloudLoadOutcome {
    window_id: u32,
    notify_reason: Option<&'static str>,
    result: std::result::Result<(Vec<QueueItem>, bool, bool), CloudError>,
}

type CloudLoadFuture = BoxFuture<'static, CloudLoadOutcome>;

struct Worker {
    device_id: String,
    http: reqwest::Client,
    out: UnboundedSender<Event>,
    mode: Mode,
    name: String,
    cert_path: Option<PathBuf>,
    server: Option<WssServer>,
    server_events: Option<UnboundedReceiver<ServerEvent>>,
    mdns: Option<MdnsAdvertisement>,
    /// Sockets that have opened but not yet joined/resumed a session.
    blocking_sockets: HashSet<u32>,
    /// All currently connected socket IDs.
    connected_sockets: HashSet<u32>,
    session: Option<Session>,
    /// Cloud queue server info from the casting app (`None` for local queues).
    queue_server: Option<QueueServerInfo>,
    active_window: Option<QueueWindow>,
    pending_load: Option<PendingLoad>,
    cloud_load: Option<CloudLoadFuture>,
    reload_on_server_info: bool,
    /// Latest local playback snapshot reported by Sonora.
    now: Option<Arc<Snapshot>>,
    /// Volume and mute state reported to TIDAL apps.
    volume: f32,
    muted: bool,
    /// Last published track id/uid so we know when to emit `notifyMediaChanged`.
    last_media_key: Option<(String, String)>,
    /// Last `notifyPlayerStatusChanged` state string.
    last_player_state: String,
    /// Tidal `audioQuality` strings reported by playback, keyed by track `media_id`.
    qualities: HashMap<String, String>,
    /// Last progress tick instant.
    next_tick: Option<Instant>,
    /// mDNS browser discovering remote TIDAL Connect receivers on the LAN.
    browser: Option<MdnsBrowser>,
    discovery_rx: Option<UnboundedReceiver<DiscoveryEvent>>,
    /// Remote TIDAL Connect receivers discovered via mDNS, keyed by receiver device id.
    discovered: HashMap<String, DiscoveredReceiver>,
    /// Active outbound WSS controller session to a remote receiver.
    controller: Option<Controller>,
    controller_tx: UnboundedSender<ControllerEvent>,
    controller_rx: UnboundedReceiver<ControllerEvent>,
    /// Playback state observed on the remote receiver we are currently controlling.
    elsewhere: Option<Elsewhere>,
}

impl Worker {
    fn new(device_id: String, http: reqwest::Client, out: UnboundedSender<Event>) -> Self {
        let (controller_tx, controller_rx) = unbounded_channel();
        Self {
            device_id,
            http,
            out,
            mode: Mode::Off,
            name: device_name(&Naming::default()),
            cert_path: None,
            server: None,
            server_events: None,
            mdns: None,
            blocking_sockets: HashSet::new(),
            connected_sockets: HashSet::new(),
            session: None,
            queue_server: None,
            active_window: None,
            pending_load: None,
            cloud_load: None,
            reload_on_server_info: false,
            now: None,
            volume: 1.0,
            muted: false,
            last_media_key: None,
            last_player_state: "IDLE".to_owned(),
            qualities: HashMap::new(),
            next_tick: None,
            browser: None,
            discovery_rx: None,
            discovered: HashMap::new(),
            controller: None,
            controller_tx,
            controller_rx,
            elsewhere: None,
        }
    }

    async fn run(
        mut self,
        mut requests: UnboundedReceiver<Request>,
        mut quality_rx: UnboundedReceiver<(String, String)>,
    ) {
        loop {
            tokio::select! {
                req = requests.recv() => {
                    let Some(req) = req else { break };
                    self.handle_request(req).await;
                }
                report = quality_rx.recv() => {
                    if let Some((track_id, quality)) = report {
                        self.on_quality_reported(track_id, quality);
                    }
                }
                ev = recv_server_event(self.server_events.as_mut()) => {
                    match ev {
                        Some(event) => self.handle_server_event(event),
                        None => self.stop_receiver(),
                    }
                }
                disc = recv_discovery(self.discovery_rx.as_mut()) => {
                    match disc {
                        Some(event) => self.handle_discovery_event(event),
                        None => self.stop_browsing(),
                    }
                }
                ctrl = self.controller_rx.recv() => {
                    if let Some(event) = ctrl {
                        self.handle_controller_event(event);
                    }
                }
                outcome = poll_cloud_load(self.cloud_load.as_mut()) => {
                    self.cloud_load = None;
                    self.finish_cloud_load(outcome);
                }
                () = wait_until(self.next_tick) => {
                    self.on_progress_tick();
                }
            }
        }
        self.stop_controller();
        self.stop_browsing();
        self.stop_receiver();
    }

    async fn handle_request(&mut self, request: Request) {
        match request {
            Request::Mode(mode) => {
                if self.mode == mode {
                    return;
                }
                self.mode = mode;
                if mode == Mode::Off {
                    self.stop_controller();
                    self.stop_browsing();
                    self.stop_receiver();
                    self.out.send(Event::Roster(Roster::default())).ok();
                } else {
                    self.start_browsing();
                    if mode == Mode::Publish {
                        self.start_receiver().await;
                    } else {
                        self.stop_receiver();
                    }
                }
            }
            Request::Rename(naming) => {
                let name = device_name(&naming);
                if self.name != name {
                    self.name = name;
                    if let Some(mdns) = self.mdns.as_mut()
                        && let Err(error) = mdns.rename(self.name.clone())
                    {
                        log::warn!("tidal: connect: cannot rename mdns service: {error:#}");
                    }
                }
            }
            Request::Certificate(path) => {
                if self.cert_path == path {
                    return;
                }
                self.cert_path = path;
                if self.mode == Mode::Publish {
                    self.stop_receiver();
                    self.start_receiver().await;
                }
            }
            Request::Publish(snapshot) => self.on_publish(snapshot),
            Request::Transfer(device) => self.transfer(&device).await,
            Request::Control(device, command) => self.control(&device, command).await,
            Request::Peek(_) => {
                self.out.send(Event::Invite(None::<Invite>)).ok();
            }
            Request::Join(_) | Request::Start => {
                self.out.send(Event::JamFailed).ok();
            }
            Request::Leave => {
                self.out.send(Event::LeaveFailed).ok();
            }
            Request::Jump { .. } | Request::Kick(_) => {}
        }
    }

    fn start_browsing(&mut self) {
        if self.browser.is_some() {
            return;
        }
        let (tx, rx) = unbounded_channel();
        match MdnsBrowser::start(self.device_id.clone(), tx) {
            Ok(browser) => {
                self.browser = Some(browser);
                self.discovery_rx = Some(rx);
            }
            Err(error) => {
                log::warn!("tidal: connect: cannot start mdns browser: {error:#}");
            }
        }
    }

    fn stop_browsing(&mut self) {
        self.browser = None;
        self.discovery_rx = None;
        if !self.discovered.is_empty() {
            self.discovered.clear();
            self.emit_roster();
        }
    }

    fn stop_controller(&mut self) {
        if let Some(ctrl) = self.controller.take() {
            ctrl.end();
        }
        if self.elsewhere.take().is_some() {
            self.emit_roster();
        }
    }

    fn handle_discovery_event(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Found(found) => {
                let changed = self.discovered.get(&found.id) != Some(&found);
                if changed {
                    log::info!(
                        "tidal: connect: discovered receiver \"{}\" ({}) at {}:{}",
                        found.name,
                        found.id,
                        found.addr,
                        found.port
                    );
                    self.discovered.insert(found.id.clone(), found);
                    self.emit_roster();
                }
            }
            DiscoveryEvent::Removed(fullname) => {
                let before = self.discovered.len();
                self.discovered.retain(|_, item| item.fullname != fullname);
                if self.discovered.len() != before {
                    self.emit_roster();
                }
            }
        }
    }

    fn handle_controller_event(&mut self, event: ControllerEvent) {
        match event {
            ControllerEvent::State {
                device_id,
                volume,
                snapshot,
            } => {
                if self
                    .controller
                    .as_ref()
                    .is_none_or(|ctrl| ctrl.device_id() != device_id)
                {
                    return;
                }
                let name = self
                    .discovered
                    .get(&device_id)
                    .map(|d| d.name.clone())
                    .or_else(|| self.elsewhere.as_ref().map(|e| e.device.name.clone()))
                    .unwrap_or_else(|| "TIDAL Connect".to_owned());
                self.elsewhere = Some(Elsewhere {
                    device: Device {
                        id: device_id,
                        name,
                        kind: DeviceKind::Speaker,
                        volume,
                    },
                    ours: false,
                    state: snapshot,
                });
                self.emit_roster();
            }
            ControllerEvent::Closed { device_id } => {
                if self
                    .controller
                    .as_ref()
                    .is_some_and(|ctrl| ctrl.device_id() == device_id)
                {
                    self.controller = None;
                }
                if self
                    .elsewhere
                    .as_ref()
                    .is_some_and(|e| e.device.id == device_id)
                {
                    self.elsewhere = None;
                    self.emit_roster();
                }
            }
        }
    }

    fn emit_roster(&self) {
        let mut devices: Vec<Device> = self
            .discovered
            .values()
            .map(|found| {
                let volume = self
                    .elsewhere
                    .as_ref()
                    .filter(|e| e.device.id == found.id)
                    .map_or(1.0, |e| e.device.volume);
                Device {
                    id: found.id.clone(),
                    name: found.name.clone(),
                    kind: DeviceKind::Speaker,
                    volume,
                }
            })
            .collect();
        if let Some(session) = self.session.as_ref()
            && !session.sockets.is_empty()
            && !session
                .controller
                .peer_id
                .as_deref()
                .is_some_and(|id| self.discovered.contains_key(id))
        {
            devices.push(Device {
                id: session.controller.id.clone(),
                name: session.controller.name.clone(),
                kind: session.controller.kind,
                volume: self.volume,
            });
        }
        devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        self.out
            .send(Event::Roster(Roster {
                devices,
                elsewhere: self.elsewhere.clone(),
            }))
            .ok();
    }

    async fn transfer(&mut self, device: &str) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.controller.id == device)
        {
            if let Some(session) = self.session.take() {
                self.clear_queue();
                for sock in session.sockets {
                    self.notify_ended_and_close(sock, &session.id, false);
                }
            }
            self.out.send(Event::Command(Command::Pause)).ok();
            self.refresh_tick();
            self.emit_roster();
            return;
        }
        if device == self.device_id {
            let taken = self.elsewhere.take();
            if let Some(ctrl) = self.controller.take() {
                ctrl.end();
            }
            self.emit_roster();
            if let Some(elsewhere) = taken
                && elsewhere.state.track.is_some()
            {
                self.out
                    .send(Event::Command(Command::Start(Start {
                        state: elsewhere.state,
                        preserve_queue: true,
                        restart: true,
                    })))
                    .ok();
            }
            return;
        }

        let Some(target) = self.discovered.get(device).cloned() else {
            self.out.send(Event::TransferFailed(device.to_owned())).ok();
            return;
        };

        let from_local = self.now.is_some();
        let initial = self
            .now
            .clone()
            .or_else(|| self.elsewhere.as_ref().map(|e| e.state.clone()));

        if let Some(ctrl) = self.controller.as_ref()
            && ctrl.device_id() == device
        {
            if let Some(snap) = initial {
                ctrl.load(snap);
            }
            if from_local {
                self.out.send(Event::Command(Command::Released)).ok();
            }
            return;
        }

        let previous = self.controller.take();
        match Controller::connect(
            target.clone(),
            self.device_id.clone(),
            self.name.clone(),
            initial.clone(),
            self.controller_tx.clone(),
        )
        .await
        {
            Ok(ctrl) => {
                if let Some(old) = previous {
                    old.end();
                }
                self.controller = Some(ctrl);
                self.elsewhere = Some(Elsewhere {
                    device: Device {
                        id: target.id,
                        name: target.name,
                        kind: DeviceKind::Speaker,
                        volume: 1.0,
                    },
                    ours: false,
                    state: initial.unwrap_or_else(|| Arc::new(Snapshot::default())),
                });
                self.emit_roster();
                if from_local {
                    self.out.send(Event::Command(Command::Released)).ok();
                }
            }
            Err(error) => {
                log::warn!(
                    "tidal: connect: cannot transfer to {}: {error:#}",
                    target.name
                );
                self.controller = previous;
                self.out.send(Event::TransferFailed(device.to_owned())).ok();
            }
        }
    }

    async fn control(&mut self, device: &str, command: Command) {
        if let Some(ctrl) = self.controller.as_ref()
            && ctrl.device_id() == device
        {
            ctrl.send_command(command);
            return;
        }
        if let Command::Start(start) = command
            && let Some(target) = self.discovered.get(device).cloned()
        {
            let previous = self.controller.take();
            match Controller::connect(
                target.clone(),
                self.device_id.clone(),
                self.name.clone(),
                Some(start.state.clone()),
                self.controller_tx.clone(),
            )
            .await
            {
                Ok(ctrl) => {
                    if let Some(old) = previous {
                        old.end();
                    }
                    self.controller = Some(ctrl);
                    self.elsewhere = Some(Elsewhere {
                        device: Device {
                            id: target.id,
                            name: target.name,
                            kind: DeviceKind::Speaker,
                            volume: 1.0,
                        },
                        ours: false,
                        state: start.state,
                    });
                    self.emit_roster();
                }
                Err(error) => {
                    log::warn!("tidal: connect: cannot start on {}: {error:#}", target.name);
                    self.controller = previous;
                    self.out.send(Event::TransferFailed(device.to_owned())).ok();
                }
            }
        }
    }

    async fn start_receiver(&mut self) {
        if self.server.is_some() {
            return;
        }
        let cert_path = self
            .cert_path
            .clone()
            .or_else(|| std::env::var_os("TIDAL_CONNECT_CERTIFICATE").map(PathBuf::from));
        let Some(cert_path) = cert_path else {
            log::info!(
                "tidal: connect: no device certificate configured; choose a PEM file in Settings to advertise"
            );
            return;
        };

        let (server, events) = match WssServer::start(&cert_path, DEFAULT_PORT).await {
            Ok(started) => started,
            Err(error) => {
                log::warn!("tidal: connect: cannot start wss server: {error:#}");
                return;
            }
        };
        let port = server.port();
        let mdns = match MdnsAdvertisement::start(self.device_id.clone(), port, self.name.clone()) {
            Ok(mdns) => mdns,
            Err(error) => {
                log::warn!("tidal: connect: cannot advertise over mdns: {error:#}");
                return;
            }
        };
        self.server = Some(server);
        self.server_events = Some(events);
        self.mdns = Some(mdns);
    }

    fn stop_receiver(&mut self) {
        self.mdns = None;
        self.server = None;
        self.server_events = None;
        self.blocking_sockets.clear();
        self.connected_sockets.clear();
        self.session = None;
        self.clear_queue();
        self.next_tick = None;
    }

    fn clear_queue(&mut self) {
        self.queue_server = None;
        self.active_window = None;
        self.pending_load = None;
        self.cloud_load = None;
        self.reload_on_server_info = false;
        self.last_media_key = None;
        self.last_player_state = "IDLE".to_owned();
    }

    // --- WebSocket server events -----------------------------------------------------------

    fn handle_server_event(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::Open(socket_id) => {
                self.connected_sockets.insert(socket_id);
                self.blocking_sockets.insert(socket_id);
            }
            ServerEvent::Close {
                socket_id,
                server_initiated,
            } => {
                self.connected_sockets.remove(&socket_id);
                self.blocking_sockets.remove(&socket_id);
                if !server_initiated && let Some(session) = self.session.as_mut() {
                    session.unbind(socket_id);
                }
                self.refresh_tick();
                self.emit_roster();
            }
            ServerEvent::Packet(socket_id, packet) => {
                let command = packet["command"].as_str().unwrap_or_default();
                if self.is_blocked(socket_id, command) {
                    log::debug!("tidal: connect: blocking {socket_id}:{command}");
                    return;
                }
                log::debug!("tidal: connect: received {socket_id}:{command}");
                self.dispatch_command(socket_id, command, &packet);
            }
        }
    }

    fn is_blocked(&self, socket_id: u32, command: &str) -> bool {
        self.blocking_sockets.contains(&socket_id) && !NON_BLOCKING_COMMANDS.contains(&command)
    }

    fn dispatch_command(&mut self, socket_id: u32, command: &str, packet: &Value) {
        match command {
            "startSession" => self.cmd_start_session(socket_id, packet),
            "resumeSession" => self.cmd_resume_session(socket_id, packet),
            "endSession" => self.cmd_end_session(socket_id, packet),
            "loadCloudQueue" | "loadLocalQueue" => self.cmd_load_queue(socket_id, packet),
            "respondQueueItems" => self.cmd_respond_queue_items(socket_id, packet),
            "next" => self.cmd_navigate(socket_id, packet, true),
            "previous" => self.cmd_navigate(socket_id, packet, false),
            "selectQueueItem" => self.cmd_select_queue_item(socket_id, packet),
            "refreshQueue" => self.cmd_refresh_queue(socket_id, packet),
            "setRepeatMode" => self.cmd_set_repeat_mode(socket_id, packet),
            "setShuffle" => self.cmd_set_shuffle(socket_id, packet),
            "updateServerInfo" => self.cmd_update_server_info(socket_id, packet),
            "play" => self.cmd_play(socket_id, packet),
            "pause" => self.cmd_pause(socket_id, packet),
            "stop" => self.cmd_stop(socket_id, packet),
            "seek" => self.cmd_seek(socket_id, packet),
            "setVolume" => self.cmd_set_volume(socket_id, packet),
            "setMute" => self.cmd_set_mute(socket_id, packet),
            "loadMedia" => {}
            other => {
                log::debug!("tidal: connect: ignoring unknown command \"{other}\"");
            }
        }
    }

    // --- Session commands ------------------------------------------------------------------

    fn cmd_start_session(&mut self, socket_id: u32, packet: &Value) {
        // If this instance is currently casting to another receiver, stop that session so two
        // receivers don't keep playing at once when a controller takes over here.
        if self.controller.is_some() {
            self.stop_controller();
        }
        let credential = packet["sessionCredential"].as_str().unwrap_or_default();
        if let Some(session) = self.session.as_mut() {
            if session.credential == credential {
                // Join existing session.
                session.bind(socket_id);
                let sid = session.id.clone();
                self.blocking_sockets.remove(&socket_id);
                self.send_unicast(
                    socket_id,
                    &json!({
                        "command": "notifySessionStarted",
                        "sessionId": sid,
                        "joined": true,
                    }),
                );
                self.send_status_snapshot(Some(socket_id));
                self.refresh_tick();
                return;
            }
            // Switch session: end previous sockets and purge queue.
            let old_sid = session.id.clone();
            let old_sockets = session.sockets.clone();
            self.clear_queue();
            for old in old_sockets {
                self.notify_ended_and_close(old, &old_sid, false);
            }
        }

        log::debug!(
            "tidal: connect: startSession deviceInfo={}",
            packet["deviceInfo"]
        );
        let mut session = Session::new(credential.to_owned(), packet);
        session.bind(socket_id);
        let sid = session.id.clone();
        self.session = Some(session);
        self.blocking_sockets.remove(&socket_id);
        self.send_unicast(
            socket_id,
            &json!({
                "command": "notifySessionStarted",
                "sessionId": sid,
                "joined": false,
            }),
        );
        self.send_device_status(Some(socket_id));
        self.refresh_tick();
        self.emit_roster();
    }

    fn cmd_resume_session(&mut self, socket_id: u32, packet: &Value) {
        let wanted = packet["sessionId"].as_str().unwrap_or_default();
        let Some(session) = self.session.as_mut() else {
            self.notify_session_error(socket_id, "resumeSession", ERROR_NO_SESSION);
            return;
        };
        if session.id != wanted {
            self.notify_session_error(socket_id, "resumeSession", ERROR_INVALID_SESSION_ID);
            return;
        }
        session.bind(socket_id);
        let sid = session.id.clone();
        self.blocking_sockets.remove(&socket_id);
        self.send_unicast(
            socket_id,
            &json!({
                "command": "notifySessionResumed",
                "sessionId": sid,
            }),
        );
        self.send_status_snapshot(Some(socket_id));
        self.refresh_tick();
        self.emit_roster();
    }

    fn cmd_end_session(&mut self, socket_id: u32, packet: &Value) {
        let wanted = packet["sessionId"].as_str().unwrap_or_default();
        let stop_casting = packet["stopCasting"].as_bool().unwrap_or(false);
        let Some(session) = self.session.as_mut() else {
            self.notify_session_error(socket_id, "endSession", ERROR_NO_SESSION);
            return;
        };
        if session.id != wanted {
            self.notify_session_error(socket_id, "endSession", ERROR_INVALID_SESSION_ID);
            return;
        }
        if !stop_casting {
            session.unbind(socket_id);
            let sid = session.id.clone();
            self.notify_ended_and_close(socket_id, &sid, true);
            self.refresh_tick();
            self.emit_roster();
            return;
        }
        let sid = session.id.clone();
        let sockets = session.sockets.clone();
        self.session = None;
        self.clear_queue();
        self.out.send(Event::Command(Command::Pause)).ok();
        for sock in sockets {
            self.notify_ended_and_close(sock, &sid, false);
        }
        self.refresh_tick();
        self.emit_roster();
    }

    // --- Queue commands --------------------------------------------------------------------

    fn cmd_load_queue(&mut self, socket_id: u32, packet: &Value) {
        self.cancel_pending_load(RESULT_CANCELLED);
        self.active_window = None;
        self.reload_on_server_info = false;

        let current = QueueItem::from_local(&packet["currentMediaInfo"]);
        let position_ms = packet["position"].as_u64().unwrap_or(0);
        let autoplay = packet["autoplay"].as_bool().unwrap_or(false);

        let info = &packet["queueInfo"];
        let queue_id = info["queueId"].as_str().unwrap_or_default().to_owned();
        let repeat = repeat_from_wire(info["repeatMode"].as_str().unwrap_or("OFF"));
        let shuffled = info["shuffled"].as_bool().unwrap_or(false);
        let max_before = info["maxBeforeSize"]
            .as_u64()
            .map_or(queue::MAX_WINDOW_SIZE, |v| v as usize);
        let max_after = info["maxAfterSize"]
            .as_u64()
            .map_or(queue::MAX_WINDOW_SIZE, |v| v as usize);

        let window = QueueWindow::new(
            queue_id,
            repeat,
            shuffled,
            max_before,
            max_after,
            current.clone(),
        );

        if !packet["queueServerInfo"].is_null() {
            self.queue_server = Some(QueueServerInfo::from_json(&packet["queueServerInfo"]));
        } else {
            self.queue_server = None;
        }

        // Start playback of the current track immediately in Sonora.
        self.start_in_sonora(&current, position_ms, autoplay, repeat, shuffled);

        // Broadcast initial queue, media, and player status to TIDAL apps.
        self.notify_queue_items_changed(&window, "REPEAT_MODE_CHANGED", None);
        self.notify_queue_items_changed(&window, "SHUFFLE_CHANGED", None);
        self.notify_queue_changed(&window, None);
        self.notify_media_changed(&current);
        let initial_state = match autoplay {
            true => "BUFFERING",
            false => "PAUSED",
        };
        self.last_player_state = initial_state.to_owned();
        self.send_multicast(
            &json!({
                "command": "notifyPlayerStatusChanged",
                "playerState": initial_state,
                "progress": position_ms,
                "duration": current.duration_ms,
            }),
            None,
        );

        let request_id = packet["requestId"].as_i64();
        self.begin_window_load(socket_id, request_id, window, None);
    }

    fn cmd_respond_queue_items(&mut self, socket_id: u32, packet: &Value) {
        let Some(mut pending) = self.pending_load.take() else {
            self.send_request_result(
                socket_id,
                packet["requestId"].as_i64(),
                RESULT_ILLEGAL_STATE,
            );
            return;
        };
        let queue_req_id = packet["queueRequestId"].as_u64().unwrap_or(0) as u32;
        if queue_req_id != pending.window.id {
            self.pending_load = Some(pending);
            self.send_request_result(socket_id, packet["requestId"].as_i64(), RESULT_CANCELLED);
            return;
        }
        let Some(arr) = packet["mediaInfos"].as_array() else {
            self.pending_load = Some(pending);
            self.send_request_result(
                socket_id,
                packet["requestId"].as_i64(),
                RESULT_INVALID_ITEMS,
            );
            return;
        };
        let items: Vec<QueueItem> = arr.iter().map(QueueItem::from_local).collect();
        let has_begin = packet["hasBegin"].as_bool().unwrap_or(false);
        let has_end = packet["hasEnd"].as_bool().unwrap_or(false);
        self.send_request_result(socket_id, packet["requestId"].as_i64(), RESULT_SUCCESS);
        if pending.window.store_items(items, has_begin, has_end) {
            self.apply_loaded_window(pending);
        } else if let Some(req_id) = pending.request_id {
            self.send_request_result(pending.socket_id, Some(req_id), RESULT_INVALID_ITEMS);
        }
    }

    fn cmd_navigate(&mut self, socket_id: u32, packet: &Value, forward: bool) {
        let req_id = packet["requestId"].as_i64();
        let (queue_id, target, report, deleted) = {
            let Some(window) = self.active_window.as_mut() else {
                self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
                return;
            };
            let (target, report, deleted) = match forward {
                true => window.next(),
                false => {
                    let (item, rep) = window.previous();
                    (item, rep, false)
                }
            };
            (window.queue_id.clone(), target, report, deleted)
        };
        if deleted && let Some(item) = target.as_ref() {
            self.spawn_delete_active(&queue_id, &item.item_id);
        }
        if let Some(item) = target {
            self.last_media_key = Some((item.item_id.clone(), item.media_id.clone()));
            self.notify_media_changed(&item);
            let cmd = match forward {
                true => Command::Next,
                false => Command::Previous,
            };
            self.out.send(Event::Command(cmd)).ok();
        }
        let code = match report {
            NavReport::Ok | NavReport::OkPrefetch => RESULT_SUCCESS,
            NavReport::Begin | NavReport::End => RESULT_NO_MORE_ITEMS,
            NavReport::NotLoaded | NavReport::Exhausted => RESULT_ILLEGAL_STATE,
        };
        self.send_request_result(socket_id, req_id, code);
        if report == NavReport::OkPrefetch
            && let Some(window) = self.active_window.as_ref()
        {
            let next_win = window.next_window(window.current.clone());
            self.begin_window_load(socket_id, None, next_win, None);
        }
    }

    fn cmd_select_queue_item(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.active_window.is_none() && self.pending_load.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        let media = QueueItem::from_local(&packet["mediaInfo"]);
        let item_id = media.item_id.clone();

        let selected_hit = self.active_window.as_mut().and_then(|window| {
            let (selected, report, deleted) = window.select(&item_id);
            let item = selected?;
            let next_win =
                (report == NavReport::OkPrefetch).then(|| window.next_window(item.clone()));
            Some((window.queue_id.clone(), item, deleted, next_win))
        });
        if let Some((queue_id, item, deleted, next_win)) = selected_hit {
            if deleted {
                self.spawn_delete_active(&queue_id, &item.item_id);
            }
            self.last_media_key = Some((item.item_id.clone(), item.media_id.clone()));
            self.notify_media_changed(&item);
            self.out
                .send(Event::Command(Command::SelectQueue(item.item_id)))
                .ok();
            self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
            if let Some(next_win) = next_win {
                self.begin_window_load(socket_id, None, next_win, None);
            }
            return;
        }

        // Selected item is outside the loaded window: start it directly and reload around it.
        let (repeat, shuffled) = self
            .current_window()
            .map_or((Repeat::Off, false), |w| (w.repeat, w.shuffled));
        let playing = self.now.as_ref().is_none_or(|s| s.playing);
        self.start_in_sonora(&media, 0, playing, repeat, shuffled);
        self.notify_media_changed(&media);

        if let Some(base) = self.current_window().cloned() {
            self.cancel_pending_load(RESULT_SUPERSEDED);
            self.active_window = None;
            let next_win = base.next_window(media);
            self.begin_window_load(socket_id, req_id, next_win, None);
        } else {
            self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
        }
    }

    fn cmd_refresh_queue(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        let Some(base) = self.current_window().cloned() else {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        };
        self.cancel_pending_load(RESULT_SUPERSEDED);
        self.active_window = None;
        let next_win = base.next_window(base.current.clone());
        self.notify_queue_items_changed(&next_win, "REFRESH_REQUESTED", Some(socket_id));
        self.begin_window_load(socket_id, req_id, next_win, None);
    }

    fn cmd_set_repeat_mode(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        let Some(base) = self.current_window().cloned() else {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        };
        let mode = repeat_from_wire(packet["repeatMode"].as_str().unwrap_or("OFF"));
        self.out.send(Event::Command(Command::Repeat(mode))).ok();
        if self.active_window.is_some() && base.repeat == mode {
            self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
            return;
        }
        self.cancel_pending_load(RESULT_SUPERSEDED);
        self.active_window = None;
        let mut next_win = base.next_window(base.current.clone());
        next_win.repeat = mode;
        if let Some(server) = self.queue_server.clone() {
            let http = self.http.clone();
            let win_clone = next_win.clone();
            self.pending_load = Some(PendingLoad {
                socket_id,
                request_id: req_id,
                window: next_win,
                notify_reason: Some("REPEAT_MODE_CHANGED"),
            });
            self.cloud_load = Some(Box::pin(async move {
                let result = match put_cloud_repeat(&http, &server, &win_clone.queue_id, mode).await
                {
                    Ok(()) => fetch_cloud_window(&http, &server, &win_clone).await,
                    Err(err) => Err(err),
                };
                CloudLoadOutcome {
                    window_id: win_clone.id,
                    notify_reason: Some("REPEAT_MODE_CHANGED"),
                    result,
                }
            }));
        } else {
            self.notify_queue_items_changed(&next_win, "REPEAT_MODE_CHANGED", None);
            self.begin_window_load(socket_id, req_id, next_win, None);
        }
    }

    fn cmd_set_shuffle(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        let Some(base) = self.current_window().cloned() else {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        };
        let shuffle = packet["shuffle"].as_bool().unwrap_or(false);
        self.out
            .send(Event::Command(Command::Shuffle(Shuffle::from(shuffle))))
            .ok();
        if self.active_window.is_some() && base.shuffled == shuffle {
            self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
            return;
        }
        self.cancel_pending_load(RESULT_SUPERSEDED);
        self.active_window = None;
        let mut next_win = base.next_window(base.current.clone());
        next_win.shuffled = shuffle;
        if let Some(server) = self.queue_server.clone() {
            let http = self.http.clone();
            let win_clone = next_win.clone();
            self.pending_load = Some(PendingLoad {
                socket_id,
                request_id: req_id,
                window: next_win,
                notify_reason: Some("SHUFFLE_CHANGED"),
            });
            self.cloud_load = Some(Box::pin(async move {
                let result =
                    match put_cloud_shuffle(&http, &server, &win_clone.queue_id, shuffle).await {
                        Ok(()) => fetch_cloud_window(&http, &server, &win_clone).await,
                        Err(err) => Err(err),
                    };
                CloudLoadOutcome {
                    window_id: win_clone.id,
                    notify_reason: Some("SHUFFLE_CHANGED"),
                    result,
                }
            }));
        } else {
            self.notify_queue_items_changed(&next_win, "SHUFFLE_CHANGED", None);
            self.begin_window_load(socket_id, req_id, next_win, None);
        }
    }

    fn cmd_update_server_info(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.active_window.is_none() && self.pending_load.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        if !packet["queueServerInfo"].is_null() {
            self.queue_server = Some(QueueServerInfo::from_json(&packet["queueServerInfo"]));
            if self.reload_on_server_info
                && let Some(pending) = self.pending_load.take()
            {
                self.reload_on_server_info = false;
                self.begin_window_load(
                    pending.socket_id,
                    pending.request_id,
                    pending.window,
                    pending.notify_reason,
                );
            }
        }
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    // --- Playback & volume commands --------------------------------------------------------

    fn cmd_play(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.session.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        self.out.send(Event::Command(Command::Play)).ok();
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    fn cmd_pause(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.session.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        self.out.send(Event::Command(Command::Pause)).ok();
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    fn cmd_stop(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.session.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        self.out.send(Event::Command(Command::Pause)).ok();
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    fn cmd_seek(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        if self.session.is_none() {
            self.send_request_result(socket_id, req_id, RESULT_ILLEGAL_STATE);
            return;
        }
        let pos_ms = packet["position"].as_u64().unwrap_or(0);
        self.out
            .send(Event::Command(Command::Seek(Duration::from_millis(pos_ms))))
            .ok();
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    fn cmd_set_volume(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        let level = (packet["level"].as_f64().unwrap_or(self.volume as f64) as f32).clamp(0.0, 1.0);
        self.volume = level;
        if self.muted && level > 0.0 {
            self.muted = false;
        }
        self.out.send(Event::Command(Command::Volume(level))).ok();
        if self.session.is_some() {
            self.send_device_status(Some(socket_id));
        }
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    fn cmd_set_mute(&mut self, socket_id: u32, packet: &Value) {
        let req_id = packet["requestId"].as_i64();
        self.muted = packet["mute"].as_bool().unwrap_or(false);
        let applied = match self.muted {
            true => 0.0,
            false => self.volume,
        };
        self.out.send(Event::Command(Command::Volume(applied))).ok();
        if self.session.is_some() {
            self.send_device_status(Some(socket_id));
        }
        self.send_request_result(socket_id, req_id, RESULT_SUCCESS);
    }

    // --- Queue loading helpers -------------------------------------------------------------

    fn begin_window_load(
        &mut self,
        socket_id: u32,
        request_id: Option<i64>,
        window: QueueWindow,
        notify_reason: Option<&'static str>,
    ) {
        if let Some(server) = self.queue_server.clone() {
            let http = self.http.clone();
            let win_clone = window.clone();
            self.pending_load = Some(PendingLoad {
                socket_id,
                request_id,
                window,
                notify_reason,
            });
            self.cloud_load = Some(Box::pin(async move {
                let result = fetch_cloud_window(&http, &server, &win_clone).await;
                CloudLoadOutcome {
                    window_id: win_clone.id,
                    notify_reason,
                    result,
                }
            }));
        } else {
            let req = json!({
                "command": "requestQueueItems",
                "queueRequestId": window.id,
                "queueId": window.queue_id,
                "itemId": window.current.item_id,
                "beforeSize": window.max_before,
                "afterSize": window.max_after,
            });
            self.pending_load = Some(PendingLoad {
                socket_id,
                request_id,
                window,
                notify_reason,
            });
            self.send_unicast(socket_id, &req);
        }
    }

    fn finish_cloud_load(&mut self, outcome: CloudLoadOutcome) {
        let Some(mut pending) = self.pending_load.take() else {
            return;
        };
        if pending.window.id != outcome.window_id {
            self.pending_load = Some(pending);
            return;
        }
        match outcome.result {
            Ok((items, has_begin, has_end)) => {
                if let Some(reason) = outcome.notify_reason {
                    self.notify_queue_items_changed(&pending.window, reason, None);
                }
                if pending.window.store_items(items, has_begin, has_end) {
                    self.apply_loaded_window(pending);
                } else {
                    self.notify_queue_server_error(false, 0, "active item not found in window");
                }
            }
            Err(CloudError::RefreshToken { status, body }) => {
                self.reload_on_server_info = true;
                let requester = pending.socket_id;
                self.pending_load = Some(pending);
                self.notify_queue_server_error_to(Some(requester), status, &body);
            }
            Err(CloudError::Fatal { status, body }) => {
                if let Some(req_id) = pending.request_id {
                    self.send_request_result(pending.socket_id, Some(req_id), RESULT_CANCELLED);
                }
                self.notify_queue_server_error(false, status, &body);
            }
        }
    }

    fn apply_loaded_window(&mut self, pending: PendingLoad) {
        let (_, _, upcoming) = pending.window.to_queued_tracks();
        if let Some(req_id) = pending.request_id {
            self.send_request_result(pending.socket_id, Some(req_id), RESULT_SUCCESS);
        }
        self.active_window = Some(pending.window);
        if !upcoming.is_empty() {
            self.out
                .send(Event::Command(Command::SetQueue { upcoming }))
                .ok();
        }
    }

    fn cancel_pending_load(&mut self, result_code: i32) {
        self.cloud_load = None;
        if let Some(pending) = self.pending_load.take()
            && let Some(req_id) = pending.request_id
        {
            self.send_request_result(pending.socket_id, Some(req_id), result_code);
        }
    }

    fn spawn_delete_active(&self, queue_id: &str, item_id: &str) {
        let Some(server) = self.queue_server.clone() else {
            return;
        };
        let http = self.http.clone();
        let queue_id = queue_id.to_owned();
        let item_id = item_id.to_owned();
        tokio::spawn(async move {
            let _ = delete_cloud_active_before(&http, &server, &queue_id, &item_id).await;
        });
    }

    // --- Sonora playback bridge ------------------------------------------------------------

    fn start_in_sonora(
        &mut self,
        current: &QueueItem,
        position_ms: u64,
        autoplay: bool,
        repeat: Repeat,
        shuffled: bool,
    ) {
        if current.media_id.is_empty() {
            return;
        }
        self.last_media_key = Some((current.item_id.clone(), current.media_id.clone()));
        let snapshot = Snapshot {
            track: Some(current.to_queued_track()),
            previous: Vec::new(),
            upcoming: Vec::new(),
            context: None,
            index: None,
            playing: autoplay,
            position: Duration::from_millis(position_ms),
            duration: Duration::from_millis(current.duration_ms),
            volume: self.volume,
            shuffle: Some(Shuffle::from(shuffled)),
            repeat: Some(repeat),
            stamp: Some(SystemTime::now()),
        };
        self.out
            .send(Event::Command(Command::Start(Start {
                state: Arc::new(snapshot),
                preserve_queue: true,
                restart: true,
            })))
            .ok();
    }

    fn on_publish(&mut self, snapshot: Option<Arc<Snapshot>>) {
        let prev_vol = self.volume;
        self.now = snapshot.clone();
        if let Some(snap) = snapshot.as_ref() {
            if !self.muted {
                self.volume = snap.volume;
            } else if snap.volume > VOLUME_EPSILON {
                self.muted = false;
                self.volume = snap.volume;
            }
        }
        if self.session.is_none() {
            self.refresh_tick();
            return;
        }

        if let Some(snap) = snapshot.as_ref() {
            if (self.volume - prev_vol).abs() > VOLUME_EPSILON {
                self.send_device_status(None);
            }
            if let Some(track) = snap.track.as_ref() {
                let key = (track.uid.clone(), track.id.clone());
                if self.last_media_key.as_ref() != Some(&key) {
                    self.last_media_key = Some(key);
                    let synced = self.active_window.as_mut().and_then(|window| {
                        let (moved, prefetch, deleted) = window.sync_to(&track.uid, &track.id);
                        if !moved {
                            return None;
                        }
                        let current = window.current.clone();
                        let delete_active =
                            deleted.then(|| (window.queue_id.clone(), current.item_id.clone()));
                        let prefetch_win = prefetch.then(|| window.next_window(current.clone()));
                        Some((current, delete_active, prefetch_win))
                    });
                    if let Some((current, delete_active, prefetch_win)) = synced {
                        self.notify_media_changed(&current);
                        if let Some((qid, iid)) = delete_active {
                            self.spawn_delete_active(&qid, &iid);
                        }
                        if let Some(next_win) = prefetch_win
                            && let Some(sock) = self.any_session_socket()
                        {
                            self.begin_window_load(sock, None, next_win, None);
                        }
                    } else if self
                        .current_window()
                        .is_none_or(|window| window.current.media_id != track.id)
                    {
                        let item = QueueItem {
                            item_id: track.uid.clone(),
                            media_id: track.id.clone(),
                            duration_ms: snap.duration.as_millis() as u64,
                            ..QueueItem::default()
                        };
                        self.notify_media_changed(&item);
                    }
                }
            }
            self.broadcast_player_status(snap);
        } else {
            self.last_player_state = "IDLE".to_owned();
            self.send_multicast(
                &json!({
                    "command": "notifyPlayerStatusChanged",
                    "playerState": "IDLE",
                    "progress": 0,
                    "duration": 0,
                }),
                None,
            );
        }
        self.refresh_tick();
    }

    fn on_progress_tick(&mut self) {
        self.next_tick = None;
        if self.session.is_none() || self.connected_sockets.is_empty() {
            return;
        }
        if let Some(snap) = self.now.clone()
            && snap.playing
        {
            self.broadcast_player_status(&snap);
            self.next_tick = Some(Instant::now() + PROGRESS_TICK);
        }
    }

    fn refresh_tick(&mut self) {
        let should_tick = self.session.is_some()
            && !self.connected_sockets.is_empty()
            && self.now.as_ref().is_some_and(|s| s.playing);
        if should_tick {
            if self.next_tick.is_none() {
                self.next_tick = Some(Instant::now() + PROGRESS_TICK);
            }
        } else {
            self.next_tick = None;
        }
    }

    // --- Outbound protocol notifications ---------------------------------------------------

    fn send_status_snapshot(&self, socket_id: Option<u32>) {
        if let Some(window) = self.current_window() {
            let queue_pkt = json!({
                "command": "notifyQueueChanged",
                "queueInfo": window.to_queue_info(),
            });
            let media_pkt = json!({
                "command": "notifyMediaChanged",
                "mediaInfo": self.media_info(&window.current),
            });
            match socket_id {
                Some(sock) => {
                    self.send_unicast(sock, &queue_pkt);
                    self.send_unicast(sock, &media_pkt);
                }
                None => {
                    self.send_multicast(&queue_pkt, None);
                    self.send_multicast(&media_pkt, None);
                }
            }
        }
        if let Some(snap) = self.now.as_ref() {
            let pkt = player_status_packet(snap);
            match socket_id {
                Some(sock) => self.send_unicast(sock, &pkt),
                None => self.send_multicast(&pkt, None),
            }
        }
        self.send_device_status(socket_id);
    }

    fn broadcast_player_status(&mut self, snap: &Snapshot) {
        let state = match snap.playing {
            true => "PLAYING",
            false => "PAUSED",
        };
        self.last_player_state = state.to_owned();
        self.send_multicast(&player_status_packet(snap), None);
    }

    fn send_device_status(&self, socket_id: Option<u32>) {
        let level = match self.muted {
            true => 0.0,
            false => self.volume as f64,
        };
        let pkt = json!({
            "command": "notifyDeviceStatusChanged",
            "volume": {
                "level": level,
                "mute": self.muted,
            },
        });
        match socket_id {
            Some(sock) => self.send_unicast(sock, &pkt),
            None => self.send_multicast(&pkt, None),
        }
    }

    fn notify_queue_changed(&self, window: &QueueWindow, exclude: Option<u32>) {
        self.send_multicast(
            &json!({
                "command": "notifyQueueChanged",
                "queueInfo": window.to_queue_info(),
            }),
            exclude,
        );
    }

    fn notify_queue_items_changed(&self, window: &QueueWindow, reason: &str, exclude: Option<u32>) {
        self.send_multicast(
            &json!({
                "command": "notifyQueueItemsChanged",
                "reason": reason,
                "queueInfo": window.to_queue_info(),
            }),
            exclude,
        );
    }

    fn notify_media_changed(&self, item: &QueueItem) {
        self.send_multicast(
            &json!({
                "command": "notifyMediaChanged",
                "mediaInfo": self.media_info(item),
            }),
            None,
        );
    }

    fn media_info(&self, item: &QueueItem) -> Value {
        let quality = self.qualities.get(&item.media_id).map(String::as_str);
        item.to_media_info(quality)
    }

    fn on_quality_reported(&mut self, track_id: String, quality: String) {
        if self.qualities.get(&track_id).map(String::as_str) == Some(quality.as_str()) {
            return;
        }
        if self.qualities.len() >= 256 {
            self.qualities.clear();
        }
        self.qualities.insert(track_id.clone(), quality);
        if let Some(current) = self
            .current_window()
            .filter(|window| window.current.media_id == track_id)
            .map(|window| window.current.clone())
        {
            self.notify_media_changed(&current);
        }
    }

    fn notify_queue_server_error(&self, _to_requester: bool, status: u16, description: &str) {
        self.notify_queue_server_error_to(None, status, description);
    }

    fn notify_queue_server_error_to(&self, socket_id: Option<u32>, status: u16, description: &str) {
        let pkt = if status == 0 {
            json!({
                "command": "notifyQueueServerError",
                "errorCode": ERROR_QUEUE_NETWORK,
            })
        } else {
            json!({
                "command": "notifyQueueServerError",
                "errorCode": ERROR_QUEUE_SERVER,
                "details": {
                    "subCode": status,
                    "description": description,
                },
            })
        };
        match socket_id {
            Some(sock) => self.send_unicast(sock, &pkt),
            None => self.send_multicast(&pkt, None),
        }
    }

    fn notify_ended_and_close(&mut self, socket_id: u32, session_id: &str, suspended: bool) {
        self.send_unicast(
            socket_id,
            &json!({
                "command": "notifySessionEnded",
                "sessionId": session_id,
                "suspended": suspended,
            }),
        );
        self.blocking_sockets.remove(&socket_id);
        if let Some(server) = self.server.as_ref() {
            server.close(socket_id);
        }
    }

    fn notify_session_error(&mut self, socket_id: u32, requested_command: &str, error_code: i32) {
        self.send_unicast(
            socket_id,
            &json!({
                "command": "notifySessionError",
                "requestedCommand": requested_command,
                "errorCode": error_code,
            }),
        );
        self.blocking_sockets.remove(&socket_id);
        if let Some(server) = self.server.as_ref() {
            server.close(socket_id);
        }
    }

    fn send_request_result(&self, socket_id: u32, request_id: Option<i64>, result_code: i32) {
        let Some(request_id) = request_id else {
            return;
        };
        self.send_unicast(
            socket_id,
            &json!({
                "command": "notifyRequestResult",
                "requestId": request_id,
                "resultCode": result_code,
            }),
        );
    }

    fn send_unicast(&self, socket_id: u32, packet: &Value) {
        let Some(server) = self.server.as_ref() else {
            return;
        };
        let command = packet["command"].as_str().unwrap_or_default();
        if self.is_blocked(socket_id, command) {
            return;
        }
        server.send(socket_id, packet.to_string());
    }

    fn send_multicast(&self, packet: &Value, exclude: Option<u32>) {
        let Some(server) = self.server.as_ref() else {
            return;
        };
        let command = packet["command"].as_str().unwrap_or_default();
        let text = packet.to_string();
        for &sock in &self.connected_sockets {
            if exclude == Some(sock) || self.is_blocked(sock, command) {
                continue;
            }
            server.send(sock, text.clone());
        }
    }

    fn current_window(&self) -> Option<&QueueWindow> {
        self.active_window
            .as_ref()
            .or_else(|| self.pending_load.as_ref().map(|p| &p.window))
    }

    fn any_session_socket(&self) -> Option<u32> {
        self.session.as_ref()?.sockets.first().copied()
    }
}

fn player_status_packet(snap: &Snapshot) -> Value {
    let state = match snap.playing {
        true => "PLAYING",
        false => "PAUSED",
    };
    json!({
        "command": "notifyPlayerStatusChanged",
        "playerState": state,
        "progress": snap.live_position().as_millis() as u64,
        "duration": snap.duration.as_millis() as u64,
    })
}

async fn recv_server_event(rx: Option<&mut UnboundedReceiver<ServerEvent>>) -> Option<ServerEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_discovery(
    rx: Option<&mut UnboundedReceiver<DiscoveryEvent>>,
) -> Option<DiscoveryEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn poll_cloud_load(fut: Option<&mut CloudLoadFuture>) -> CloudLoadOutcome {
    match fut {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    fn test_worker() -> (Worker, UnboundedReceiver<Event>) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (tx, rx) = unbounded_channel();
        let worker = Worker::new(
            "0123456789abcdef0123456789abcdef".to_owned(),
            reqwest::Client::new(),
            tx,
        );
        (worker, rx)
    }

    #[test]
    fn session_blocks_commands_until_started_and_handles_end() {
        let (mut worker, mut events) = test_worker();
        worker.handle_server_event(ServerEvent::Open(1));
        assert!(worker.is_blocked(1, "play"));
        assert!(!worker.is_blocked(1, "startSession"));

        // Blocked play command produces no Sonora event.
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({ "command": "play", "requestId": 1 }),
        ));
        assert!(events.try_recv().is_err());

        // Starting a session unblocks socket 1.
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({
                "command": "startSession",
                "appId": "tidal",
                "appName": "TIDAL",
                "sessionCredential": "cred-a"
            }),
        ));
        assert!(!worker.is_blocked(1, "play"));
        assert!(worker.session.is_some());
        assert!(matches!(events.try_recv().ok(), Some(Event::Roster(_))));

        // Now play reaches Sonora.
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({ "command": "play", "requestId": 2 }),
        ));
        assert_eq!(
            events
                .try_recv()
                .ok()
                .map(|e| matches!(e, Event::Command(Command::Play))),
            Some(true)
        );

        // Ending with stopCasting=true clears the session and pauses Sonora.
        let sid = worker.session.as_ref().unwrap().id.clone();
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({ "command": "endSession", "sessionId": sid, "stopCasting": true }),
        ));
        assert!(worker.session.is_none());
        assert_eq!(
            events
                .try_recv()
                .ok()
                .map(|e| matches!(e, Event::Command(Command::Pause))),
            Some(true)
        );
        assert!(matches!(events.try_recv().ok(), Some(Event::Roster(_))));
    }

    #[test]
    fn load_local_queue_starts_playback_and_loads_upcoming() {
        let (mut worker, mut events) = test_worker();
        worker.handle_server_event(ServerEvent::Open(1));
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({
                "command": "startSession",
                "appId": "tidal",
                "appName": "TIDAL",
                "sessionCredential": "cred-a"
            }),
        ));
        assert!(matches!(events.try_recv().ok(), Some(Event::Roster(_))));

        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({
                "command": "loadLocalQueue",
                "requestId": 10,
                "position": 5000,
                "autoplay": true,
                "currentMediaInfo": {
                    "itemId": "item-1",
                    "mediaId": "111",
                    "metadata": { "title": "First", "duration": 180000 }
                },
                "queueInfo": {
                    "queueId": "q1",
                    "repeatMode": "OFF",
                    "shuffled": false,
                    "maxBeforeSize": 10,
                    "maxAfterSize": 10
                }
            }),
        ));

        match events.try_recv().expect("start command") {
            Event::Command(Command::Start(start)) => {
                assert!(start.restart);
                assert!(start.state.playing);
                assert_eq!(start.state.position, Duration::from_millis(5000));
                assert_eq!(start.state.track.as_ref().unwrap().id, "111");
                assert_eq!(start.state.track.as_ref().unwrap().uid, "item-1");
            }
            _ => panic!("expected Command::Start"),
        }

        let req_id = worker.pending_load.as_ref().unwrap().window.id;
        worker.handle_server_event(ServerEvent::Packet(
            1,
            json!({
                "command": "respondQueueItems",
                "requestId": 11,
                "queueRequestId": req_id,
                "hasBegin": true,
                "hasEnd": true,
                "mediaInfos": [
                    { "itemId": "item-1", "mediaId": "111", "metadata": { "title": "First" } },
                    { "itemId": "item-2", "mediaId": "222", "metadata": { "title": "Second" } }
                ]
            }),
        ));

        match events.try_recv().expect("set_queue command") {
            Event::Command(Command::SetQueue { upcoming }) => {
                assert_eq!(upcoming.len(), 1);
                assert_eq!(upcoming[0].id, "222");
                assert_eq!(upcoming[0].uid, "item-2");
            }
            _ => panic!("expected Command::SetQueue"),
        }
    }
}
