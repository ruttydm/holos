//! Standalone & AR Camera Hand-Tracking and Gesture Engine for Holos.
//!
//! Runs completely independently of AR glasses: works on a bare laptop over the keyboard
//! (using your webcam via V4L2 + pure-Rust MediaPipe ONNX) OR alongside any AR glasses,
//! streaming 21-joint `TrackedHand` landmarks + gestures over `holos.sock` v2 so Hyprland,
//! Holofacts, and `parts` share one Stark Lab hand/pose bus with zero webcam conflicts.
//!
//! Privacy-first: camera is OFF by default (`enabled = false`).

pub mod filter;
pub mod gestures;
pub mod tracker;
pub mod v4l2;

use crate::hands::filter::HandSmoother;
use crate::hands::gestures::{GestureEngine, dispatch_desktop_gesture, dispatch_wrist_dial};
use crate::hands::tracker::{
    HANDPOSE_MODEL_FILE, HANDPOSE_MODEL_URL, OnnxHandTracker, PALM_MODEL_FILE, PALM_MODEL_URL,
};
use crate::hands::v4l2::V4l2Camera;
use serde::{Deserialize, Serialize};
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandsMode {
    /// Standalone laptop / desktop gesture control (Hyprland workspaces, volume/brightness dial, media).
    #[default]
    Desktop,
    /// 3D / Stark Lab mode (Holofacts, `parts` CAD): streams 21-joint landmarks + 3D gestures and suppresses desktop workspace swipes.
    Spatial,
    /// Raw stream only: publishes landmarks & gestures without firing desktop actions.
    Passthrough,
}

