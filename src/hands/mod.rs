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
use crate::hands::v4l2::{V4l2Camera, decode_raw_to_rgb_mirrored};
use serde::{Deserialize, Serialize};
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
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
    pub aspect_ratio: Option<f32>,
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
    #[serde(default)]
    pub aspect_ratio: f32,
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
            aspect_ratio: 0.,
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
            target_fps: 30,
            idle_fps: 5,
            idle_sleep_secs: 30.0,
            filter_min_cutoff: 3.0,
            filter_beta: 25.0,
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

/// A single transaction covers a config change, a stop/restart, or a frame.
/// Neither worker ever needs this lock, including while being joined.
pub struct HandsManager {
    state: Mutex<Engine>,
    timing: Arc<CameraTiming>,
    frame_tx: tokio::sync::watch::Sender<Option<CameraMessage>>,
    glasses_connected: Arc<AtomicBool>,
}

struct Engine {
    cfg: HandsConfig,
    disk_state: (bool, HandsMode),
    smoother: HandSmoother,
    gestures: GestureEngine,
    snapshot: HandsSnapshot,
    camera: Option<CameraSession>,
    last_external: Option<u64>,
}

#[derive(Default)]
struct RawFrame {
    data: Vec<u8>,
    width: usize,
    height: usize,
    stride: usize,
    pixelformat: u32,
    source: String,
    ts_ms: u64,
}

#[derive(Default)]
struct LatestRawSlot {
    frame: RawFrame,
    closed: bool,
    error: Option<String>,
}

#[derive(Default)]
struct Capture {
    slot: StdMutex<LatestRawSlot>,
    ready: Condvar,
}

impl Capture {
    fn close(&self, error: Option<String>) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.closed {
            slot.error = error;
            slot.closed = true;
            slot.frame = RawFrame::default();
        }
        self.ready.notify_all();
    }

    fn closed(&self) -> bool {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    // Consume only the latest buffer. Return the previous allocation to the pump.
    fn next(&self, frame: &mut RawFrame, deadline: Instant) -> Result<bool, String> {
        frame.data.clear();
        let mut slot = self.slot.lock().unwrap();
        while !slot.closed {
            let wait = deadline.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                slot = self
                    .ready
                    .wait_timeout_while(slot, wait, |s| !s.closed)
                    .unwrap()
                    .0;
            } else if slot.frame.data.is_empty() {
                slot = self.ready.wait(slot).unwrap();
            } else {
                std::mem::swap(frame, &mut slot.frame);
                return Ok(true);
            }
        }
        match slot.error.take() {
            Some(e) => Err(e),
            None => Ok(false),
        }
    }

    fn pump(&self, device: &str) -> Result<(), String> {
        let mut cam = V4l2Camera::open(Some(device), 640, 480)?;
        let mut scratch = Vec::new();
        let mut last_good = Instant::now();
        let origin = Instant::now();
        let start_ms = crate::ipc::now_unix_ms();
        while !self.closed() {
            if cam.read_raw_frame(&mut scratch, 100)? {
                last_good = Instant::now();
                let mut slot = self.slot.lock().unwrap();
                if slot.closed {
                    break;
                }
                let frame = &mut slot.frame;
                std::mem::swap(&mut frame.data, &mut scratch);
                frame.width = cam.width as usize;
                frame.height = cam.height as usize;
                frame.stride = cam.stride as usize;
                frame.pixelformat = cam.pixelformat;
                frame.source.clone_from(&cam.path);
                frame.ts_ms = start_ms + origin.elapsed().as_millis() as u64;
                self.ready.notify_one();
            } else if last_good.elapsed() >= Duration::from_secs(2) {
                eprintln!("holos: camera {} stalled, reopening stream", cam.path);
                drop(cam);
                let (guard, _) = self
                    .ready
                    .wait_timeout_while(
                        self.slot.lock().unwrap(),
                        Duration::from_millis(120),
                        |s| !s.closed,
                    )
                    .unwrap();
                if guard.closed {
                    return Ok(());
                }
                drop(guard);
                cam = V4l2Camera::open(Some(device), 640, 480)?;
                last_good = Instant::now();
            }
        }
        Ok(())
    }
}

struct CameraSession {
    capture: Arc<Capture>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        self.capture.close(None);
    }
}

