//! Privacy-first, ultra-low-latency non-language acoustic trigger engine for Holos.
//!
//! Works **both standalone on a bare laptop** (zero AR glasses needed) and paired with AR
//! glasses + bare-hand tracking over the unified `holos.sock` v2 bus.
//!
//! Privacy guarantee:
//! - Microphone is **OFF by default** (`acoustic.enabled = false`, 0% idle CPU).
//! - Audio is processed purely in-memory on-device (16 kHz mono, 10 ms hops) and discarded
//!   immediately; personal calibration stores only 24-dim feature signatures (`0600`), never raw PCM.
//! - Stopping capture joins the worker thread and closes the audio stream before acknowledging OFF.

pub mod capture;
pub mod dsp;
pub mod engine;
pub mod profile;
pub mod train;

use crate::acoustic::capture::{AudioCapture, cancel_subprocess_capture};
use crate::acoustic::dsp::HOP_SAMPLES;
use crate::acoustic::engine::{AcousticEngine, AcousticEvent};
use crate::acoustic::profile::AcousticProfile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcousticMode {
    /// Hands-free laptop / desktop companion controls (workspace switch, media pause).
    #[default]
    Desktop,
    /// 3D / Stark Lab mode (Holofacts, `parts` CAD): streams clicks & hiss clutch over `holos.sock` and suppresses desktop bindings.
    Spatial,
    /// Raw telemetry stream only: publishes acoustic triggers & holds over `holos.sock` without running desktop commands.
    Passthrough,
}

impl AcousticMode {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopAcousticBindings {
    /// Single tongue click ("tck"). Empty by default on Desktop so normal mouse/keyboard use
    /// stays untouched; always streamed in Spatial mode.
    pub click: Vec<String>,
    /// Double tongue click ("tck-tck") — hands-free Omarchy workspace switch (`SUPER+TAB` equivalent).
    pub double_click: Vec<String>,
    /// Lip pop ("pop") — hands-free media pause via Omarchy shell IPC (pause-only by default so
    /// an accidental trigger never starts loud playback during a conversation).
    pub pop: Vec<String>,
    /// Soft hiss ("tss"/"shh") hold engage — optional custom command.
    pub hiss_start: Vec<String>,
    /// Soft hiss hold release — optional custom command.
    pub hiss_end: Vec<String>,
    /// Pure whistle hold engage — optional custom command.
    pub whistle_start: Vec<String>,
    /// Pure whistle hold release — optional custom command.
    pub whistle_end: Vec<String>,
    /// Bindings for any user-trained custom sound name (e.g. `snap = [...]`).
    #[serde(default)]
    pub custom: BTreeMap<String, Vec<String>>,
}

impl Default for DesktopAcousticBindings {
    fn default() -> Self {
        Self {
            click: Vec::new(),
            double_click: vec![
                "hyprctl".into(),
                "dispatch".into(),
                "workspace".into(),
                "m+1".into(),
            ],
            pop: vec![
                "omarchy-shell".into(),
                "-q".into(),
                "media".into(),
                "pause".into(),
            ],
            hiss_start: Vec::new(),
            hiss_end: Vec::new(),
            whistle_start: Vec::new(),
            whistle_end: Vec::new(),
            custom: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AcousticConfig {
    /// Microphone acoustic trigger master switch (OFF by default for privacy & 0% idle CPU).
    pub enabled: bool,
    /// Interaction mode: "desktop" (companion laptop shortcuts), "spatial" (Holofacts/CAD), or "passthrough".
    pub mode: AcousticMode,
    /// PipeWire / PulseAudio source name (e.g. "omarchy_asahi_mic") or "auto" for default mic.
    pub device: String,
    /// Minimum dB above adaptive ambient noise floor required to open the VAD gate.
    pub vad_snr_db: f64,
    /// Minimum absolute RMS level (dBFS) to consider.
    pub min_db: f64,
    /// Minimum classifier confidence (`0.0..=1.0`) to emit a trigger.
    pub confidence_threshold: f64,
    /// Refractory cooldown (ms) between discrete triggers.
    pub cooldown_ms: u64,
    /// Max gap (ms) between two clicks to compose `double_click`.
    pub double_click_window_ms: u64,
    /// If false (default), single `click` fires immediately (~30 ms DSP) and a 2nd click emits `double_click`.
    /// Set true to wait `double_click_window_ms` before emitting single `click` when both are bound.
    pub double_click_defer_single: bool,
    /// Sustained hiss/whistle onset duration (ms) before engaging hold clutch.
    pub hold_onset_ms: u64,
    /// Quiet hysteresis (ms) before releasing an active hold clutch.
    pub hold_release_ms: u64,
    /// Reject rhythmic keyboard typing trains and laptop-chassis keystroke thuds.
    pub typing_guard: bool,
    /// Reject multi-frame speech/coughs and briefly suppress trailing spoken plosives.
    pub speech_guard: bool,
    /// Keep built-in zero-shot click/pop/hiss/whistle detectors active for untrained sounds.
    pub builtin_detectors: bool,
    pub desktop_bindings: DesktopAcousticBindings,
}

impl Default for AcousticConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: AcousticMode::Desktop,
            device: "auto".into(),
            vad_snr_db: 12.0,
            min_db: -48.0,
            confidence_threshold: 0.62,
            cooldown_ms: 160,
            double_click_window_ms: 280,
            double_click_defer_single: false,
            hold_onset_ms: 80,
            hold_release_ms: 65,
            typing_guard: true,
            speech_guard: true,
            builtin_detectors: true,
            desktop_bindings: DesktopAcousticBindings::default(),
        }
    }
}

/// Summary of the most recent acoustic trigger (included in `AcousticSnapshot`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticTrigger {
    pub sound: String,
    pub confidence: f32,
    pub latency_ms: u32,
    pub ts_ms: u64,
}