impl HandsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Spatial => "spatial",
            Self::Passthrough => "passthrough",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "desktop" | "laptop" => Some(Self::Desktop),
            "spatial" | "3d" | "holo" | "cad" => Some(Self::Spatial),
            "passthrough" | "stream" | "raw" => Some(Self::Passthrough),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Handedness {
    Left,
    Right,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GestureKind {
    #[default]
    None,
    PinchDrag,
    WristDial,
    TwoHandZoom,
    TwoHandExplode,
    PalmSweep,
    PointDwell,
    SwipeLeft,
    SwipeRight,
    SwipeUp,
    SwipeDown,
    OpenPalmHold,
}

impl GestureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PinchDrag => "pinch_drag",
            Self::WristDial => "wrist_dial",
            Self::TwoHandZoom => "two_hand_zoom",
            Self::TwoHandExplode => "two_hand_explode",
            Self::PalmSweep => "palm_sweep",
            Self::PointDwell => "point_dwell",
            Self::SwipeLeft => "swipe_left",
            Self::SwipeRight => "swipe_right",
            Self::SwipeUp => "swipe_up",
            Self::SwipeDown => "swipe_down",
            Self::OpenPalmHold => "open_palm_hold",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawHand {
    #[serde(default)]
    pub handedness: Handedness,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
    pub landmarks: [[f32; 3]; 21],
}

fn default_confidence() -> f32 {
    0.95
}

/// External frame injection payload for `{"cmd":"inject_hands","frame":{...}}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawHandFrame {
    #[serde(default)]
    pub ts_ms: Option<u64>,
    #[serde(default)]
    pub hands: Vec<RawHand>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackedHand {
    pub id: u32,
    pub handedness: Handedness,
    pub confidence: f32,
    pub landmarks: [[f32; 3]; 21],
    pub palm_center: [f32; 3],
    pub palm_width: f32,
    pub palm_normal: [f32; 3],
    pub wrist_roll_deg: f32,
    pub pinch_ratio: f32,
    pub pinched: bool,
    pub open_palm: bool,
    pub pointing: bool,
    pub velocity: [f32; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GestureState {
    pub kind: GestureKind,
    pub active: bool,
    pub delta: [f32; 3],
    pub roll_delta_deg: f32,
    pub cursor: [f32; 2],
    pub dwell_progress: f32,
}

impl GestureState {
    pub fn none() -> Self {
        Self {
            kind: GestureKind::None,
            active: false,
            delta: [0.0, 0.0, 0.0],
            roll_delta_deg: 0.0,
            cursor: [0.5, 0.5],
            dwell_progress: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandsSnapshot {
    pub enabled: bool,
    pub active: bool,
    pub mode: HandsMode,
    pub source: String,
    pub fps: f32,
    pub sleeping: bool,
    pub models_ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub hands: Vec<TrackedHand>,
    pub gesture: GestureState,
}

impl HandsSnapshot {
    pub fn disabled(mode: HandsMode, models_ready: bool) -> Self {
        Self {
            enabled: false,
            active: false,
            mode,
            source: "none".into(),
            fps: 0.0,
            sleeping: false,
            models_ready,
            error: None,
            hands: Vec::new(),
            gesture: GestureState::none(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopGestureBindings {
    pub swipe_left: Vec<String>,
    pub swipe_right: Vec<String>,
    pub swipe_up: Vec<String>,
    pub swipe_down: Vec<String>,
    pub open_palm_hold: Vec<String>,
    pub point_dwell: Vec<String>,
    /// What wrist twist controls while pinched: "auto" (brightness if glasses worn else volume), "volume", "brightness", or "none".
    pub wrist_dial: String,
}

impl Default for DesktopGestureBindings {
    fn default() -> Self {
        Self {
            swipe_left: vec![
                "hyprctl".into(),
                "dispatch".into(),
                "workspace".into(),
                "r-1".into(),
            ],
            swipe_right: vec![
                "hyprctl".into(),
                "dispatch".into(),
                "workspace".into(),
                "r+1".into(),
            ],
            swipe_up: vec![
                "hyprctl".into(),
                "dispatch".into(),
                "togglespecialworkspace".into(),
            ],
            swipe_down: Vec::new(),
            open_palm_hold: vec!["playerctl".into(), "play-pause".into()],
            point_dwell: Vec::new(),
            wrist_dial: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HandsConfig {
    /// Camera hand tracking master switch (OFF by default for privacy & 0% idle CPU).
    pub enabled: bool,
    /// Interaction mode: "desktop" (standalone laptop shortcuts), "spatial" (3D Holofacts/CAD), or "passthrough".
    pub mode: HandsMode,
    /// V4L2 device path (e.g. "/dev/video0") or "auto".
    pub camera_device: String,
    /// Target capture/inference rate when a hand is present (Hz).
    pub target_fps: u32,
    /// Idle sleep rate (Hz) after `idle_sleep_secs` with no hand visible.
    pub idle_fps: u32,
    /// Seconds with no hand visible before throttling camera/inference down to `idle_fps`.
    pub idle_sleep_secs: f64,
    /// One-Euro filter minimum cutoff frequency (Hz).
    pub filter_min_cutoff: f64,
    /// One-Euro filter speed responsiveness beta.
    pub filter_beta: f64,
    /// Pinch clutch engage threshold (thumb-index distance / palm width).
    pub pinch_engage_ratio: f64,
    /// Pinch clutch release threshold (hysteresis).
    pub pinch_release_ratio: f64,
    /// Minimum dwell (ms) before pinch clutch engages.
    pub pinch_dwell_ms: u64,
    /// Palm-normalized travel needed to fire a directional swipe.
    pub swipe_threshold: f64,
    /// Cooldown (ms) between discrete swipe triggers.
    pub cooldown_ms: u64,
    /// Degrees of wrist twist per discrete volume/brightness step.
    pub dial_step_deg: f64,
    /// Steady open-palm hold duration (ms) to trigger media toggle.
    pub palm_hold_ms: u64,
    /// Steady index point dwell duration (ms).
    pub point_dwell_ms: u64,
    /// Bottom Y cutoff (`0..1`) in Desktop mode so hands resting on the laptop keyboard don't trigger gestures.
    pub keyboard_guard_y: f64,
    pub desktop_bindings: DesktopGestureBindings,
}

impl Default for HandsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: HandsMode::Desktop,
            camera_device: "auto".into(),
            target_fps: 25,
            idle_fps: 5,
            idle_sleep_secs: 30.0,
            filter_min_cutoff: 1.2,
            filter_beta: 0.04,
            pinch_engage_ratio: 0.45,
            pinch_release_ratio: 0.75,
            pinch_dwell_ms: 80,
            swipe_threshold: 0.85,
            cooldown_ms: 550,
            dial_step_deg: 12.0,
            palm_hold_ms: 600,
            point_dwell_ms: 500,
            keyboard_guard_y: 0.88,
            desktop_bindings: DesktopGestureBindings::default(),
        }
    }
}

pub fn default_models_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("holos").join("models");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("holos")
        .join("models")
}

pub fn models_ready() -> bool {
    let dir = default_models_dir();
    dir.join(PALM_MODEL_FILE).exists() && dir.join(HANDPOSE_MODEL_FILE).exists()
}

/// Download the Apache-2.0 OpenCV MediaPipe ONNX palm + 21-landmark models (~7.8 MB total).
pub async fn setup_models() -> Result<PathBuf, String> {
    let dir = default_models_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create {}: {e}", dir.display()))?;

    for &(file, url) in &[
        (PALM_MODEL_FILE, PALM_MODEL_URL),
        (HANDPOSE_MODEL_FILE, HANDPOSE_MODEL_URL),
    ] {
        let dest = dir.join(file);
        if dest.exists() {
            eprintln!("holos: model already present: {}", dest.display());
            continue;
        }
        let tmp = dest.with_extension("onnx.tmp");
        eprintln!("holos: downloading {file}...");
        let status = tokio::process::Command::new("curl")
            .args(["-fsSL", url, "-o"])
            .arg(&tmp)
            .status()
            .await
            .map_err(|e| format!("Failed to launch curl: {e}"))?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("Failed to download {url}"));
        }
        std::fs::rename(&tmp, &dest)
            .map_err(|e| format!("Failed to move {}: {e}", dest.display()))?;
    }
    Ok(dir)
}

/// Output frame emitted by the `HandsEngine` to the daemon IPC hub.
#[derive(Debug, Clone)]
pub struct HandsUpdate {
    pub snapshot: HandsSnapshot,
    pub triggered: Option<GestureKind>,
    pub action_ran: Option<String>,
}

/// Live camera pacing parameters shared atomically with the capture thread so
/// `hands.target_fps`, `hands.idle_fps`, and `hands.idle_sleep_secs` take effect immediately.
struct CameraTiming {
    target_fps: AtomicU32,
    idle_fps: AtomicU32,
    idle_sleep_ms: AtomicU64,
}

impl CameraTiming {
    fn from_cfg(cfg: &HandsConfig) -> Self {
        let target = cfg.target_fps.clamp(5, 60);
        let idle = cfg.idle_fps.clamp(1, target);
        let sleep_ms = (cfg.idle_sleep_secs.clamp(5.0, 300.0) * 1000.0).round() as u64;
        Self {
            target_fps: AtomicU32::new(target),
            idle_fps: AtomicU32::new(idle),
            idle_sleep_ms: AtomicU64::new(sleep_ms),
        }
    }

    fn update(&self, cfg: &HandsConfig) {
        let target = cfg.target_fps.clamp(5, 60);
        let idle = cfg.idle_fps.clamp(1, target);
        let sleep_ms = (cfg.idle_sleep_secs.clamp(5.0, 300.0) * 1000.0).round() as u64;
        self.target_fps.store(target, Ordering::Relaxed);
        self.idle_fps.store(idle, Ordering::Relaxed);
        self.idle_sleep_ms.store(sleep_ms, Ordering::Relaxed);
    }
}

/// Manages camera lifecycle, ONNX inference worker thread, One-Euro smoothing,
/// Clutch FSM, and external `inject_hands` frames.
pub struct HandsManager {
    cfg: Mutex<HandsConfig>,
    /// Last `(enabled, mode)` seen from disk (`config.toml`) so unrelated `config set` reloads
    /// never revert a runtime hotkey toggle (e.g. turning the camera back on unexpectedly).
    disk_state: Mutex<(bool, HandsMode)>,
    timing: Arc<CameraTiming>,
    smoother: Mutex<HandSmoother>,
    gestures: Mutex<GestureEngine>,
    snapshot: Mutex<HandsSnapshot>,
    cam_stop: Mutex<Option<Arc<AtomicBool>>>,
    cam_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    frame_tx: mpsc::Sender<CameraFrameMsg>,
    glasses_connected: Arc<AtomicBool>,
}

enum CameraFrameMsg {
    Webcam {
        hands: Vec<RawHand>,
        fps: f32,
        sleeping: bool,
        ts_ms: u64,
    },
    Error(String),
}

impl HandsManager {
    pub fn new(
        cfg: HandsConfig,
        glasses_connected: Arc<AtomicBool>,
    ) -> (Arc<Self>, mpsc::Receiver<HandsUpdate>) {
        let (frame_tx, frame_rx) = mpsc::channel(8);
        let (update_tx, update_rx) = mpsc::channel(32);

        let smoother = HandSmoother::new(cfg.filter_min_cutoff as f32, cfg.filter_beta as f32);
        let gestures = GestureEngine::new(cfg.clone());
        let initial = HandsSnapshot::disabled(cfg.mode, models_ready());
        let disk_init = (cfg.enabled, cfg.mode);
        let timing = Arc::new(CameraTiming::from_cfg(&cfg));

        let mgr = Arc::new(Self {
            cfg: Mutex::new(cfg),
            disk_state: Mutex::new(disk_init),
            timing,
            smoother: Mutex::new(smoother),
            gestures: Mutex::new(gestures),
            snapshot: Mutex::new(initial),
            cam_stop: Mutex::new(None),
            cam_thread: Mutex::new(None),
            frame_tx,
            glasses_connected,
        });

        let runner = mgr.clone();
        tokio::spawn(async move {
            runner.consume_camera_frames(frame_rx, update_tx).await;
        });

        (mgr, update_rx)
    }

    pub async fn snapshot(&self) -> HandsSnapshot {
        self.snapshot.lock().await.clone()
    }

    /// Reload from `config.toml`: applies all tuning fields live (including `target_fps`),
    /// preserves any unsaved runtime `enabled`/`mode` toggle unless the on-disk value itself
    /// changed since the previous load, and auto-starts the camera if models just became ready.
    pub async fn sync_disk_config(&self, mut next: HandsConfig) -> HandsSnapshot {
        let (cur_enabled, cur_mode) = {
            let g = self.cfg.lock().await;
            (g.enabled, g.mode)
        };
        {
            let mut disk = self.disk_state.lock().await;
            if next.enabled == disk.0 {
                next.enabled = cur_enabled;
            } else {
                disk.0 = next.enabled;
            }
            if next.mode == disk.1 {
                next.mode = cur_mode;
            } else {
                disk.1 = next.mode;
            }
        }
        self.sync_config(next).await
    }

    pub async fn sync_config(&self, next: HandsConfig) -> HandsSnapshot {
        let prev_enabled = {
            let mut guard = self.cfg.lock().await;
            let prev = guard.enabled;
            *guard = next.clone();
            prev
        };
        self.timing.update(&next);
        self.smoother
            .lock()
            .await
            .update_params(next.filter_min_cutoff as f32, next.filter_beta as f32);
        self.gestures.lock().await.update_config(next.clone());

        let cam_running = self.cam_stop.lock().await.is_some();
        if next.enabled && (!prev_enabled || (!cam_running && models_ready())) {
            self.start_camera(next.clone()).await;
        } else if !next.enabled && prev_enabled {
            self.stop_camera().await;
        } else if next.enabled {
            let mut snap = self.snapshot.lock().await;
            snap.mode = next.mode;
            snap.models_ready = models_ready();
        } else {
            let mut snap = self.snapshot.lock().await;
            *snap = HandsSnapshot::disabled(next.mode, models_ready());
        }
        self.snapshot().await
    }

    /// Runtime toggle/mode change from IPC (`{"cmd":"hands_set","enabled":...,"mode":...}`).
    pub async fn set_runtime(
        &self,
        enabled: Option<bool>,
        mode: Option<HandsMode>,
    ) -> HandsSnapshot {
        let mut next = self.cfg.lock().await.clone();
        if let Some(en) = enabled {
            next.enabled = en;
        }
        if let Some(m) = mode {
            next.mode = m;
        }
        self.sync_config(next).await
    }

    /// Process a raw 21-landmark frame injected over IPC (`{"cmd":"inject_hands","frame":...}`).
    pub async fn inject_raw_frame(
        &self,
        frame: RawHandFrame,
        fallback_ts_ms: u64,
    ) -> HandsUpdate {
        let ts_ms = frame.ts_ms.unwrap_or(fallback_ts_ms);
        self.process_hands(&frame.hands, "external", 30.0, false, ts_ms)
            .await
    }

    pub async fn stop_camera(&self) {
        if let Some(flag) = self.cam_stop.lock().await.take() {
            flag.store(true, Ordering::Relaxed);
        }
        // Wait for the capture thread to drop V4l2Camera and release /dev/video0 before returning
        // so an immediate restart never hits EBUSY.
        if let Some(handle) = self.cam_thread.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
        self.smoother.lock().await.reset();
        self.gestures.lock().await.reset();
        let mode = self.cfg.lock().await.mode;
        *self.snapshot.lock().await = HandsSnapshot::disabled(mode, models_ready());
    }

    async fn start_camera(&self, cfg: HandsConfig) {
        self.stop_camera().await;
        let ready = models_ready();
        if !ready {
            let mut snap = self.snapshot.lock().await;
            snap.enabled = true;
            snap.active = false;
            snap.mode = cfg.mode;
            snap.source = "none".into();
            snap.models_ready = false;
            snap.error = Some(
                "Hand tracking ONNX models not downloaded yet. Run `holos hands setup`.".into(),
            );
            return;
        }

        let stop = Arc::new(AtomicBool::new(false));
        *self.cam_stop.lock().await = Some(stop.clone());
        {
            let mut snap = self.snapshot.lock().await;
            snap.enabled = true;
            snap.active = true;
            snap.mode = cfg.mode;
            snap.source = "webcam".into();
            snap.models_ready = true;
            snap.error = None;
        }

        let tx = self.frame_tx.clone();
        let device = cfg.camera_device.clone();
        let timing = self.timing.clone();
        let models_dir = default_models_dir();

        let handle = std::thread::Builder::new()
            .name("holos-hands-cam".into())
            .spawn(move || {
                let tracker = match OnnxHandTracker::load(&models_dir) {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = tx.blocking_send(CameraFrameMsg::Error(e));
                        return;
                    }
                };
                let mut cam = match V4l2Camera::open(Some(&device), 640, 480) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.blocking_send(CameraFrameMsg::Error(e));
                        return;
                    }
                };
                let w = cam.width as usize;
                let h = cam.height as usize;
                let mut rgb = Vec::with_capacity(w * h * 3);
                let mut last_hand_seen = Instant::now();
                let mut fps_win_start = Instant::now();
                let mut fps_count = 0u32;
                let mut measured_fps = 0.0f32;

                while !stop.load(Ordering::Relaxed) {
                    let tick_start = Instant::now();
                    let target_fps = timing.target_fps.load(Ordering::Relaxed).clamp(5, 60);
                    let idle_fps = timing.idle_fps.load(Ordering::Relaxed).clamp(1, target_fps);
                    let sleep_after = Duration::from_millis(
                        timing.idle_sleep_ms.load(Ordering::Relaxed).clamp(5_000, 300_000),
                    );
                    let sleeping = last_hand_seen.elapsed() >= sleep_after;
                    let interval = Duration::from_secs_f64(
                        1.0 / (if sleeping { idle_fps } else { target_fps }) as f64,
                    );

                    match cam.read_rgb_frame(&mut rgb, 200) {
                        Ok(true) => match tracker.infer(&rgb, w, h) {
                            Ok(hands) => {
                                if !hands.is_empty() {
                                    last_hand_seen = Instant::now();
                                }
                                fps_count += 1;
                                let win = fps_win_start.elapsed().as_secs_f32();
                                if win >= 1.0 {
                                    measured_fps = (fps_count as f32 / win * 10.0).round() / 10.0;
                                    fps_count = 0;
                                    fps_win_start = Instant::now();
                                }
                                let ts_ms = crate::ipc::now_unix_ms();
                                let _ = tx.try_send(CameraFrameMsg::Webcam {
                                    hands,
                                    fps: measured_fps,
                                    sleeping,
                                    ts_ms,
                                });
                            }
                            Err(e) => {
                                let _ = tx.blocking_send(CameraFrameMsg::Error(e));
                                break;
                            }
                        },
                        Ok(false) => {}
                        Err(e) => {
                            let _ = tx.blocking_send(CameraFrameMsg::Error(e));
                            break;
                        }
                    }

                    let mut remaining = interval.saturating_sub(tick_start.elapsed());
                    while !remaining.is_zero() && !stop.load(Ordering::Relaxed) {
                        let chunk = remaining.min(Duration::from_millis(20));
                        std::thread::sleep(chunk);
                        remaining = remaining.saturating_sub(chunk);
                    }
                }
            });
        if let Ok(h) = handle {
            *self.cam_thread.lock().await = Some(h);
        }
    }

    async fn consume_camera_frames(
        &self,
        mut rx: mpsc::Receiver<CameraFrameMsg>,
        out_tx: mpsc::Sender<HandsUpdate>,
    ) {
        while let Some(msg) = rx.recv().await {
            match msg {
                CameraFrameMsg::Webcam {
                    hands,
                    fps,
                    sleeping,
                    ts_ms,
                } => {
                    if !self.cfg.lock().await.enabled {
                        continue;
                    }
                    let update = self
                        .process_hands(&hands, "webcam", fps, sleeping, ts_ms)
                        .await;
                    let _ = out_tx.try_send(update);
                }
                CameraFrameMsg::Error(err) => {
                    eprintln!("holos: hands camera error: {err}");
                    let mode = self.cfg.lock().await.mode;
                    let snap = HandsSnapshot {
                        enabled: self.cfg.lock().await.enabled,
                        active: false,
                        mode,
                        source: "none".into(),
                        fps: 0.0,
                        sleeping: false,
                        models_ready: models_ready(),
                        error: Some(err),
                        hands: Vec::new(),
                        gesture: GestureState::none(),
                    };
                    *self.snapshot.lock().await = snap.clone();
                    let _ = out_tx.try_send(HandsUpdate {
                        snapshot: snap,
                        triggered: None,
                        action_ran: None,
                    });
                }
            }
        }
    }

    async fn process_hands(
        &self,
        raw: &[RawHand],
        source: &str,
        fps: f32,
        sleeping: bool,
        ts_ms: u64,
    ) -> HandsUpdate {
        let mut tracked = self.smoother.lock().await.process(raw, ts_ms);
        let step = self.gestures.lock().await.update(&mut tracked, ts_ms);
        let cfg = self.cfg.lock().await.clone();

        let mut action_ran = None;
        if cfg.mode == HandsMode::Desktop {
            if let Some(kind) = step.triggered {
                action_ran = dispatch_desktop_gesture(&cfg.desktop_bindings, kind).await;
            }
            if step.dial_steps != 0 {
                let connected = self.glasses_connected.load(Ordering::Relaxed);
                let dial = dispatch_wrist_dial(&cfg.desktop_bindings, step.dial_steps, connected)
                    .await;
                if action_ran.is_none() {
                    action_ran = dial;
                }
            }
        }

        let snap = HandsSnapshot {
            enabled: cfg.enabled || source == "external",
            active: true,
            mode: cfg.mode,
            source: source.into(),
            fps,
            sleeping,
            models_ready: models_ready(),
            error: None,
            hands: tracked,
            gesture: step.gesture,
        };
        *self.snapshot.lock().await = snap.clone();

        HandsUpdate {
            snapshot: snap,
            triggered: step.triggered,
            action_ran,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disk_reload_preserves_runtime_toggle_and_updates_fps_live() {
        let mut init = HandsConfig::default();
        init.enabled = false;
        init.mode = HandsMode::Desktop;
        init.target_fps = 25;

        let glasses = Arc::new(AtomicBool::new(false));
        let (mgr, _rx) = HandsManager::new(init.clone(), glasses);

        // Runtime mode switch without writing to disk
        let snap = mgr.set_runtime(None, Some(HandsMode::Spatial)).await;
        assert_eq!(snap.mode, HandsMode::Spatial);
        assert!(!snap.enabled);

        // Unrelated config reload (e.g. changing target_fps to 15) must keep runtime mode
        // and apply the new target_fps immediately to the shared atomic timing.
        let mut reloaded = init.clone();
        reloaded.target_fps = 15;
        let snap2 = mgr.sync_disk_config(reloaded).await;
        assert_eq!(snap2.mode, HandsMode::Spatial);
        assert!(!snap2.enabled);
        assert_eq!(mgr.timing.target_fps.load(Ordering::Relaxed), 15);

        // Explicit disk mode change IS honored.
        let mut explicit = init.clone();
        explicit.mode = HandsMode::Passthrough;
        let snap3 = mgr.sync_disk_config(explicit).await;
        assert_eq!(snap3.mode, HandsMode::Passthrough);
    }
}