#[derive(Clone)]
struct InferredFrame {
    hands: Vec<RawHand>,
    source: String,
    aspect_ratio: f32,
    fps: f32,
    sleeping: bool,
    ts_ms: u64,
}

type CameraMessage = (Arc<Capture>, Result<InferredFrame, String>);

impl CameraTiming {
    fn pace(&self, unseen: Duration) -> (bool, Duration) {
        let sleeping = unseen
            >= Duration::from_millis(
                self.idle_sleep_ms
                    .load(Ordering::Relaxed)
                    .clamp(5000, 300000),
            );
        let target = self.target_fps.load(Ordering::Relaxed).clamp(5, 60);
        let fps = if sleeping {
            self.idle_fps.load(Ordering::Relaxed).clamp(1, target)
        } else {
            target
        };
        (sleeping, Duration::from_secs_f64(1. / fps as f64))
    }
}

fn infer_frames(
    capture: &Arc<Capture>,
    timing: &CameraTiming,
    tx: &tokio::sync::watch::Sender<Option<CameraMessage>>,
) -> Result<(), String> {
    // Fail fast when open failed, without waiting for ONNX optimization.
    let mut frame = RawFrame::default();
    if !capture.next(&mut frame, Instant::now())? {
        return Ok(());
    }
    let mut tracker = OnnxHandTracker::load(&default_models_dir())?;
    let mut rgb = Vec::new();
    let mut deadline = Instant::now();
    let mut last_seen = deadline;
    let mut window = None;
    let mut count = 0;
    let mut fps = 0.;
    let mut was_sleeping = false;
    while capture.next(&mut frame, deadline)? {
        let start = Instant::now();
        decode_raw_to_rgb_mirrored(
            frame.pixelformat,
            &frame.data,
            frame.width,
            frame.height,
            frame.stride,
            &mut rgb,
        );
        let hands = tracker.infer_tracked(&rgb, frame.width, frame.height)?;
        let now = Instant::now();
        if !hands.is_empty() {
            last_seen = now;
        }
        // Decide cadence after inference, so the first positive idle sample wakes immediately.
        let (sleeping, interval) = timing.pace(now - last_seen);
        deadline = start + interval;
        if sleeping != was_sleeping {
            was_sleeping = sleeping;
            if sleeping {
                tracker.reset_tracking();
            }
            window = None;
            count = 0;
            fps = 0.;
        }
        if let Some(first) = window {
            count += 1;
            let elapsed: Duration = now - first;
            if elapsed >= Duration::from_secs(1) || (fps == 0. && count >= 2) {
                fps = (count as f32 / elapsed.as_secs_f32() * 10.).round() / 10.;
                window = Some(now);
                count = 0;
            }
        } else {
            window = Some(now);
        }
        if capture.closed() {
            continue;
        }
        let result = InferredFrame {
            hands,
            source: frame.source.clone(),
            aspect_ratio: frame.width as f32 / frame.height as f32,
            fps,
            sleeping,
            ts_ms: frame.ts_ms,
        };
        if tx.send(Some((capture.clone(), Ok(result)))).is_err() {
            break;
        }
    }
    Ok(())
}

impl Engine {
    async fn stop(&mut self) {
        if let Some(mut session) = self.camera.take() {
            session.capture.close(None);
            let threads = std::mem::take(&mut session.threads);
            let _ = tokio::task::spawn_blocking(move || {
                for handle in threads {
                    let _ = handle.join();
                }
            })
            .await;
        }
        self.last_external = None;
        self.smoother.reset();
        self.gestures.reset();
        self.snapshot = HandsSnapshot::disabled(self.cfg.mode, models_ready());
    }

    async fn fail(&mut self, err: String) {
        eprintln!("holos: hands camera error: {err}");
        self.stop().await;
        self.snapshot.enabled = self.cfg.enabled;
        self.snapshot.error = Some(err);
    }
}

impl HandsManager {
    pub fn new(
        cfg: HandsConfig,
        glasses_connected: Arc<AtomicBool>,
    ) -> (Arc<Self>, mpsc::Receiver<HandsUpdate>) {
        let (tx, rx) = mpsc::channel(32);
        let mgr = Self::with_publisher(cfg, glasses_connected, move |update| {
            let _ = tx.try_send(update);
        });
        (mgr, rx)
    }

