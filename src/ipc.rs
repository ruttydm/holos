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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};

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

/// Cross-process maintenance state advertised over `holos.sock` during firmware updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceStatus {
    pub active: bool,
    pub kind: String,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub hardware_access_blocked: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<MaintenanceStatus>,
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
        Self::disconnected_with_all(hands, acoustic, None)
    }

    pub fn disconnected_with_hands_and_maintenance(
        hands: HandsSnapshot,
        maintenance: Option<MaintenanceStatus>,
    ) -> Self {
        Self::disconnected_with_all(
            hands,
            AcousticSnapshot::disabled(AcousticMode::Desktop, Vec::new()),
            maintenance,
        )
    }

    pub fn disconnected_with_all(
        hands: HandsSnapshot,
        acoustic: AcousticSnapshot,
        maintenance: Option<MaintenanceStatus>,
    ) -> Self {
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
            maintenance,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hands: Option<serde_json::Value>,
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
            hands: None,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<MaintenanceStatus>,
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
        saved: bool,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        mode: Option<HandsMode>,
    },
    InjectHands {
        frame: RawHandFrame,
    },
    MaintenanceStatus,
    MaintenanceAcquire {
        session_id: String,
        #[serde(default = "default_maint_kind")]
        kind: String,
        #[serde(default = "default_maint_phase")]
        phase: String,
    },
    MaintenanceRelease {
        #[serde(default)]
        session_id: Option<String>,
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

fn default_maint_kind() -> String {
    "firmware".into()
}

fn default_maint_phase() -> String {
    "quiesced".into()
}

#[derive(Debug)]
pub enum DaemonControl {
    Recenter,
    Recalibrate,
    ReloadConfig,
    HandsSet {
        saved: bool,
        enabled: Option<bool>,
        mode: Option<HandsMode>,
    },
    InjectHands(RawHandFrame),
    MaintenanceAcquire {
        session_id: String,
        kind: String,
        phase: String,
        reply: oneshot::Sender<Result<MaintenanceStatus, String>>,
    },
    MaintenanceRelease {
        session_id: Option<String>,
        reply: oneshot::Sender<Result<(), String>>,
    },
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
        let mut guard = self.state.write().unwrap();
        *guard = next;
        if broadcast_if_listeners {
            self.broadcast_state(&guard, immediate);
        }
    }

    // Serialize and enqueue under the same lock as the mutation, so concurrent
    // glasses and camera publishers cannot reorder snapshots on the wire.
    fn broadcast_state(&self, state: &StateMessage, immediate: bool) {
        // An events-only bar must not force full landmark encoding at IMU rate.
        if self.tx.receiver_count() > 0
            && !self.subscriber_rates.lock().unwrap().is_empty()
            && let Ok(line) = serde_json::to_string(state)
        {
            let _ = self.tx.send(BroadcastItem::State {
                line: Arc::new(line),
                immediate,
            });
        }
    }

    pub fn update_glasses(&self, update: impl FnOnce(&mut StateMessage), immediate: bool) {
        let mut state = self.state.write().unwrap();
        update(&mut state);
        self.broadcast_state(&state, immediate);
    }

    pub fn disconnect_glasses(&self) {
        self.update_glasses(
            |state| {
                let now = now_unix_ms();
                state.ts_ms = now;
                state.connected = false;
                state.device = None;
                state.pose = None;
                state.worn = WornSnapshot {
                    state: WornState::Unknown,
                    worn: false,
                    confidence: 0.,
                    source: WornSource::None,
                    since_ms: now,
                    motion: None,
                };
            },
            true,
        );
    }

    /// Keep events-only listeners informed of lifecycle transitions, but never
    /// turn ordinary landmark motion or FPS changes into a stream of events.
    pub fn update_hands(
        &self,
        hands: HandsSnapshot,
        broadcast_if_listeners: bool,
        immediate: bool,
    ) {
        let mut guard = self.state.write().unwrap();
        let old = &guard.hands;
        let changed = old.enabled != hands.enabled
            || old.active != hands.active
            || old.mode != hands.mode
            || old.sleeping != hands.sleeping
            || old.models_ready != hands.models_ready
            || old.error != hands.error;
        guard.ts_ms = now_unix_ms();
        guard.hands = hands;
        if broadcast_if_listeners {
            self.broadcast_state(&guard, immediate || changed);
            if changed {
                let h = &guard.hands;
                let mut event = EventMessage::new(
                    "hands_state_changed",
                    guard.connected,
                    None,
                    None,
                    Some(format!("enabled={} mode={}", h.enabled, h.mode.as_str())),
                );
                event.hands = Some(serde_json::json!({
                    "enabled":h.enabled,"active":h.active,"mode":h.mode,"sleeping":h.sleeping,
                    "models_ready":h.models_ready,"error":h.error
                }));
                self.emit_event(event);
            }
        }
    }

    pub fn current_hands(&self) -> HandsSnapshot {
        self.state.read().unwrap().hands.clone()
    }

    pub fn current_maintenance(&self) -> Option<MaintenanceStatus> {
        self.state.read().unwrap().maintenance.clone()
    }

    /// Atomically update the maintenance status in shared state and broadcast immediately.
    pub fn set_maintenance(&self, maintenance: Option<MaintenanceStatus>) {
        let mut guard = self.state.write().unwrap();
        guard.ts_ms = now_unix_ms();
        guard.maintenance = maintenance;
        if guard.maintenance.as_ref().is_some_and(|m| m.active) {
            guard.connected = false;
            guard.device = None;
            guard.pose = None;
        }
        self.broadcast_state(&guard, true);
    }

    /// Update only the `acoustic` block of the shared state and broadcast to listeners
    /// (works standalone even when no AR glasses are connected).
    pub fn update_acoustic(
        &self,
        acoustic: AcousticSnapshot,
        broadcast_if_listeners: bool,
        immediate: bool,
    ) {
        let mut guard = self.state.write().unwrap();
        guard.ts_ms = now_unix_ms();
        guard.acoustic = acoustic;
        if broadcast_if_listeners {
            self.broadcast_state(&guard, immediate);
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
    let mut lines = BufReader::new(read_half).lines();
    let mut rx = hub.tx.subscribe();
    let default_hz = hub.default_hz_x100.load(Ordering::Relaxed) as f64 / 100.;
    let rate_guard = SubscriberRateGuard::new(hub.clone(), default_hz);

    // Send initial state snapshot immediately on connect.
    let initial = hub.current_state_json();
    if write_line(&mut write_half, &initial).await.is_err() {
        return;
    }

    let mut events_only = false;
    let mut min_interval = rate_to_interval(default_hz);
    let mut last_state_sent = Instant::now();
    let mut pending: Option<Arc<String>> = None;

    loop {
        tokio::select! {
            // Lines::next_line is cancellation-safe when a broadcast wins the select.
            read_res = lines.next_line() => {
                match read_res {
                    Ok(None) => break,
                    Ok(Some(line_buf)) => {
                        let trimmed = line_buf.trim();
                        if !trimmed.is_empty() {
                            match serde_json::from_str::<ClientCommand>(trimmed) {
                                Ok(ClientCommand::Status) => {
                                    pending = None;
                                    let snap = hub.current_state_json();
                                    if write_line(&mut write_half, &snap).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::Subscribe { rate_hz, events_only: eo, topics: _ }) => {
                                    let rate = rate_hz.unwrap_or(hub.default_hz_x100.load(Ordering::Relaxed) as f64 / 100.);
                                    events_only = eo || rate <= 0.;
                                    if events_only {
                                        pending = None;
                                        rate_guard.set_rate(None);
                                    } else {
                                        let hz = rate.clamp(0.2, 120.);
                                        min_interval = rate_to_interval(hz);
                                        rate_guard.set_rate(Some(hz));
                                    }
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "subscribe".into(),
                                        ok: true,
                                        error: None,
                                        maintenance: None,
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
                                        maintenance: None,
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
                                        maintenance: None,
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
                                        maintenance: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::HandsSet { enabled, mode, saved }) => {
                                    let ok = hub
                                        .ctrl_tx
                                        .send(DaemonControl::HandsSet { enabled, mode, saved })
                                        .is_ok();
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "hands_set".into(),
                                        ok,
                                        error: None,
                                        maintenance: None,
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
                                        maintenance: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::MaintenanceStatus) => {
                                    let ack = AckMessage {
                                        v: PROTOCOL_VERSION,
                                        msg_type: "ack",
                                        cmd: "maintenance_status".into(),
                                        ok: true,
                                        error: None,
                                        maintenance: hub.current_maintenance(),
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::MaintenanceAcquire {
                                    session_id,
                                    kind,
                                    phase,
                                }) => {
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    let sent = hub
                                        .ctrl_tx
                                        .send(DaemonControl::MaintenanceAcquire {
                                            session_id,
                                            kind,
                                            phase,
                                            reply: reply_tx,
                                        })
                                        .is_ok();
                                    let ack = if !sent {
                                        AckMessage {
                                            v: PROTOCOL_VERSION,
                                            msg_type: "ack",
                                            cmd: "maintenance_acquire".into(),
                                            ok: false,
                                            error: Some("daemon control channel closed".into()),
                                            maintenance: None,
                                        }
                                    } else {
                                        match tokio::time::timeout(Duration::from_secs(6), reply_rx).await {
                                            Ok(Ok(Ok(m))) => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_acquire".into(),
                                                ok: true,
                                                error: None,
                                                maintenance: Some(m),
                                            },
                                            Ok(Ok(Err(e))) => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_acquire".into(),
                                                ok: false,
                                                error: Some(e),
                                                maintenance: hub.current_maintenance(),
                                            },
                                            _ => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_acquire".into(),
                                                ok: false,
                                                error: Some("timed out waiting for daemon quiescence".into()),
                                                maintenance: hub.current_maintenance(),
                                            },
                                        }
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(ClientCommand::MaintenanceRelease { session_id }) => {
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    let sent = hub
                                        .ctrl_tx
                                        .send(DaemonControl::MaintenanceRelease {
                                            session_id,
                                            reply: reply_tx,
                                        })
                                        .is_ok();
                                    let ack = if !sent {
                                        AckMessage {
                                            v: PROTOCOL_VERSION,
                                            msg_type: "ack",
                                            cmd: "maintenance_release".into(),
                                            ok: false,
                                            error: Some("daemon control channel closed".into()),
                                            maintenance: None,
                                        }
                                    } else {
                                        match tokio::time::timeout(Duration::from_secs(6), reply_rx).await {
                                            Ok(Ok(Ok(()))) => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_release".into(),
                                                ok: true,
                                                error: None,
                                                maintenance: None,
                                            },
                                            Ok(Ok(Err(e))) => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_release".into(),
                                                ok: false,
                                                error: Some(e),
                                                maintenance: hub.current_maintenance(),
                                            },
                                            _ => AckMessage {
                                                v: PROTOCOL_VERSION,
                                                msg_type: "ack",
                                                cmd: "maintenance_release".into(),
                                                ok: false,
                                                error: Some("timed out waiting for maintenance release".into()),
                                                maintenance: hub.current_maintenance(),
                                            },
                                        }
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
                                        maintenance: None,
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
                                        maintenance: None,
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
                                        maintenance: None,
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
                                        maintenance: None,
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
                                        maintenance: None,
                                    };
                                    if write_json(&mut write_half, &ack).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }

                    }
                    Err(_) => break,
                }
            }
            // Coalesce a burst, including its final sample if the source goes quiet.
            _ = tokio::time::sleep_until(last_state_sent + min_interval), if pending.is_some() => {
                let line = pending.take().unwrap();
                last_state_sent = Instant::now();
                if write_line(&mut write_half, &line).await.is_err() { break; }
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
                            pending = None;
                            last_state_sent = Instant::now();
                            if write_line(&mut write_half, &line).await.is_err() {
                                break;
                            }
                        } else {
                            pending = Some(line);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        rx = hub.tx.subscribe();
                        pending = None;
                        if events_only { break; } // Reconnect for a fresh initial state.
                        if write_line(&mut write_half, &hub.current_state_json()).await.is_err() { break; }
                    },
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
                saved: false,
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

    #[tokio::test]
    async fn maintenance_acquire_awaits_daemon_completion_ack() {
        let sock_path = std::env::temp_dir().join(format!(
            "holos-maint-ipc-test-{}.sock",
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
        let hub_bg = hub.clone();
        let daemon_sim = tokio::spawn(async move {
            while let Some(cmd) = ctrl_rx.recv().await {
                match cmd {
                    DaemonControl::MaintenanceAcquire {
                        session_id,
                        kind,
                        phase,
                        reply,
                    } => {
                        let st = MaintenanceStatus {
                            active: true,
                            kind,
                            phase,
                            session_id: Some(session_id),
                            hardware_access_blocked: true,
                        };
                        hub_bg.set_maintenance(Some(st.clone()));
                        let _ = reply.send(Ok(st));
                    }
                    DaemonControl::MaintenanceRelease { reply, .. } => {
                        hub_bg.set_maintenance(None);
                        let _ = reply.send(Ok(()));
                        break;
                    }
                    _ => {}
                }
            }
        });

        let stream = UnixStream::connect(&sock_path).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();

        w.write_all(b"{\"cmd\":\"maintenance_status\"}\n").await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let st_ack: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(st_ack["cmd"], "maintenance_status");
        assert_eq!(st_ack["ok"], true);
        assert!(st_ack.get("maintenance").is_none());

        w.write_all(
            b"{\"cmd\":\"maintenance_acquire\",\"session_id\":\"fw-1\",\"kind\":\"firmware\",\"phase\":\"quiesced\"}\n",
        )
        .await
        .unwrap();
        let mut got_ack = None;
        for _ in 0..4 {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "ack" {
                got_ack = Some(v);
                break;
            }
        }
        let acq = got_ack.expect("acquire ack");
        assert_eq!(acq["cmd"], "maintenance_acquire");
        assert_eq!(acq["ok"], true);
        assert_eq!(acq["maintenance"]["session_id"], "fw-1");
        assert!(hub.current_maintenance().is_some());

        w.write_all(b"{\"cmd\":\"maintenance_release\",\"session_id\":\"fw-1\"}\n")
            .await
            .unwrap();
        let mut got_rel = None;
        for _ in 0..4 {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "ack" {
                got_rel = Some(v);
                break;
            }
        }
        assert_eq!(got_rel.unwrap()["ok"], true);
        assert!(hub.current_maintenance().is_none());

        let _ = shut_tx.send(true);
        let _ = daemon_sim.await;
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn hands_survive_pose_and_disconnect_and_final_frame_is_flushed() {
        for hz in [15, 60] {
            let (hub, _) = IpcHub::new(2.);
            let (client, server) = UnixStream::pair().unwrap();
            let task = tokio::spawn(handle_client(server, hub.clone()));
            let (r, mut w) = client.into_split();
            let mut lines = BufReader::new(r).lines();
            lines.next_line().await.unwrap().unwrap();
            w.write_all(format!("{{\"cmd\":\"subscribe\",\"rate_hz\":{hz}}}\n").as_bytes())
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().unwrap().contains("ack"));
            // Interleave a split command and several state changes.
            w.write_all(b"{\"cmd\":\"rec").await.unwrap();
            let mut h = hub.current_hands();
            for fps in [5., 15., 25.] {
                h.fps = fps;
                hub.update_hands(h.clone(), true, false);
            }
            hub.update_glasses(|s| s.connected = true, false);
            let line = tokio::time::timeout(Duration::from_millis(350), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let state: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(state["hands"]["fps"], 25.);
            assert_eq!(state["connected"], true);
            hub.disconnect_glasses();
            assert_eq!(hub.current_hands(), h);
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("\"connected\":false")
            );
            w.write_all(b"enter\"}\n").await.unwrap();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("\"cmd\":\"recenter\"")
            );
            drop(w);
            task.abort();
        }
    }

    #[tokio::test]
    async fn events_only_wins_over_rate_and_reports_lifecycle_once() {
        let (hub, _) = IpcHub::new(2.);
        let (client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_client(server, hub.clone()));
        let (r, mut w) = client.into_split();
        let mut lines = BufReader::new(r).lines();
        lines.next_line().await.unwrap().unwrap();
        w.write_all(b"{\"cmd\":\"subscribe\",\"events_only\":true,\"rate_hz\":60}\n")
            .await
            .unwrap();
        lines.next_line().await.unwrap().unwrap();
        assert_eq!(hub.effective_broadcast_hz(), 2.);
        let mut h = hub.current_hands();
        h.enabled = true;
        hub.update_hands(h.clone(), true, true);
        h.fps = 25.;
        hub.update_hands(h.clone(), true, true);
        h.error = Some("camera busy".into());
        hub.update_hands(h, true, true);
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(line.contains("hands_state_changed"));
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["hands"]["enabled"], true);
            assert!(event["hands"].get("hands").is_none());
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(40), lines.next_line())
                .await
                .is_err()
        );
        task.abort();
    }

    #[tokio::test]
    async fn mirrored_right_swipe_reaches_events_socket_without_desktop_action() {
        use crate::hands::{HandsConfig, HandsManager};
        use std::sync::atomic::AtomicBool;

        let (hub, mut commands) = IpcHub::new(30.);
        let connected = Arc::new(AtomicBool::new(false));
        let cfg = HandsConfig {
            mode: HandsMode::Passthrough,
            ..Default::default()
        };
        let (mgr, _) = HandsManager::new(cfg, connected.clone());
        let (client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_client(server, hub.clone()));
        let (r, mut w) = client.into_split();
        let mut lines = BufReader::new(r).lines();
        lines.next_line().await.unwrap().unwrap();
        w.write_all(b"{\"cmd\":\"subscribe\",\"events_only\":true}\n")
            .await
            .unwrap();
        lines.next_line().await.unwrap().unwrap();
        for (ts, x) in [(0, 0.3), (80, 0.3), (160, 0.56)] {
            let mut lm = [[x, 0.4, 0.]; 21];
            lm[0][1] = 0.54;
            lm[5][0] -= 0.05;
            lm[17][0] += 0.05;
            lm[4] = [x - 0.01, 0.35, 0.];
            lm[8] = [x, 0.35, 0.];
            let cmd = serde_json::json!({"cmd":"inject_hands","frame":{"ts_ms":ts,"hands":[{"handedness":"right","landmarks":lm}]}});
            w.write_all(format!("{cmd}\n").as_bytes()).await.unwrap();
            let Some(DaemonControl::InjectHands(frame)) = commands.recv().await else {
                panic!("missing frame")
            };
            let update = mgr.inject_raw_frame(frame, 0).await;
            assert!(update.action_ran.is_none());
            crate::daemon::publish_hands_update(&hub, &connected, update);
        }
        let event = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                if msg["event"] == "gesture_triggered" {
                    break msg;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(event["detail"], "swipe_right");
        assert_eq!(event["connected"], false);
        assert_eq!(hub.current_hands().hands.len(), 1);
        task.abort();
    }
}