/// Live acoustic state published inside every `holos.sock` v2 `"type": "state"` message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcousticSnapshot {
    pub enabled: bool,
    pub active: bool,
    pub mode: AcousticMode,
    pub source: String,
    pub listening: bool,
    pub noise_floor_db: f32,
    pub level_db: f32,
    pub profile_sounds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_trigger: Option<AcousticTrigger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_hold: Option<String>,
    pub hold_duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suppressed_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AcousticSnapshot {
    pub fn disabled(mode: AcousticMode, profile_sounds: Vec<String>) -> Self {
        Self {
            enabled: false,
            active: false,
            mode,
            source: "none".into(),
            listening: false,
            noise_floor_db: -65.0,
            level_db: -96.0,
            profile_sounds,
            last_trigger: None,
            active_hold: None,
            hold_duration_ms: 0,
            suppressed_reason: None,
            error: None,
        }
    }
}

/// Deterministic event injection payload for `{"cmd":"inject_acoustic","event":{...}}`.
/// Simulation-only by default (`execute_actions = false`) so test injections never fire desktop
/// shortcuts or falsify microphone privacy indicators.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectAcousticEvent {
    pub sound: String,
    /// `"trigger"` (default), `"hold_start"`, or `"hold_end"`.
    #[serde(default = "default_inject_kind")]
    pub kind: String,
    #[serde(default = "default_inject_confidence")]
    pub confidence: f32,
    #[serde(default = "default_inject_latency")]
    pub latency_ms: u32,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub ts_ms: Option<u64>,
    /// Explicitly opt in to running desktop actions during injection (default: `false`).
    #[serde(default)]
    pub execute_actions: bool,
}

fn default_inject_kind() -> String {
    "trigger".into()
}

fn default_inject_confidence() -> f32 {
    0.95
}

fn default_inject_latency() -> u32 {
    24
}

/// Update forwarded from `AcousticManager` to the daemon IPC hub.
#[derive(Debug, Clone)]
pub struct AcousticUpdate {
    pub snapshot: AcousticSnapshot,
    /// Discrete event tag for `"acoustic_triggered"` (`"click"`, `"double_click"`, `"hiss_start"`, `"hiss_end"`, ...).
    pub triggered_label: Option<String>,
    pub action_ran: Option<String>,
    pub immediate: bool,
}

enum CaptureWorkerMsg {
    Ready {
        epoch: u64,
        source: String,
    },
    Telemetry {
        epoch: u64,
        level_db: f32,
        noise_floor_db: f32,
        active_hold: Option<String>,
        hold_duration_ms: u64,
        suppressed_reason: Option<String>,
    },
    Event {
        epoch: u64,
        event: AcousticEvent,
        level_db: f32,
        noise_floor_db: f32,
    },
    Error {
        epoch: u64,
        error: String,
    },
    Exited {
        epoch: u64,
    },
}

enum WorkerControl {
    Config(AcousticConfig),
    Profile(AcousticProfile),
}

