//! Unix domain socket NDJSON IPC server (`v = 2`, backward-compatible with `v = 1`).
//!
//! Primary socket: `$XDG_RUNTIME_DIR/holos.sock`
//! Compatibility symlink: `$XDG_RUNTIME_DIR/xreal-sense.sock -> holos.sock`
//!
//! Protocol:
//! - Every message is a single compact JSON line terminated by `\n`.
//! - On connect, the server immediately sends one `"type": "state"` snapshot line.
//! - Streams `"type": "state"` updates (head pose + worn + multi-brand device capabilities
//!   + standalone/AR 21-joint `hands` & `gesture`) plus discrete `"type": "event"` lines.
//! - Client commands:
//!   - `{"cmd":"status"}`
//!   - `{"cmd":"subscribe","rate_hz":60,"events_only":false,"topics":["pose","hands","gestures","acoustic"]}`
//!   - `{"cmd":"recenter"}` | `{"cmd":"recalibrate"}` | `{"cmd":"reload_config"}`
//!   - `{"cmd":"hands_set","enabled":true,"mode":"spatial"}`
//!   - `{"cmd":"inject_hands","frame":{"hands":[...]}}`
//!   - `{"cmd":"acoustic_set","enabled":true,"mode":"desktop"}`
//!   - `{"cmd":"inject_acoustic","event":{"sound":"double_click","confidence":0.95}}`