    pub(crate) fn with_publisher(
        cfg: HandsConfig,
        glasses_connected: Arc<AtomicBool>,
        publish: impl Fn(HandsUpdate) + Send + 'static,
    ) -> Arc<Self> {
        let (frame_tx, mut rx) = tokio::sync::watch::channel(None);
        let timing = Arc::new(CameraTiming::from_cfg(&cfg));
        let state = Mutex::new(Engine {
            disk_state: (cfg.enabled, cfg.mode),
            smoother: HandSmoother::new(cfg.filter_min_cutoff as f32, cfg.filter_beta as f32),
            gestures: GestureEngine::new(cfg.clone()),
            snapshot: HandsSnapshot::disabled(cfg.mode, models_ready()),
            camera: None,
            last_external: None,
            cfg,
        });
        let mgr = Arc::new(Self {
            state,
            timing,
            frame_tx,
            glasses_connected,
        });
        let weak = Arc::downgrade(&mgr);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(mgr) = weak.upgrade() else {
                    break;
                };
                let mut state = mgr.state.lock().await;
                let Some((capture, result)) = rx.borrow_and_update().clone() else {
                    continue;
                };
                // A notification already in flight from an earlier session must
                // never resurrect a stopped camera or tear down its replacement.
                if !state
                    .camera
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(&capture, &s.capture))
                {
                    continue;
                }
                let update = match result {
                    Ok(frame) => mgr.process_hands(&mut state, frame),
                    Err(err) => {
                        state.fail(err).await;
                        HandsUpdate {
                            snapshot: state.snapshot.clone(),
                            triggered: None,
                            action_ran: None,
                        }
                    }
                };
                publish(update);
            }
        });
        mgr
    }

    pub async fn snapshot(&self) -> HandsSnapshot {
        self.state.lock().await.snapshot.clone()
    }

    pub async fn sync_disk_config(&self, mut next: HandsConfig) -> HandsSnapshot {
        let mut state = self.state.lock().await;
        let old = std::mem::replace(&mut state.disk_state, (next.enabled, next.mode));
        if next.enabled == old.0 {
            next.enabled = state.cfg.enabled;
        }
        if next.mode == old.1 {
            next.mode = state.cfg.mode;
        }
        self.apply(&mut state, next).await
    }

    pub async fn sync_config(&self, next: HandsConfig) -> HandsSnapshot {
        self.apply(&mut *self.state.lock().await, next).await
    }

    pub async fn set_runtime(
        &self,
        enabled: Option<bool>,
        mode: Option<HandsMode>,
    ) -> HandsSnapshot {
        self.apply_command(enabled, mode, false).await
    }

    /// The CLI writes --save before sending hands_set. Advance only the saved
    /// fields so a later tuning reload cannot undo a subsequent hotkey toggle.
    pub(crate) async fn apply_command(
        &self,
        enabled: Option<bool>,
        mode: Option<HandsMode>,
        saved: bool,
    ) -> HandsSnapshot {
        let mut state = self.state.lock().await;
        let mut next = state.cfg.clone();
        if let Some(on) = enabled {
            next.enabled = on;
            if saved {
                state.disk_state.0 = on;
            }
        }
        if let Some(mode) = mode {
            next.mode = mode;
            if saved {
                state.disk_state.1 = mode;
            }
        }
        self.apply(&mut state, next).await
    }

    async fn apply(&self, state: &mut Engine, next: HandsConfig) -> HandsSnapshot {
        let changed_device = state.cfg.camera_device != next.camera_device;
        if next.mode != state.cfg.mode {
            state.snapshot.gesture = GestureState::none();
            for hand in &mut state.snapshot.hands {
                hand.pinched = false;
            }
        }
        self.timing.update(&next);
        state
            .smoother
            .update_params(next.filter_min_cutoff as f32, next.filter_beta as f32);
        state.gestures.update_config(next.clone());
        state.cfg = next;
        if !state.cfg.enabled {
            state.stop().await;
        } else if changed_device || state.camera.as_ref().is_none_or(|s| s.capture.closed()) {
            state.stop().await;
            state.snapshot.enabled = true;
            if !state.snapshot.models_ready {
                state.snapshot.error = Some(
                    "Hand tracking ONNX models not downloaded yet. Run `holos hands setup`.".into(),
                );
            } else if let Err(e) = self.start_camera(state) {
                state.fail(e).await;
            }
        } else {
            state.snapshot.mode = state.cfg.mode;
            state.snapshot.models_ready = models_ready();
        }
        state.snapshot.clone()
    }

    pub async fn stop_camera(&self) {
        self.state.lock().await.stop().await;
    }

    fn start_camera(&self, state: &mut Engine) -> Result<(), String> {
        let capture = Arc::new(Capture::default());
        let session = state.camera.insert(CameraSession {
            capture: capture.clone(),
            threads: Vec::new(),
        });
        let pump = capture.clone();
        let device = state.cfg.camera_device.clone();
        let handle = std::thread::Builder::new()
            .name("holos-v4l2-pump".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| pump.pump(&device))
                    .unwrap_or_else(|_| Err("Camera pump panicked".into()));
                pump.close(result.err());
            })
            .map_err(|e| format!("Cannot start camera pump: {e}"))?;
        session.threads.push(handle);

        let timing = self.timing.clone();
        let tx = self.frame_tx.clone();
        let handle = std::thread::Builder::new()
            .name("holos-hands-infer".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| infer_frames(&capture, &timing, &tx))
                    .unwrap_or_else(|_| Err("Hand inference panicked".into()));
                capture.close(None);
                if let Err(err) = result {
                    let _ = tx.send(Some((capture, Err(err))));
                }
            })
            .map_err(|e| format!("Cannot start hand inference: {e}"))?;
        session.threads.push(handle);
        Ok(())
    }

    pub async fn inject_raw_frame(&self, frame: RawHandFrame, fallback_ts_ms: u64) -> HandsUpdate {
        let mut state = self.state.lock().await;
        let ts_ms = frame.ts_ms.unwrap_or(fallback_ts_ms);
        let fps = state
            .last_external
            .replace(ts_ms)
            .and_then(|last| ts_ms.checked_sub(last))
            .filter(|&dt| dt > 0)
            .map_or(0., |dt| 1000. / dt as f32);
        self.process_hands(
            &mut state,
            InferredFrame {
                hands: frame.hands,
                source: "external".into(),
                aspect_ratio: frame
                    .aspect_ratio
                    .filter(|r| r.is_finite() && (0.1..=10.).contains(r))
                    .unwrap_or(4. / 3.),
                fps,
                sleeping: false,
                ts_ms,
            },
        )
    }

    fn process_hands(&self, state: &mut Engine, frame: InferredFrame) -> HandsUpdate {
        let InferredFrame {
            hands,
            source,
            aspect_ratio,
            fps,
            sleeping,
            ts_ms,
        } = frame;
        if state.snapshot.source != source || state.snapshot.aspect_ratio != aspect_ratio {
            state.smoother.reset();
            state.gestures.reset();
        }
        let y_scale = 1. / aspect_ratio;
        let mut tracked = state.smoother.process_scaled(&hands, ts_ms, y_scale);
        let step = state.gestures.update_scaled(&mut tracked, ts_ms, y_scale);
        let cfg = &state.cfg;
        let mut action_ran = None;
        if cfg.mode == HandsMode::Desktop {
            if let Some(kind) = step.triggered {
                action_ran = dispatch_desktop_gesture(&cfg.desktop_bindings, kind);
            }
            if step.dial_steps != 0 {
                let connected = self.glasses_connected.load(Ordering::Relaxed);
                let dial = dispatch_wrist_dial(&cfg.desktop_bindings, step.dial_steps, connected);
                action_ran = action_ran.or(dial);
            }
        }
        state.snapshot = HandsSnapshot {
            enabled: cfg.enabled,
            active: true,
            mode: cfg.mode,
            source,
            aspect_ratio,
            fps,
            sleeping,
            models_ready: state.snapshot.models_ready,
            error: None,
            hands: tracked,
            gesture: step.gesture,
        };
        HandsUpdate {
            snapshot: state.snapshot.clone(),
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

    #[test]
    fn closing_wakes_paced_and_empty_waits_and_propagates_errors() {
        for failed in [false, true] {
            let capture = Arc::new(Capture::default());
            let c = capture.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(if failed { 10 } else { 0 });
                tx.send(c.next(&mut RawFrame::default(), deadline)).unwrap();
            });
            std::thread::sleep(Duration::from_millis(10));
            capture.close(failed.then(|| "unplugged".into()));
            let outcome = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(
                outcome,
                if failed {
                    Err("unplugged".into())
                } else {
                    Ok(false)
                }
            );
            thread.join().unwrap();
        }
    }

    #[tokio::test]
    async fn stale_messages_cannot_tear_down_new_capture_and_error_reaps_workers() {
        let (mgr, mut updates) = HandsManager::new(
            HandsConfig {
                enabled: true,
                ..Default::default()
            },
            Arc::new(AtomicBool::new(false)),
        );
        let old = Arc::new(Capture::default());
        let current = Arc::new(Capture::default());
        let worker = current.clone();
        let handle = std::thread::spawn(move || {
            assert!(
                !worker
                    .next(&mut RawFrame::default(), Instant::now())
                    .unwrap()
            )
        });
        mgr.state.lock().await.camera = Some(CameraSession {
            capture: current.clone(),
            threads: vec![handle],
        });
        mgr.frame_tx.send(Some((old, Err("stale".into())))).unwrap();
        tokio::task::yield_now().await;
        assert!(updates.try_recv().is_err());
        assert!(!current.closed());
        mgr.frame_tx
            .send(Some((current.clone(), Err("unplugged".into()))))
            .unwrap();
        let update = tokio::time::timeout(Duration::from_secs(1), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.snapshot.error.as_deref(), Some("unplugged"));
        assert!(current.closed() && mgr.state.lock().await.camera.is_none());
        let off = mgr.set_runtime(Some(false), None).await;
        assert!(!off.enabled && off.error.is_none());
    }

    #[tokio::test]
    async fn repeated_open_failure_is_retryable_without_accessing_a_camera() {
        if !models_ready() {
            return;
        }
        let cfg = HandsConfig {
            enabled: true,
            camera_device: "/dev/null".into(),
            ..Default::default()
        };
        let (mgr, mut updates) = HandsManager::new(cfg.clone(), Arc::new(AtomicBool::new(false)));
        for _ in 0..2 {
            let starting = mgr.sync_config(cfg.clone()).await;
            assert!(starting.enabled && !starting.active && starting.error.is_none());
            let update = tokio::time::timeout(Duration::from_secs(2), updates.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                update
                    .snapshot
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("/dev/null"))
            );
            assert!(mgr.state.lock().await.camera.is_none());
        }
    }

    #[test]
    fn idle_to_active_uses_next_active_interval() {
        let t = CameraTiming::from_cfg(&HandsConfig::default());
        assert_eq!(
            t.pace(Duration::from_secs(31)),
            (true, Duration::from_millis(200))
        );
        let (sleeping, interval) = t.pace(Duration::ZERO);
        assert!(!sleeping);
        assert!(
            (interval.as_secs_f64() - 1.0 / 30.0).abs() < 1e-4,
            "unexpected active interval: {interval:?}"
        );
    }

    #[tokio::test]
    async fn injection_does_not_turn_on_camera() {
        let (mgr, _) = HandsManager::new(HandsConfig::default(), Arc::new(AtomicBool::new(false)));
        mgr.inject_raw_frame(RawHandFrame::default(), 0).await;
        let s = mgr
            .inject_raw_frame(RawHandFrame::default(), 50)
            .await
            .snapshot;
        assert!(!s.enabled && s.active && s.source == "external");
        assert_eq!(s.fps, 20.);
    }

    #[tokio::test]
    async fn saved_change_then_hotkey_survives_unrelated_reload() {
        let cfg = HandsConfig {
            enabled: true,
            mode: HandsMode::Desktop,
            ..Default::default()
        };
        let (mgr, _) = HandsManager::new(cfg, Arc::new(AtomicBool::new(false)));
        mgr.apply_command(Some(false), Some(HandsMode::Spatial), true)
            .await;
        mgr.set_runtime(None, Some(HandsMode::Passthrough)).await;
        let next = HandsConfig {
            enabled: false,
            mode: HandsMode::Spatial,
            ..Default::default()
        };
        let snapshot = mgr.sync_disk_config(next).await;
        assert_eq!(snapshot.mode, HandsMode::Passthrough);
        assert!(!snapshot.enabled);
    }
}