struct WorkerHandle {
    epoch: u64,
    stop: Arc<AtomicBool>,
    child_pid: Arc<AtomicI32>,
    ctrl_tx: std::sync::mpsc::Sender<WorkerControl>,
    join: Option<JoinHandle<()>>,
}

/// Manages microphone capture thread lifecycle, generation-fenced messages, clean hold release,
/// live DSP config/profile hot-reload, deterministic `inject_acoustic`, and Desktop dispatch.
pub struct AcousticManager {
    cfg: Mutex<AcousticConfig>,
    /// Last `(enabled, mode)` known on disk (`config.toml`), synchronized on `--save` so unrelated
    /// `config set` reloads preserve unsaved runtime toggles without ever reactivating a muted mic.
    disk_state: Mutex<(bool, AcousticMode)>,
    snapshot: Mutex<AcousticSnapshot>,
    /// Sound currently holding a dispatched Desktop hold action (guaranteed to release on stop/mode switch/error).
    dispatched_hold: Mutex<Option<String>>,
    generation: AtomicU64,
    worker: Mutex<Option<WorkerHandle>>,
    msg_tx: mpsc::Sender<CaptureWorkerMsg>,
    out_tx: mpsc::Sender<AcousticUpdate>,
}

impl AcousticManager {
    pub fn new(cfg: AcousticConfig) -> (Arc<Self>, mpsc::Receiver<AcousticUpdate>) {
        let (msg_tx, msg_rx) = mpsc::channel(64);
        let (out_tx, update_rx) = mpsc::channel(64);

        let profile_sounds = AcousticProfile::load_default().positive_sound_names();
        let initial = AcousticSnapshot::disabled(cfg.mode, profile_sounds);
        let disk_init = (cfg.enabled, cfg.mode);

        let mgr = Arc::new(Self {
            cfg: Mutex::new(cfg),
            disk_state: Mutex::new(disk_init),
            snapshot: Mutex::new(initial),
            dispatched_hold: Mutex::new(None),
            generation: AtomicU64::new(0),
            worker: Mutex::new(None),
            msg_tx,
            out_tx,
        });

        let runner = mgr.clone();
        tokio::spawn(async move {
            runner.consume_worker_messages(msg_rx).await;
        });

        (mgr, update_rx)
    }

    pub async fn snapshot(&self) -> AcousticSnapshot {
        self.snapshot.lock().await.clone()
    }