use crate::acoustic::{AcousticMode, AcousticSnapshot, InjectAcousticEvent};
use crate::drivers::DeviceCapabilities;
use crate::fusion::{EulerDeg, FusedPose};
use crate::hands::{HandsMode, HandsSnapshot, RawHandFrame};
use crate::worn::{WornSnapshot, WornSource, WornState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

pub const PROTOCOL_VERSION: u32 = 2;

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub brand: String,
    pub transport: String,
    pub vendor_id: String,
    pub product_id: String,
    pub product: String,
    pub interface: String,
    pub driver: String,
    pub peer: String,
    pub device_id: Option<u64>,
    pub imu_hz: f64,
    pub capabilities: DeviceCapabilities,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoseSnapshot {
    pub device_time_ns: u64,
    pub quat: [f64; 4],
    pub euler_deg: EulerDeg,
    pub relative_deg: EulerDeg,
    pub gyro_rad_s: [f64; 3],
    pub accel_m_s2: [f64; 3],
    pub mag: Option<[f32; 3]>,
    pub temperature_c: f32,
    pub calibrated: bool,
}

impl PoseSnapshot {
    pub fn from_fused(p: FusedPose, mag: Option<[f32; 3]>) -> Self {
        Self {
            device_time_ns: p.device_time_ns,
            quat: p.quat,
            euler_deg: p.euler_deg,
            relative_deg: p.relative_deg,
            gyro_rad_s: p.gyro_rad_s,
            accel_m_s2: p.accel_m_s2,
            mag,
            temperature_c: p.temperature_c,
            calibrated: p.calibrated,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StateMessage {
    pub v: u32,
    #[serde(rename = "type")]
    pub msg_type: &'static str,
    pub ts_ms: u64,
    pub connected: bool,
    pub device: Option<DeviceInfo>,
    pub worn: WornSnapshot,
    pub pose: Option<PoseSnapshot>,
    pub hands: HandsSnapshot,
    pub acoustic: AcousticSnapshot,
}

impl StateMessage {
    pub fn disconnected() -> Self {
        Self::disconnected_with(
            HandsSnapshot::disabled(HandsMode::Desktop, crate::hands::models_ready()),
            AcousticSnapshot::disabled(AcousticMode::Desktop, Vec::new()),
        )
    }

    pub fn disconnected_with_hands(hands: HandsSnapshot) -> Self {
        Self::disconnected_with(
            hands,
            AcousticSnapshot::disabled(AcousticMode::Desktop, Vec::new()),
        )
    }

    pub fn disconnected_with(hands: HandsSnapshot, acoustic: AcousticSnapshot) -> Self {
        let now = now_unix_ms();
        Self {
            v: PROTOCOL_VERSION,
            msg_type: "state",
            ts_ms: now,
            connected: false,
            device: None,
            worn: WornSnapshot {
                state: WornState::Unknown,
                worn: false,
                confidence: 0.0,
                source: WornSource::None,
                since_ms: now,
                motion: None,
            },
            pose: None,
            hands,
            acoustic,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EventMessage {
    pub v: u32,
    #[serde(rename = "type")]
    pub msg_type: &'static str,
    pub event: String,
    pub ts_ms: u64,
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worn: Option<WornState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_worn: Option<WornState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl EventMessage {
    pub fn new(
        event: impl Into<String>,
        connected: bool,
        worn: Option<WornState>,
        previous_worn: Option<WornState>,
        detail: Option<String>,
    ) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            msg_type: "event",
            event: event.into(),
            ts_ms: now_unix_ms(),
            connected,
            worn,
            previous_worn,
            detail,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AckMessage {
    pub v: u32,
    #[serde(rename = "type")]
    pub msg_type: &'static str,
    pub cmd: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ClientCommand {
    Status,
    Subscribe {
        #[serde(default)]
        rate_hz: Option<f64>,
        #[serde(default)]
        events_only: bool,
        #[serde(default)]
        topics: Option<Vec<String>>,
    },
    Recenter,
    Recalibrate,
    ReloadConfig,
    HandsSet {
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        mode: Option<HandsMode>,
    },
    InjectHands {
        frame: RawHandFrame,
    },
    AcousticSet {
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        mode: Option<AcousticMode>,
        #[serde(default)]
        persisted: bool,
    },
    AcousticCalibrateStart {
        sound: String,
        #[serde(default)]
        samples: Option<usize>,
        #[serde(default)]
        sustained: Option<bool>,
        #[serde(default)]
        append: bool,
    },
    AcousticCalibrateCancel,
    InjectAcoustic {
        event: InjectAcousticEvent,
    },
}

#[derive(Debug, Clone)]
pub enum DaemonControl {
    Recenter,
    Recalibrate,
    ReloadConfig,
    HandsSet {
        enabled: Option<bool>,
        mode: Option<HandsMode>,
    },
    InjectHands(RawHandFrame),
    AcousticSet {
        enabled: Option<bool>,
        mode: Option<AcousticMode>,
        persisted: bool,
    },
    AcousticCalibrateStart {
        sound: String,
        samples: Option<usize>,
        sustained: Option<bool>,
        append: bool,
    },
    AcousticCalibrateCancel,
    InjectAcoustic(InjectAcousticEvent),
}

#[derive(Debug, Clone)]
pub enum BroadcastItem {
    State { line: Arc<String>, immediate: bool },
    Event(Arc<String>),
}

/// Shared IPC hub owned by the daemon and accessed by client connection tasks.
pub struct IpcHub {
    pub state: RwLock<StateMessage>,
    pub tx: broadcast::Sender<BroadcastItem>,
    pub ctrl_tx: mpsc::UnboundedSender<DaemonControl>,
    pub default_publish_hz: f64,
    default_hz_x100: AtomicU32,
    effective_hz_x100: AtomicU32,
    next_client_id: AtomicU64,
    subscriber_rates: Mutex<HashMap<u64, f64>>,
}

impl IpcHub {
    pub fn new(
        default_publish_hz: f64,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DaemonControl>) {
        let clamped = default_publish_hz.clamp(1.0, 120.0);
        let init_x100 = (clamped * 100.0).round() as u32;
        let (tx, _) = broadcast::channel(256);
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let hub = Arc::new(Self {
            state: RwLock::new(StateMessage::disconnected()),
            tx,
            ctrl_tx,
            default_publish_hz: clamped,
            default_hz_x100: AtomicU32::new(init_x100),
            effective_hz_x100: AtomicU32::new(init_x100),
            next_client_id: AtomicU64::new(1),
            subscriber_rates: Mutex::new(HashMap::new()),
        });
        (hub, ctrl_rx)
    }

    pub fn set_default_publish_hz(&self, hz: f64) {
        let clamped = hz.clamp(1.0, 120.0);
        self.default_hz_x100
            .store((clamped * 100.0).round() as u32, Ordering::Relaxed);
        self.recompute_effective_hz();
    }

    pub fn effective_broadcast_hz(&self) -> f64 {
        (self.effective_hz_x100.load(Ordering::Relaxed) as f64 / 100.0).clamp(1.0, 120.0)
    }

    fn register_subscriber(&self, initial_hz: Option<f64>) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        if let Some(hz) = initial_hz {
            let mut map = self.subscriber_rates.lock().unwrap();
            map.insert(id, hz.clamp(0.2, 120.0));
        }
        self.recompute_effective_hz();
        id
    }

    fn update_subscriber_rate(&self, id: u64, hz: Option<f64>) {
        {
            let mut map = self.subscriber_rates.lock().unwrap();
            match hz {
                Some(r) if r > 0.0 => {
                    map.insert(id, r.clamp(0.2, 120.0));
                }
                _ => {
                    map.remove(&id);
                }
            }
        }
        self.recompute_effective_hz();
    }

    fn recompute_effective_hz(&self) {
        let base = self.default_hz_x100.load(Ordering::Relaxed) as f64 / 100.0;
        let max_sub = {
            let map = self.subscriber_rates.lock().unwrap();
            map.values().copied().fold(0.0f64, f64::max)
        };
        let eff = base.max(max_sub).clamp(1.0, 120.0);
        self.effective_hz_x100
            .store((eff * 100.0).round() as u32, Ordering::Relaxed);
    }

    pub fn set_state(&self, next: StateMessage, broadcast_if_listeners: bool) {
        self.set_state_inner(next, broadcast_if_listeners, false);
    }

    pub fn set_state_immediate(&self, next: StateMessage) {
        self.set_state_inner(next, true, true);
    }

    fn set_state_inner(&self, next: StateMessage, broadcast_if_listeners: bool, immediate: bool) {
        {
            let mut guard = self.state.write().unwrap();
            *guard = next.clone();
        }
        if broadcast_if_listeners && self.tx.receiver_count() > 0 {
            if let Ok(line) = serde_json::to_string(&next) {
                let _ = self.tx.send(BroadcastItem::State {
                    line: Arc::new(line),
                    immediate,
                });
            }
        }
    }

    /// Update only the `hands` block of the shared state and broadcast to listeners
    /// (works standalone even when no AR glasses are connected).
    /// When `immediate` is true (e.g. camera started/stopped/errored), bypasses per-client rate limiting.
    pub fn update_hands(
        &self,
        hands: HandsSnapshot,
        broadcast_if_listeners: bool,
        immediate: bool,
    ) {
        let next = {
            let mut guard = self.state.write().unwrap();
            guard.ts_ms = now_unix_ms();
            guard.hands = hands;
            guard.clone()
        };
        if broadcast_if_listeners && self.tx.receiver_count() > 0 {
            if let Ok(line) = serde_json::to_string(&next) {
                let _ = self.tx.send(BroadcastItem::State {
                    line: Arc::new(line),
                    immediate,
                });
            }
        }
    }

    pub fn current_hands(&self) -> HandsSnapshot {
        self.state.read().unwrap().hands.clone()
    }

    /// Update only the `acoustic` block of the shared state and broadcast to listeners
    /// (works standalone even when no AR glasses are connected).
    pub fn update_acoustic(
        &self,
        acoustic: AcousticSnapshot,
        broadcast_if_listeners: bool,
        immediate: bool,
    ) {
        let next = {
            let mut guard = self.state.write().unwrap();
            guard.ts_ms = now_unix_ms();
            guard.acoustic = acoustic;
            guard.clone()
        };
        if broadcast_if_listeners && self.tx.receiver_count() > 0 {
            if let Ok(line) = serde_json::to_string(&next) {
                let _ = self.tx.send(BroadcastItem::State {
                    line: Arc::new(line),
                    immediate,
                });
            }
        }
    }

    pub fn current_acoustic(&self) -> AcousticSnapshot {
        self.state.read().unwrap().acoustic.clone()
    }

    pub fn emit_event(&self, evt: EventMessage) {
        if self.tx.receiver_count() > 0 {
            if let Ok(line) = serde_json::to_string(&evt) {
                let _ = self.tx.send(BroadcastItem::Event(Arc::new(line)));
            }
        }
    }

    pub fn current_state_json(&self) -> String {
        let guard = self.state.read().unwrap();
        serde_json::to_string(&*guard).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Bind the Unix domain socket, refusing to clobber a live daemon already listening on it.
pub async fn bind_socket(path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create socket dir {}: {e}", parent.display()))?;
    }

    if path.exists() || path.symlink_metadata().is_ok() {
        if UnixStream::connect(path).await.is_ok() {
            return Err(format!(
                "Another holos daemon is already listening on {}",
                path.display()
            ));
        }
        let _ = std::fs::remove_file(path);
    }

    let listener = UnixListener::bind(path)
        .map_err(|e| format!("Failed to bind Unix socket {}: {e}", path.display()))?;

    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(listener)
}

/// Guard that removes the primary socket and optional legacy symlink when dropped.
pub struct SocketGuard {
    pub primary: PathBuf,
    pub legacy_symlink: Option<PathBuf>,
}

impl SocketGuard {
    pub fn with_legacy_symlink(primary: PathBuf, legacy: PathBuf) -> Self {
        let mut created = None;
        if primary != legacy {
            let _ = std::fs::remove_file(&legacy);
            if std::os::unix::fs::symlink(&primary, &legacy).is_ok() {
                created = Some(legacy);
            }
        }
        Self {
            primary,
            legacy_symlink: created,
        }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.primary);
        if let Some(ref leg) = self.legacy_symlink {
            let _ = std::fs::remove_file(leg);
        }
    }
}

/// Run the Unix socket accept loop until the shutdown receiver triggers.
pub async fn serve_socket(
    listener: UnixListener,
    hub: Arc<IpcHub>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let hub = hub.clone();
                        tokio::spawn(handle_client(stream, hub));
                    }
                    Err(e) => {
                        eprintln!("holos: socket accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

struct SubscriberRateGuard {
    hub: Arc<IpcHub>,
    id: u64,
}

impl SubscriberRateGuard {
    fn new(hub: Arc<IpcHub>, initial_hz: f64) -> Self {
        let id = hub.register_subscriber(Some(initial_hz));
        Self { hub, id }
    }

    fn set_rate(&self, hz: Option<f64>) {
        self.hub.update_subscriber_rate(self.id, hz);
    }
}

impl Drop for SubscriberRateGuard {
    fn drop(&mut self) {
        self.hub.update_subscriber_rate(self.id, None);
    }
}

async fn handle_client(stream: UnixStream, hub: Arc<IpcHub>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut rx = hub.tx.subscribe();
    let rate_guard = SubscriberRateGuard::new(hub.clone(), hub.default_publish_hz);

    // Send initial state snapshot immediately on connect.
    let initial = hub.current_state_json();
    if write_line(&mut write_half, &initial).await.is_err() {
        return;
    }

    let mut events_only = false;
    let mut min_interval = rate_to_interval(hub.default_publish_hz);
    let mut last_state_sent = Instant::now();
    let mut line_buf = String::new();

    loop {
        tokio::select! {
            read_res = reader.read_line(&mut line_buf) => {
                match read_res {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line_buf.trim();
                        if !trimmed.is_empty() {
                            match serde_json::from_str::<ClientCommand>(trimmed) {
                                Ok(ClientCommand::Status) => {
                                    let snap = hub.current_state_json();
                                    if write_line(&mut write_half, &snap).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::Subscribe { rate_hz, events_only: eo, topics: _ }) => {
                                    events_only = eo;
                                    if let Some(hz) = rate_hz {
                                        if hz <= 0.0 {
                                            events_only = true;
                                            rate_guard.set_rate(None);
                                        } else {
                                            let clamped = hz.clamp(0.2, 120.0);
                                            events_only = false;
                                            min_interval = rate_to_interval(clamped);
                                            rate_guard.set_rate(Some(clamped));
                                        }
                                    } else if events_only {
                                        rate_guard.set_rate(None);
                                    }
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "subscribe".into(),
                                        ok: true,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::Recenter) => {
                                    let ok = hub.ctrl_tx.send(DaemonControl::Recenter).is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "recenter".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::Recalibrate) => {
                                    let ok = hub.ctrl_tx.send(DaemonControl::Recalibrate).is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "recalibrate".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::ReloadConfig) => {
                                    let ok = hub.ctrl_tx.send(DaemonControl::ReloadConfig).is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "reload_config".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::HandsSet { enabled, mode }) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::HandsSet { enabled, mode })
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "hands_set".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::InjectHands { frame }) => {
                                    let ok = hub.ctrl_tx.send(DaemonControl::InjectHands(frame)).is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "inject_hands".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::AcousticSet {
                                    enabled,
                                    mode,
                                    persisted,
                                }) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::AcousticSet {
                                            enabled,
                                            mode,
                                            persisted,
                                        })
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "acoustic_set".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::AcousticCalibrateStart {
                                    sound,
                                    samples,
                                    sustained,
                                    append,
                                }) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::AcousticCalibrateStart {
                                            sound,
                                            samples,
                                            sustained,
                                            append,
                                        })
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "acoustic_calibrate_start".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::AcousticCalibrateCancel) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::AcousticCalibrateCancel)
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "acoustic_calibrate_cancel".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::InjectAcoustic { event }) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::InjectAcoustic(event))
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "inject_acoustic".into(),
                                        ok,
                                        error: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "unknown".into(),
                                        ok: false,
                                        error: Some(e.to_string()),
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        line_buf.clear();
                    }
                    Err(_) => break,
                }
            }
            bcast = rx.recv() => {
                match bcast {
                    Ok(BroadcastItem::Event(line)) => {
                        if write_line(&mut write_half, &line).await.is_err() {
                            break;
                        }
                    }
                    Ok(BroadcastItem::State { line, immediate }) => {
                        if events_only {
                            continue;
                        }
                        if immediate || last_state_sent.elapsed() >= min_interval {
                            last_state_sent = Instant::now();
                            if write_line(&mut write_half, &line).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

fn rate_to_interval(hz: f64) -> Duration {
    if hz <= 0.0 {
        Duration::from_secs(3600)
    } else {
        Duration::from_secs_f64((1.0 / hz).max(0.004))
    }
}

async fn write_line(w: &mut tokio::net::unix::OwnedWriteHalf, line: &str) -> std::io::Result<()> {
    w.write_all(line.as_bytes()).await?;
    w.write_all(b"\n").await?;
    Ok(())
}

async fn write_json<T: Serialize>(
    w: &mut tokio::net::unix::OwnedWriteHalf,
    val: &T,
) -> std::io::Result<()> {
    let s = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    write_line(w, &s).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unix_socket_serves_v2_state_hands_and_commands() {
        let sock_path = std::env::temp_dir().join(format!(
            "holos-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);

        let listener = bind_socket(&sock_path).await.unwrap();
        let _guard = SocketGuard {
            primary: sock_path.clone(),
            legacy_symlink: None,
        };
        let (hub, mut ctrl_rx) = IpcHub::new(30.0);
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        let server_task = tokio::spawn(serve_socket(listener, hub.clone(), shut_rx));

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["v"], 2);
        assert_eq!(v["type"], "state");
        assert_eq!(v["connected"], false);
        assert_eq!(v["hands"]["enabled"], false);
        assert_eq!(v["hands"]["mode"], "desktop");
        assert_eq!(v["acoustic"]["enabled"], false);
        assert_eq!(v["acoustic"]["mode"], "desktop");

        // Send hands_set command
        w.write_all(b"{\"cmd\":\"hands_set\",\"enabled\":true,\"mode\":\"spatial\"}\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ack: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack["cmd"], "hands_set");
        assert_eq!(ack["ok"], true);
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DaemonControl::HandsSet {
                enabled: Some(true),
                mode: Some(HandsMode::Spatial)
            })
        ));

        // Send acoustic_set command
        w.write_all(b"{\"cmd\":\"acoustic_set\",\"enabled\":true,\"mode\":\"desktop\"}\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ack2: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack2["cmd"], "acoustic_set");
        assert_eq!(ack2["ok"], true);
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DaemonControl::AcousticSet {
                enabled: Some(true),
                mode: Some(AcousticMode::Desktop),
                persisted: false,
            })
        ));

        // Send inject_acoustic command
        w.write_all(
            b"{\"cmd\":\"inject_acoustic\",\"event\":{\"sound\":\"double_click\",\"confidence\":0.94}}\n",
        )
        .await
        .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ack3: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack3["cmd"], "inject_acoustic");
        assert_eq!(ack3["ok"], true);
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DaemonControl::InjectAcoustic(ev)) if ev.sound == "double_click"
        ));

        // Send acoustic_calibrate_start & cancel commands
        w.write_all(b"{\"cmd\":\"acoustic_calibrate_start\",\"sound\":\"pop\",\"samples\":10}\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ack4: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack4["cmd"], "acoustic_calibrate_start");
        assert_eq!(ack4["ok"], true);
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DaemonControl::AcousticCalibrateStart {
                sound,
                samples: Some(10),
                ..
            }) if sound == "pop"
        ));

        w.write_all(b"{\"cmd\":\"acoustic_calibrate_cancel\"}\n")
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let ack5: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack5["cmd"], "acoustic_calibrate_cancel");
        assert_eq!(ack5["ok"], true);
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DaemonControl::AcousticCalibrateCancel)
        ));

        let _ = shut_tx.send(true);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn effective_broadcast_hz_scales_with_active_subscribers() {
        let sock_path = std::env::temp_dir().join(format!(
            "holos-hz-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);

        let listener = bind_socket(&sock_path).await.unwrap();
        let _guard = SocketGuard {
            primary: sock_path.clone(),
            legacy_symlink: None,
        };
        let (hub, _ctrl_rx) = IpcHub::new(30.0);
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        let server_task = tokio::spawn(serve_socket(listener, hub.clone(), shut_rx));

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();

        w.write_all(
            b"{\"cmd\":\"subscribe\",\"rate_hz\":60,\"events_only\":false,\"topics\":[\"pose\",\"hands\"]}\n",
        )
        .await
        .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!((hub.effective_broadcast_hz() - 60.0).abs() < 1e-3);

        drop(w);
        drop(reader);
        for _ in 0..20 {
            if (hub.effective_broadcast_hz() - 30.0).abs() < 1e-3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!((hub.effective_broadcast_hz() - 30.0).abs() < 1e-3);

        let _ = shut_tx.send(true);
        let _ = server_task.await;
    }
}