    /// Reload from `config.toml`: applies all DSP tuning fields and personal profile live,
    /// while preserving unsaved runtime `enabled`/`mode` toggles unless the on-disk values
    /// themselves changed since the previous load or `--save`.
    pub async fn sync_disk_config(&self, mut next: AcousticConfig) -> AcousticSnapshot {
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

    pub async fn sync_config(&self, next: AcousticConfig) -> AcousticSnapshot {
        let (prev_enabled, prev_mode, prev_device) = {
            let mut guard = self.cfg.lock().await;
            let prev = (guard.enabled, guard.mode, guard.device.clone());
            *guard = next.clone();
            prev
        };

        // If leaving Desktop mode while a Desktop hold action is engaged, release it cleanly.
        if prev_mode == AcousticMode::Desktop && next.mode != AcousticMode::Desktop {
            self.release_dispatched_hold().await;
        }

        let fresh_profile = AcousticProfile::load_default();
        let profile_sounds = fresh_profile.positive_sound_names();
        let worker_alive = self.worker.lock().await.is_some();
        let device_changed = prev_device != next.device;

        if next.enabled && (!prev_enabled || !worker_alive || device_changed) {
            self.start_capture(next.clone(), fresh_profile).await;
        } else if !next.enabled && (prev_enabled || worker_alive) {
            self.stop_capture().await;
        } else if next.enabled {
            // Live hot-update of thresholds, guards, and newly trained profile without restarting stream!
            let sent_ok = {
                let guard = self.worker.lock().await;
                if let Some(ref w) = *guard {
                    w.ctrl_tx.send(WorkerControl::Config(next.clone())).is_ok()
                        && w.ctrl_tx.send(WorkerControl::Profile(fresh_profile.clone())).is_ok()
                } else {
                    false
                }
            };
            if !sent_ok {
                // Worker exited unexpectedly; restart cleanly.
                self.start_capture(next.clone(), fresh_profile).await;
            } else {
                let mut snap = self.snapshot.lock().await;
                snap.mode = next.mode;
                snap.profile_sounds = profile_sounds;
            }
        } else {
            let mut snap = self.snapshot.lock().await;
            *snap = AcousticSnapshot::disabled(next.mode, profile_sounds);
        }
        self.snapshot().await
    }

    /// Runtime toggle/mode switch from IPC (`{"cmd":"acoustic_set","enabled":...,"mode":...,"persisted":...}`).
    /// When `persisted == true`, updates `disk_state` so subsequent unrelated config reloads stay in sync.
    pub async fn set_runtime(
        &self,
        enabled: Option<bool>,
        mode: Option<AcousticMode>,
        persisted: bool,
    ) -> AcousticSnapshot {
        let mut next = self.cfg.lock().await.clone();
        if let Some(en) = enabled {
            next.enabled = en;
            if persisted {
                self.disk_state.lock().await.0 = en;
            }
        }
        if let Some(m) = mode {
            next.mode = m;
            if persisted {
                self.disk_state.lock().await.1 = m;
            }
        }
        self.sync_config(next).await
    }

    /// Deterministic event injection over IPC (`{"cmd":"inject_acoustic","event":...}`).
    /// Simulation-only by default (`execute_actions = false`) and preserves truthful mic privacy state.
    pub async fn inject_event(
        &self,
        ev: InjectAcousticEvent,
        fallback_ts_ms: u64,
    ) -> AcousticUpdate {
        let ts_ms = ev.ts_ms.unwrap_or(fallback_ts_ms);
        let sound = profile::sanitize_sound_name(&ev.sound);
        let kind = ev.kind.trim().to_ascii_lowercase();

        let acoustic_event = match kind.as_str() {
            "hold_start" | "start" => AcousticEvent::HoldStart {
                sound,
                confidence: ev.confidence.clamp(0.0, 1.0),
                latency_ms: ev.latency_ms,
                ts_ms,
            },
            "hold_end" | "end" => AcousticEvent::HoldEnd {
                sound,
                duration_ms: ev.duration_ms,
                ts_ms,
            },
            _ => AcousticEvent::Trigger {
                sound,
                confidence: ev.confidence.clamp(0.0, 1.0),
                latency_ms: ev.latency_ms,
                ts_ms,
            },
        };

        self.apply_acoustic_event(acoustic_event, ev.execute_actions, None, None)
            .await
    }

    /// Stop capture, release any active desktop hold, unblock any capture subprocess, and join
    /// the capture worker thread so the PipeWire stream is genuinely closed before returning.
    pub async fn stop_capture(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.release_dispatched_hold().await;

        let handle = self.worker.lock().await.take();
        if let Some(mut w) = handle {
            w.stop.store(true, Ordering::SeqCst);
            cancel_subprocess_capture(&w.child_pid);
            if let Some(join) = w.join.take() {
                // Bounded join so PipeWire-Pulse finishes its 10 ms read and closes cleanly without ever stalling the daemon.
                let _ = tokio::time::timeout(
                    Duration::from_millis(400),
                    tokio::task::spawn_blocking(move || {
                        let _ = join.join();
                    }),
                )
                .await;
            }
        }

        let mode = self.cfg.lock().await.mode;
        let sounds = AcousticProfile::load_default().positive_sound_names();
        *self.snapshot.lock().await = AcousticSnapshot::disabled(mode, sounds);
    }

    async fn release_dispatched_hold(&self) {
        let held = self.dispatched_hold.lock().await.take();
        let Some(sound) = held else {
            return;
        };
        let cfg = self.cfg.lock().await.clone();
        let end_key = format!("{sound}_end");
        let action_ran = dispatch_desktop_acoustic(&cfg.desktop_bindings, &end_key).await;
        let snap = {
            let mut s = self.snapshot.lock().await;
            s.active_hold = None;
            s.hold_duration_ms = 0;
            s.clone()
        };
        let _ = self
            .out_tx
            .send(AcousticUpdate {
                snapshot: snap,
                triggered_label: Some(end_key),
                action_ran,
                immediate: true,
            })
            .await;
    }

    async fn start_capture(&self, cfg: AcousticConfig, profile: AcousticProfile) {
        self.stop_capture().await;
        let epoch = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let profile_sounds = profile.positive_sound_names();
        let stop = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(AtomicI32::new(0));
        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<WorkerControl>();

        {
            let mut snap = self.snapshot.lock().await;
            snap.enabled = true;
            snap.active = false; // Becomes true only once AudioCapture::open succeeds (`Ready`).
            snap.mode = cfg.mode;
            snap.source = cfg.device.clone();
            snap.listening = false;
            snap.profile_sounds = profile_sounds.clone();
            snap.active_hold = None;
            snap.hold_duration_ms = 0;
            snap.suppressed_reason = None;
            snap.error = None;
        }

        let tx = self.msg_tx.clone();
        let stop_bg = stop.clone();
        let pid_bg = child_pid.clone();

        let spawned = std::thread::Builder::new()
            .name("holos-acoustic".into())
            .spawn(move || {
                let mut cap = match AudioCapture::open_with_cancel_slot(Some(&cfg.device), pid_bg) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.blocking_send(CaptureWorkerMsg::Error { epoch, error: e });
                        return;
                    }
                };
                let _ = tx.blocking_send(CaptureWorkerMsg::Ready {
                    epoch,
                    source: format!("{} ({})", cap.source_label, cap.backend_name),
                });

                let mut engine = AcousticEngine::new(cfg, profile);
                let mut hop = [0.0f32; HOP_SAMPLES];
                let mut last_telemetry = Instant::now() - Duration::from_secs(1);

                while !stop_bg.load(Ordering::Relaxed) {
                    while let Ok(ctrl) = ctrl_rx.try_recv() {
                        match ctrl {
                            WorkerControl::Config(c) => engine.update_config(c),
                            WorkerControl::Profile(p) => engine.update_profile(p),
                        }
                    }

                    if let Err(e) = cap.read_hop(&mut hop) {
                        if !stop_bg.load(Ordering::Relaxed) {
                            let _ = tx.blocking_send(CaptureWorkerMsg::Error { epoch, error: e });
                        }
                        break;
                    }

                    let ts_ms = crate::ipc::now_unix_ms();
                    let step = engine.process_hop(&hop, ts_ms);

                    // Reliable delivery for triggers & hold start/end (never dropped!).
                    for evt in step.events {
                        let _ = tx.blocking_send(CaptureWorkerMsg::Event {
                            epoch,
                            event: evt,
                            level_db: step.level_db,
                            noise_floor_db: step.noise_floor_db,
                        });
                    }

                    // Disposable 10 Hz level / noise-floor telemetry (20 Hz while holding).
                    let cadence = if step.active_hold.is_some() {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_millis(100)
                    };
                    if last_telemetry.elapsed() >= cadence {
                        last_telemetry = Instant::now();
                        let _ = tx.try_send(CaptureWorkerMsg::Telemetry {
                            epoch,
                            level_db: (step.level_db * 10.0).round() / 10.0,
                            noise_floor_db: (step.noise_floor_db * 10.0).round() / 10.0,
                            active_hold: step.active_hold,
                            hold_duration_ms: step.hold_duration_ms,
                            suppressed_reason: step.suppressed_reason,
                        });
                    }
                }
                let _ = tx.blocking_send(CaptureWorkerMsg::Exited { epoch });
            });

        match spawned {
            Ok(join) => {
                *self.worker.lock().await = Some(WorkerHandle {
                    epoch,
                    stop,
                    child_pid,
                    ctrl_tx,
                    join: Some(join),
                });
            }
            Err(e) => {
                let err = format!("Failed to spawn acoustic worker thread: {e}");
                let mut snap = self.snapshot.lock().await;
                snap.enabled = true;
                snap.active = false;
                snap.listening = false;
                snap.error = Some(err);
            }
        }
    }

    async fn consume_worker_messages(&self, mut rx: mpsc::Receiver<CaptureWorkerMsg>) {
        while let Some(msg) = rx.recv().await {
            let current_epoch = self.generation.load(Ordering::SeqCst);
            match msg {
                CaptureWorkerMsg::Ready { epoch, source } => {
                    if epoch != current_epoch || !self.cfg.lock().await.enabled {
                        continue;
                    }
                    let snap = {
                        let mut s = self.snapshot.lock().await;
                        s.active = true;
                        s.listening = true;
                        s.source = source;
                        s.error = None;
                        s.clone()
                    };
                    let _ = self
                        .out_tx
                        .send(AcousticUpdate {
                            snapshot: snap,
                            triggered_label: None,
                            action_ran: None,
                            immediate: true,
                        })
                        .await;
                }
                CaptureWorkerMsg::Telemetry {
                    epoch,
                    level_db,
                    noise_floor_db,
                    active_hold,
                    hold_duration_ms,
                    suppressed_reason,
                } => {
                    if epoch != current_epoch || !self.cfg.lock().await.enabled {
                        continue;
                    }
                    let snap = {
                        let mut s = self.snapshot.lock().await;
                        s.level_db = level_db;
                        s.noise_floor_db = noise_floor_db;
                        s.active_hold = active_hold;
                        s.hold_duration_ms = hold_duration_ms;
                        s.suppressed_reason = suppressed_reason;
                        s.clone()
                    };
                    let _ = self.out_tx.try_send(AcousticUpdate {
                        snapshot: snap,
                        triggered_label: None,
                        action_ran: None,
                        immediate: false,
                    });
                }
                CaptureWorkerMsg::Event {
                    epoch,
                    event,
                    level_db,
                    noise_floor_db,
                } => {
                    if epoch != current_epoch || !self.cfg.lock().await.enabled {
                        continue;
                    }
                    let upd = self
                        .apply_acoustic_event(event, true, Some(level_db), Some(noise_floor_db))
                        .await;
                    let _ = self.out_tx.send(upd).await;
                }
                CaptureWorkerMsg::Error { epoch, error } => {
                    if epoch != current_epoch {
                        continue;
                    }
                    eprintln!("holos: acoustic capture error: {error}");
                    self.release_dispatched_hold().await;
                    // Clear dead worker slot so a subsequent ON cleanly restarts capture.
                    let mut w_guard = self.worker.lock().await;
                    if w_guard.as_ref().is_some_and(|w| w.epoch == epoch) {
                        w_guard.take();
                    }
                    drop(w_guard);

                    let (enabled, mode) = {
                        let g = self.cfg.lock().await;
                        (g.enabled, g.mode)
                    };
                    let sounds = AcousticProfile::load_default().positive_sound_names();
                    let snap = AcousticSnapshot {
                        enabled,
                        active: false,
                        mode,
                        source: "none".into(),
                        listening: false,
                        noise_floor_db: -65.0,
                        level_db: -96.0,
                        profile_sounds: sounds,
                        last_trigger: None,
                        active_hold: None,
                        hold_duration_ms: 0,
                        suppressed_reason: None,
                        error: Some(error),
                    };
                    *self.snapshot.lock().await = snap.clone();
                    let _ = self
                        .out_tx
                        .send(AcousticUpdate {
                            snapshot: snap,
                            triggered_label: None,
                            action_ran: None,
                            immediate: true,
                        })
                        .await;
                }
                CaptureWorkerMsg::Exited { epoch } => {
                    if epoch != current_epoch {
                        continue;
                    }
                    let mut w_guard = self.worker.lock().await;
                    if w_guard.as_ref().is_some_and(|w| w.epoch == epoch) {
                        w_guard.take();
                    }
                }
            }
        }
    }

    async fn apply_acoustic_event(
        &self,
        event: AcousticEvent,
        allow_desktop_dispatch: bool,
        level_db: Option<f32>,
        noise_floor_db: Option<f32>,
    ) -> AcousticUpdate {
        let cfg = self.cfg.lock().await.clone();
        let (label, action_key) = match &event {
            AcousticEvent::Trigger { sound, .. } => (sound.clone(), sound.clone()),
            AcousticEvent::HoldStart { sound, .. } => {
                (format!("{sound}_start"), format!("{sound}_start"))
            }
            AcousticEvent::HoldEnd { sound, .. } => {
                (format!("{sound}_end"), format!("{sound}_end"))
            }
        };

        let action_ran = if allow_desktop_dispatch && cfg.mode == AcousticMode::Desktop {
            match &event {
                AcousticEvent::HoldStart { sound, .. } => {
                    let ran = dispatch_desktop_acoustic(&cfg.desktop_bindings, &action_key).await;
                    if ran.is_some() {
                        *self.dispatched_hold.lock().await = Some(sound.clone());
                    }
                    ran
                }
                AcousticEvent::HoldEnd { sound, .. } => {
                    let mut held = self.dispatched_hold.lock().await;
                    if held.as_deref() == Some(sound.as_str()) {
                        held.take();
                    }
                    drop(held);
                    dispatch_desktop_acoustic(&cfg.desktop_bindings, &action_key).await
                }
                AcousticEvent::Trigger { .. } => {
                    dispatch_desktop_acoustic(&cfg.desktop_bindings, &action_key).await
                }
            }
        } else {
            None
        };

        let snap = {
            let mut s = self.snapshot.lock().await;
            s.mode = cfg.mode;
            if let Some(l) = level_db {
                s.level_db = (l * 10.0).round() / 10.0;
            }
            if let Some(nf) = noise_floor_db {
                s.noise_floor_db = (nf * 10.0).round() / 10.0;
            }
            match event {
                AcousticEvent::Trigger {
                    sound,
                    confidence,
                    latency_ms,
                    ts_ms,
                } => {
                    s.last_trigger = Some(AcousticTrigger {
                        sound,
                        confidence: (confidence * 100.0).round() / 100.0,
                        latency_ms,
                        ts_ms,
                    });
                }
                AcousticEvent::HoldStart {
                    sound,
                    confidence,
                    latency_ms,
                    ts_ms,
                } => {
                    s.active_hold = Some(sound.clone());
                    s.hold_duration_ms = 0;
                    s.last_trigger = Some(AcousticTrigger {
                        sound: format!("{sound}_start"),
                        confidence: (confidence * 100.0).round() / 100.0,
                        latency_ms,
                        ts_ms,
                    });
                }
                AcousticEvent::HoldEnd {
                    sound,
                    duration_ms,
                    ts_ms,
                } => {
                    s.active_hold = None;
                    s.hold_duration_ms = 0;
                    s.last_trigger = Some(AcousticTrigger {
                        sound: format!("{sound}_end"),
                        confidence: 1.0,
                        latency_ms: duration_ms.min(u32::MAX as u64) as u32,
                        ts_ms,
                    });
                }
            }
            s.clone()
        };

        AcousticUpdate {
            snapshot: snap,
            triggered_label: Some(label),
            action_ran,
            immediate: true,
        }
    }
}

/// Dispatch a configured desktop command for an acoustic trigger (Desktop mode only).
pub async fn dispatch_desktop_acoustic(
    bindings: &DesktopAcousticBindings,
    action_key: &str,
) -> Option<String> {
    let cmd: &[String] = match action_key {
        "click" => &bindings.click,
        "double_click" => &bindings.double_click,
        "pop" => &bindings.pop,
        "hiss_start" => &bindings.hiss_start,
        "hiss_end" => &bindings.hiss_end,
        "whistle_start" => &bindings.whistle_start,
        "whistle_end" => &bindings.whistle_end,
        other => bindings.custom.get(other).map(Vec::as_slice).unwrap_or(&[]),
    };
    if cmd.is_empty() {
        return None;
    }
    spawn_detached(cmd).await
}

async fn spawn_detached(cmd: &[String]) -> Option<String> {
    let prog = cmd.first()?;
    let ok = Command::new(prog)
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok();
    if ok {
        Some(cmd.join(" "))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disk_reload_preserves_runtime_toggle_and_mode() {
        let mut init = AcousticConfig::default();
        init.enabled = false;
        init.mode = AcousticMode::Desktop;
        init.vad_snr_db = 12.0;

        let (mgr, _rx) = AcousticManager::new(init.clone());

        // Runtime mode switch without writing to disk
        let snap = mgr
            .set_runtime(None, Some(AcousticMode::Spatial), false)
            .await;
        assert_eq!(snap.mode, AcousticMode::Spatial);
        assert!(!snap.enabled);

        // Unrelated config reload (changing vad_snr_db) must keep runtime mode!
        let mut reloaded = init.clone();
        reloaded.vad_snr_db = 15.0;
        let snap2 = mgr.sync_disk_config(reloaded).await;
        assert_eq!(snap2.mode, AcousticMode::Spatial);
        assert!(!snap2.enabled);
        assert!((mgr.cfg.lock().await.vad_snr_db - 15.0).abs() < 1e-6);

        // Explicit disk mode change IS honored.
        let mut explicit = init.clone();
        explicit.mode = AcousticMode::Passthrough;
        let snap3 = mgr.sync_disk_config(explicit).await;
        assert_eq!(snap3.mode, AcousticMode::Passthrough);
    }

    #[tokio::test]
    async fn persisted_save_then_runtime_off_then_sensitivity_reload_never_reactivates_mic() {
        // Reproduces Astra's P0 scenario:
        // 1. Disk starts OFF.
        // 2. Panel enables with `--save` (`persisted: true` -> disk is now ON).
        // 3. Bar temporarily toggles runtime OFF (`persisted: false` -> runtime OFF, disk still ON).
        // 4. User tweaks `vad_snr_db` -> `reload_config` loads disk `enabled = true`.
        // Expected: mic MUST stay OFF!
        let mut init = AcousticConfig::default();
        init.enabled = false;
        let (mgr, _rx) = AcousticManager::new(init.clone());

        // Simulate persisted=true on disk state without touching live hardware by setting disk_state + mode.
        mgr.disk_state.lock().await.0 = true;
        // Runtime explicitly turns OFF (bar toggle without --save).
        let off = mgr.set_runtime(Some(false), None, false).await;
        assert!(!off.enabled);

        // Unrelated config reload reads `enabled = true` (unchanged from last persisted value) + new `vad_snr_db`.
        let mut reloaded = init.clone();
        reloaded.enabled = true;
        reloaded.vad_snr_db = 14.0;
        let after = mgr.sync_disk_config(reloaded).await;
        assert!(!after.enabled, "unrelated config reload must never reactivate a runtime-muted mic");
    }

    #[tokio::test]
    async fn inject_acoustic_is_simulation_only_and_keeps_privacy_state_truthful() {
        let mut cfg = AcousticConfig::default();
        cfg.enabled = false;
        cfg.mode = AcousticMode::Desktop;
        let (mgr, _rx) = AcousticManager::new(cfg);

        let u1 = mgr
            .inject_event(
                InjectAcousticEvent {
                    sound: "double_click".into(),
                    kind: "trigger".into(),
                    confidence: 0.92,
                    latency_ms: 26,
                    duration_ms: 0,
                    ts_ms: Some(12345),
                    execute_actions: false,
                },
                0,
            )
            .await;
        assert_eq!(u1.triggered_label.as_deref(), Some("double_click"));
        assert!(u1.action_ran.is_none(), "simulation injection must not fire desktop actions");
        assert!(!u1.snapshot.enabled, "injection must not falsify mic enabled flag");
        assert!(!u1.snapshot.listening, "injection must not falsify mic listening flag");
        assert_eq!(u1.snapshot.last_trigger.as_ref().unwrap().sound, "double_click");

        let u2 = mgr
            .inject_event(
                InjectAcousticEvent {
                    sound: "hiss".into(),
                    kind: "hold_start".into(),
                    confidence: 0.88,
                    latency_ms: 80,
                    duration_ms: 0,
                    ts_ms: Some(13000),
                    execute_actions: false,
                },
                0,
            )
            .await;
        assert_eq!(u2.snapshot.active_hold.as_deref(), Some("hiss"));

        let u3 = mgr
            .inject_event(
                InjectAcousticEvent {
                    sound: "hiss".into(),
                    kind: "hold_end".into(),
                    confidence: 1.0,
                    latency_ms: 0,
                    duration_ms: 420,
                    ts_ms: Some(13420),
                    execute_actions: false,
                },
                0,
            )
            .await;
        assert_eq!(u3.snapshot.active_hold, None);
        assert_eq!(u3.triggered_label.as_deref(), Some("hiss_end"));
    }

    #[tokio::test]
    async fn stop_capture_releases_any_dispatched_hold_action() {
        let mut cfg = AcousticConfig::default();
        cfg.mode = AcousticMode::Desktop;
        cfg.desktop_bindings.hiss_start = vec!["true".into()];
        cfg.desktop_bindings.hiss_end = vec!["true".into()];
        let (mgr, mut rx) = AcousticManager::new(cfg);

        // Engage hold with explicit action execution
        let u = mgr
            .inject_event(
                InjectAcousticEvent {
                    sound: "hiss".into(),
                    kind: "hold_start".into(),
                    confidence: 0.9,
                    latency_ms: 80,
                    duration_ms: 0,
                    ts_ms: Some(1000),
                    execute_actions: true,
                },
                0,
            )
            .await;
        assert_eq!(u.action_ran.as_deref(), Some("true"));
        assert_eq!(mgr.dispatched_hold.lock().await.as_deref(), Some("hiss"));

        // Stop capture must automatically dispatch `hiss_end` so hold can never get stuck!
        mgr.stop_capture().await;
        let released = rx.recv().await.expect("expected hold_end release update");
        assert_eq!(released.triggered_label.as_deref(), Some("hiss_end"));
        assert_eq!(released.action_ran.as_deref(), Some("true"));
        assert!(mgr.dispatched_hold.lock().await.is_none());
    }
}
