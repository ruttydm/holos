//! Hysteresis pinch-clutch gesture recognizer + standalone desktop action dispatcher.
//!
//! Designed for zero accidental triggers while typing on a laptop keyboard:
//! - Casual hand motion in frame does nothing.
//! - Pinch-based actions require thumb+index `< 0.45 * palm_width` held for `>= 80 ms`,
//!   with wide release hysteresis (`> 0.75 * palm_width`).
//! - Desktop actions fire ONLY in `HandsMode::Desktop`; `HandsMode::Spatial` suppresses
//!   workspace/media shortcuts so CAD (`parts`) and Holofacts own all gestures cleanly.

use crate::hands::filter::wrap_deg;
use crate::hands::{
    DesktopGestureBindings, GestureKind, GestureState, HandsConfig, HandsMode, TrackedHand,
};
use std::collections::HashMap;
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Default)]
struct HandClutch {
    pinched: bool,
    last_seen_ms: u64,
    missed: u8,
    pinch_candidate_since_ms: Option<u64>,
    pinch_start_pos: [f32; 3],
    pinch_start_ms: u64,
    prev_pos: Option<[f32; 3]>,
    prev_roll_deg: Option<f32>,
    swipe_fired_this_pinch: bool,
    dial_accum_deg: f32,
}

#[derive(Debug, Default)]
struct PalmHoldState {
    since_ms: Option<u64>,
    anchor: [f32; 3],
    fired: bool,
}

#[derive(Debug, Default)]
struct PointDwellState {
    since_ms: Option<u64>,
    anchor: [f32; 2],
    fired: bool,
}

/// Stateful gesture classifier implementing the canonical Holos v2 gesture set.
pub struct GestureEngine {
    cfg: HandsConfig,
    clutches: HashMap<u32, HandClutch>,
    prev_two_hand_dist: Option<([u32; 2], bool, f32)>,
    palm_id: Option<u32>,
    point_id: Option<u32>,
    prev_palm_sweep_pos: Option<[f32; 3]>,
    palm_hold: PalmHoldState,
    point_dwell: PointDwellState,
    last_discrete_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GestureStepResult {
    pub gesture: GestureState,
    /// Discrete one-shot gesture event fired on this frame (if any).
    pub triggered: Option<GestureKind>,
    /// Accumulated discrete wrist-dial steps (+1 / -1) for volume or brightness control.
    pub dial_steps: i32,
}

impl GestureEngine {
    pub fn new(cfg: HandsConfig) -> Self {
        Self {
            cfg,
            clutches: HashMap::new(),
            prev_two_hand_dist: None,
            prev_palm_sweep_pos: None,
            palm_hold: PalmHoldState::default(),
            point_dwell: PointDwellState::default(),
            last_discrete_ms: None,
            palm_id: None,
            point_id: None,
        }
    }

    pub fn update_config(&mut self, cfg: HandsConfig) {
        if self.cfg.mode != cfg.mode {
            self.reset();
        }
        self.cfg = cfg;
    }

    pub fn reset(&mut self) {
        self.clutches.clear();
        self.last_discrete_ms = None;
        self.palm_id = None;
        self.point_id = None;
        self.prev_two_hand_dist = None;
        self.prev_palm_sweep_pos = None;
        self.palm_hold = PalmHoldState::default();
        self.point_dwell = PointDwellState::default();
    }

    /// Classify gestures for the current frame, mutating `hand.pinched` with hysteresis clutch.
    pub fn update(&mut self, hands: &mut [TrackedHand], ts_ms: u64) -> GestureStepResult {
        self.update_scaled(hands, ts_ms, 1.)
    }

    pub fn update_scaled(
        &mut self,
        hands: &mut [TrackedHand],
        ts_ms: u64,
        y_scale: f32,
    ) -> GestureStepResult {
        let dist2d = |a: [f32; 3], b: [f32; 3]| (a[0] - b[0]).hypot((a[1] - b[1]) * y_scale);
        // Keep only engaged clutches over up to two missed detections. No
        // motion, dwell or discrete action is synthesized for missing hands.
        self.clutches.retain(|id, c| {
            if hands.iter().any(|h| h.id == *id) {
                return c.missed == 0 || ts_ms.saturating_sub(c.last_seen_ms) <= 300;
            }
            c.missed += 1;
            c.pinched && c.missed <= 2 && ts_ms.saturating_sub(c.last_seen_ms) <= 300
        });

        if hands.is_empty() {
            self.prev_two_hand_dist = None;
            self.prev_palm_sweep_pos = None;
            self.palm_hold = PalmHoldState::default();
            self.point_dwell = PointDwellState::default();
            // Keep a drag alive across a detector flicker without publishing
            // stale landmarks or repeating the previous delta/action.
            let mut gesture = GestureState::none();
            if self.clutches.len() == 1
                && let Some(pos) = self.clutches.values().next().and_then(|c| c.prev_pos)
            {
                gesture.kind = GestureKind::PinchDrag;
                gesture.active = true;
                gesture.cursor = [pos[0], pos[1]];
            }
            return GestureStepResult {
                gesture,
                triggered: None,
                dial_steps: 0,
            };
        }

        // Update hysteresis pinch clutch for each hand (ignoring hands below keyboard guard in desktop mode).
        let engage = self.cfg.pinch_engage_ratio as f32;
        let release = (self.cfg.pinch_release_ratio as f32).max(engage + 0.01);
        let dwell_ms = self.cfg.pinch_dwell_ms;
        let keyboard_guard_y = if self.cfg.mode == HandsMode::Desktop {
            self.cfg.keyboard_guard_y as f32
        } else {
            1.0
        };

        for hand in hands.iter_mut() {
            let in_zone = hand.palm_center[1] <= keyboard_guard_y;
            let clutch = self.clutches.entry(hand.id).or_default();
            clutch.last_seen_ms = ts_ms;
            if clutch.missed > 0 {
                clutch.missed = 0;
                clutch.prev_pos = None;
                clutch.prev_roll_deg = None;
                clutch.pinch_start_pos = hand.palm_center;
                clutch.dial_accum_deg = 0.;
            }
            if !in_zone {
                clutch.pinched = false;
                clutch.pinch_candidate_since_ms = None;
                clutch.prev_pos = None;
                clutch.prev_roll_deg = None;
                hand.pinched = false;
                continue;
            }

            if clutch.pinched {
                if hand.pinch_ratio > release {
                    clutch.pinched = false;
                    clutch.pinch_candidate_since_ms = None;
                    clutch.prev_pos = None;
                    clutch.prev_roll_deg = None;
                    clutch.swipe_fired_this_pinch = false;
                    clutch.dial_accum_deg = 0.0;
                }
            } else if hand.pinch_ratio < engage {
                let since = *clutch.pinch_candidate_since_ms.get_or_insert(ts_ms);
                if ts_ms.saturating_sub(since) >= dwell_ms {
                    clutch.pinched = true;
                    clutch.pinch_start_pos = hand.palm_center;
                    clutch.pinch_start_ms = ts_ms;
                    clutch.prev_pos = Some(hand.palm_center);
                    clutch.prev_roll_deg = Some(hand.wrist_roll_deg);
                    clutch.swipe_fired_this_pinch = false;
                    clutch.dial_accum_deg = 0.0;
                }
            } else {
                clutch.pinch_candidate_since_ms = None;
            }
            hand.pinched = clutch.pinched;
        }

        // 1. Two-hand gestures (pinch zoom OR two open palms explode)
        if hands.len() == 2 {
            let both_pinched = hands[0].pinched && hands[1].pinched;
            let both_open = hands
                .iter()
                .all(|h| h.open_palm && !h.pinched && h.palm_center[1] <= keyboard_guard_y);
            if both_pinched || both_open {
                let d = dist2d(hands[0].palm_center, hands[1].palm_center);
                let mean_pw = ((hands[0].palm_width + hands[1].palm_width) * 0.5).max(0.02);
                let mut ids = [hands[0].id, hands[1].id];
                ids.sort();
                let dz = match self.prev_two_hand_dist {
                    Some((prev_ids, zoom, prev)) if prev_ids == ids && zoom == both_pinched => {
                        (d - prev) / mean_pw
                    }
                    _ => 0.,
                };
                self.prev_two_hand_dist = Some((ids, both_pinched, d));
                // A zoom must not turn into a swipe or dial when one finger releases.
                for id in ids {
                    if let Some(c) = self.clutches.get_mut(&id) {
                        c.prev_pos = None;
                        c.prev_roll_deg = None;
                        c.swipe_fired_this_pinch = true;
                        c.dial_accum_deg = 0.;
                    }
                }
                self.prev_palm_sweep_pos = None;
                self.palm_hold = PalmHoldState::default();
                self.point_dwell = PointDwellState::default();

                let mid = [
                    (hands[0].palm_center[0] + hands[1].palm_center[0]) * 0.5,
                    (hands[0].palm_center[1] + hands[1].palm_center[1]) * 0.5,
                ];
                return GestureStepResult {
                    gesture: GestureState {
                        kind: if both_pinched {
                            GestureKind::TwoHandZoom
                        } else {
                            GestureKind::TwoHandExplode
                        },
                        active: true,
                        delta: [0.0, 0.0, dz],
                        roll_delta_deg: 0.0,
                        cursor: mid,
                        dwell_progress: 0.0,
                    },
                    triggered: None,
                    dial_steps: 0,
                };
            }
        }
        self.prev_two_hand_dist = None;

        // 2. Single-hand pinched gestures: Swipe, Wrist Dial, or Pinch Drag
        if let Some(hand) = hands.iter().find(|h| h.pinched) {
            self.prev_palm_sweep_pos = None;
            self.palm_hold = PalmHoldState::default();
            self.point_dwell = PointDwellState::default();

            let clutch = self.clutches.entry(hand.id).or_default();
            let pw = hand.palm_width.max(0.02);
            let delta = match clutch.prev_pos {
                Some(prev) => [
                    (hand.palm_center[0] - prev[0]) / pw,
                    (hand.palm_center[1] - prev[1]) * y_scale / pw,
                    (hand.palm_center[2] - prev[2]) / pw,
                ],
                None => [0.0, 0.0, 0.0],
            };
            let roll_delta = match clutch.prev_roll_deg {
                Some(prev) => wrap_deg(hand.wrist_roll_deg - prev),
                None => 0.0,
            };
            clutch.prev_pos = Some(hand.palm_center);
            clutch.prev_roll_deg = Some(hand.wrist_roll_deg);

            // Check discrete directional swipe (within 500 ms of pinch start, with cooldown)
            let cooldown_ok = self
                .last_discrete_ms
                .is_none_or(|t| ts_ms.saturating_sub(t) >= self.cfg.cooldown_ms);
            let elapsed_pinch = ts_ms.saturating_sub(clutch.pinch_start_ms);
            let total_dx = (hand.palm_center[0] - clutch.pinch_start_pos[0]) / pw;
            let total_dy = (hand.palm_center[1] - clutch.pinch_start_pos[1]) * y_scale / pw;
            let speed_along_swipe = if total_dx.abs() >= total_dy.abs() {
                hand.velocity[0] * total_dx.signum()
            } else {
                hand.velocity[1] * total_dy.signum()
            };
            let swipe_thresh = self.cfg.swipe_threshold as f32;

            if !clutch.swipe_fired_this_pinch
                && cooldown_ok
                && elapsed_pinch <= 500
                && (total_dx.abs() >= swipe_thresh || total_dy.abs() >= swipe_thresh)
                && speed_along_swipe >= 1.2
            {
                let kind = if total_dx.abs() >= total_dy.abs() {
                    if total_dx > 0.0 {
                        GestureKind::SwipeRight
                    } else {
                        GestureKind::SwipeLeft
                    }
                } else if total_dy < 0.0 {
                    GestureKind::SwipeUp
                } else {
                    GestureKind::SwipeDown
                };
                clutch.swipe_fired_this_pinch = true;
                self.last_discrete_ms = Some(ts_ms);
                return GestureStepResult {
                    gesture: GestureState {
                        kind,
                        active: true,
                        delta,
                        roll_delta_deg: 0.0,
                        cursor: [hand.palm_center[0], hand.palm_center[1]],
                        dwell_progress: 0.0,
                    },
                    triggered: Some(kind),
                    dial_steps: 0,
                };
            }

            // Check rotary wrist dial (rotation dominates linear translation)
            let linear_step = delta[0].hypot(delta[1]);
            if linear_step < 0.12 {
                clutch.dial_accum_deg += roll_delta;
            } else {
                clutch.dial_accum_deg = 0.;
            }
            if linear_step < 0.12
                && (roll_delta.abs() >= 1.5
                    || clutch.dial_accum_deg.abs() >= self.cfg.dial_step_deg.max(4.) as f32)
            {
                let step_deg = self.cfg.dial_step_deg.max(4.0) as f32;
                let mut dial_steps = 0i32;
                while clutch.dial_accum_deg >= step_deg {
                    clutch.dial_accum_deg -= step_deg;
                    dial_steps += 1;
                }
                while clutch.dial_accum_deg <= -step_deg {
                    clutch.dial_accum_deg += step_deg;
                    dial_steps -= 1;
                }
                return GestureStepResult {
                    gesture: GestureState {
                        kind: GestureKind::WristDial,
                        active: true,
                        delta: [0.0, 0.0, 0.0],
                        roll_delta_deg: roll_delta,
                        cursor: [hand.palm_center[0], hand.palm_center[1]],
                        dwell_progress: 0.0,
                    },
                    triggered: None,
                    dial_steps,
                };
            }

            return GestureStepResult {
                gesture: GestureState {
                    kind: GestureKind::PinchDrag,
                    active: true,
                    delta,
                    roll_delta_deg: roll_delta,
                    cursor: [hand.palm_center[0], hand.palm_center[1]],
                    dwell_progress: 0.0,
                },
                triggered: None,
                dial_steps: 0,
            };
        }

        // 3. Open-palm hold (media pause/play) or palm sweep (section cut / pan)
        if let Some(hand) = hands
            .iter()
            .find(|h| h.open_palm && h.palm_center[1] <= keyboard_guard_y)
        {
            if self.palm_id.replace(hand.id) != Some(hand.id) {
                self.palm_hold = PalmHoldState::default();
                self.prev_palm_sweep_pos = None;
            }
            self.point_dwell = PointDwellState::default();
            let pw = hand.palm_width.max(0.02);
            let speed = hand.velocity[0].hypot(hand.velocity[1]);

            if speed > 0.75 {
                // Moving open palm -> PalmSweep
                let delta = match self.prev_palm_sweep_pos {
                    Some(prev) => [
                        (hand.palm_center[0] - prev[0]) / pw,
                        (hand.palm_center[1] - prev[1]) * y_scale / pw,
                        0.0,
                    ],
                    None => [0.0, 0.0, 0.0],
                };
                self.prev_palm_sweep_pos = Some(hand.palm_center);
                self.palm_hold = PalmHoldState::default();
                return GestureStepResult {
                    gesture: GestureState {
                        kind: GestureKind::PalmSweep,
                        active: true,
                        delta,
                        roll_delta_deg: 0.0,
                        cursor: [hand.palm_center[0], hand.palm_center[1]],
                        dwell_progress: 0.0,
                    },
                    triggered: None,
                    dial_steps: 0,
                };
            }

            // Steady open palm -> OpenPalmHold
            self.prev_palm_sweep_pos = None;
            let hold_ms = self.cfg.palm_hold_ms.max(250);
            let cooldown_ok = self
                .last_discrete_ms
                .is_none_or(|t| ts_ms.saturating_sub(t) >= 1200);
            match self.palm_hold.since_ms {
                None => {
                    self.palm_hold.since_ms = Some(ts_ms);
                    self.palm_hold.anchor = hand.palm_center;
                    self.palm_hold.fired = false;
                }
                Some(since) => {
                    if dist2d(self.palm_hold.anchor, hand.palm_center) > 0.35 * pw {
                        self.palm_hold.since_ms = Some(ts_ms);
                        self.palm_hold.anchor = hand.palm_center;
                        self.palm_hold.fired = false;
                    } else {
                        let elapsed = ts_ms.saturating_sub(since);
                        let progress = (elapsed as f32 / hold_ms as f32).clamp(0.0, 1.0);
                        if !self.palm_hold.fired && cooldown_ok && elapsed >= hold_ms {
                            self.palm_hold.fired = true;
                            self.last_discrete_ms = Some(ts_ms);
                            return GestureStepResult {
                                gesture: GestureState {
                                    kind: GestureKind::OpenPalmHold,
                                    active: true,
                                    delta: [0.0, 0.0, 0.0],
                                    roll_delta_deg: 0.0,
                                    cursor: [hand.palm_center[0], hand.palm_center[1]],
                                    dwell_progress: 1.0,
                                },
                                triggered: Some(GestureKind::OpenPalmHold),
                                dial_steps: 0,
                            };
                        }
                        if progress > 0.15 {
                            return GestureStepResult {
                                gesture: GestureState {
                                    kind: GestureKind::OpenPalmHold,
                                    active: false,
                                    delta: [0.0, 0.0, 0.0],
                                    roll_delta_deg: 0.0,
                                    cursor: [hand.palm_center[0], hand.palm_center[1]],
                                    dwell_progress: progress,
                                },
                                triggered: None,
                                dial_steps: 0,
                            };
                        }
                    }
                }
            }
        } else {
            self.prev_palm_sweep_pos = None;
            self.palm_hold = PalmHoldState::default();
        }

        // 4. Index pointing + radial dwell (hover/pick face in 3D or trigger custom desktop command)
        if let Some(hand) = hands
            .iter()
            .find(|h| h.pointing && h.palm_center[1] <= keyboard_guard_y)
        {
            if self.point_id.replace(hand.id) != Some(hand.id) {
                self.point_dwell = PointDwellState::default();
            }
            let tip = [hand.landmarks[8][0], hand.landmarks[8][1]];
            let dwell_ms = self.cfg.point_dwell_ms.max(250);
            let cooldown_ok = self
                .last_discrete_ms
                .is_none_or(|t| ts_ms.saturating_sub(t) >= 900);
            let (progress, triggered) = match self.point_dwell.since_ms {
                None => {
                    self.point_dwell.since_ms = Some(ts_ms);
                    self.point_dwell.anchor = tip;
                    self.point_dwell.fired = false;
                    (0.0, None)
                }
                Some(since) => {
                    let drift = (tip[0] - self.point_dwell.anchor[0])
                        .hypot((tip[1] - self.point_dwell.anchor[1]) * y_scale);
                    if drift > 0.045 {
                        self.point_dwell.since_ms = Some(ts_ms);
                        self.point_dwell.anchor = tip;
                        self.point_dwell.fired = false;
                        (0.0, None)
                    } else {
                        let elapsed = ts_ms.saturating_sub(since);
                        let p = (elapsed as f32 / dwell_ms as f32).clamp(0.0, 1.0);
                        if !self.point_dwell.fired && cooldown_ok && elapsed >= dwell_ms {
                            self.point_dwell.fired = true;
                            self.last_discrete_ms = Some(ts_ms);
                            (1.0, Some(GestureKind::PointDwell))
                        } else {
                            (p, None)
                        }
                    }
                }
            };
            return GestureStepResult {
                gesture: GestureState {
                    kind: GestureKind::PointDwell,
                    active: triggered.is_some(),
                    delta: [0.0, 0.0, 0.0],
                    roll_delta_deg: 0.0,
                    cursor: tip,
                    dwell_progress: progress,
                },
                triggered,
                dial_steps: 0,
            };
        } else {
            self.point_dwell = PointDwellState::default();
        }

        GestureStepResult {
            gesture: GestureState::none(),
            triggered: None,
            dial_steps: 0,
        }
    }
}

/// Dispatch desktop Hyprland/Omarchy actions when `HandsMode::Desktop` is active.
pub fn dispatch_desktop_gesture(
    bindings: &DesktopGestureBindings,
    kind: GestureKind,
) -> Option<String> {
    let cmd = match kind {
        GestureKind::SwipeLeft => &bindings.swipe_left,
        GestureKind::SwipeRight => &bindings.swipe_right,
        GestureKind::SwipeUp => &bindings.swipe_up,
        GestureKind::SwipeDown => &bindings.swipe_down,
        GestureKind::OpenPalmHold => &bindings.open_palm_hold,
        GestureKind::PointDwell => &bindings.point_dwell,
        _ => return None,
    };
    if cmd.is_empty() {
        return None;
    }
    spawn_detached(cmd)
}

/// Dispatch wrist-dial rotation steps on desktop (volume or glasses brightness).
pub fn dispatch_wrist_dial(
    bindings: &DesktopGestureBindings,
    steps: i32,
    glasses_connected: bool,
) -> Option<String> {
    if steps == 0 {
        return None;
    }
    let target = bindings.wrist_dial.trim().to_ascii_lowercase();
    match target.as_str() {
        "none" | "off" | "" => None,
        "brightness" | "auto" if glasses_connected => {
            let dir = steps.clamp(-5, 5).to_string();
            let cmd = vec![
                "holos".into(),
                "glasses".into(),
                "step".into(),
                "brightness".into(),
                dir,
                "--osd".into(),
            ];
            spawn_detached(&cmd)
        }
        "volume" | "auto" => {
            // Default: smooth PipeWire volume step via wpctl (works with or without glasses).
            let delta = steps.unsigned_abs().min(5) * 3;
            let sign = if steps > 0 { "+" } else { "-" };
            let arg = format!("{delta}%{sign}");
            let cmd = vec![
                "wpctl".into(),
                "set-volume".into(),
                "-l".into(),
                "1.0".into(),
                "@DEFAULT_AUDIO_SINK@".into(),
                arg,
            ];
            spawn_detached(&cmd)
        }
        _ => None,
    }
}

// A process launch itself can block (e.g. cold PATH lookup). Limit the
// number of outstanding children and never wait for one in the frame task.
// The returned description identifies the queued command, not its exit status.
fn spawn_detached(cmd: &[String]) -> Option<String> {
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let permit = LIMIT.try_acquire().ok()?;
    let description = cmd.join(" ");
    let attempts = build_command_attempts(cmd);
    tokio::spawn(async move {
        let _permit = permit;
        for args in attempts {
            if args.is_empty() {
                continue;
            }
            let status = tokio::task::spawn_blocking(move || {
                Command::new(&args[0])
                    .args(&args[1..])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            })
            .await;
            match status {
                Ok(Ok(mut child)) => {
                    if let Ok(exit) = child.wait().await {
                        if exit.success() {
                            return;
                        }
                    }
                }
                Ok(Err(err)) => eprintln!("holos: gesture command failed to start: {err}"),
                Err(err) => eprintln!("holos: gesture task failed: {err}"),
            }
        }
    });
    Some(description)
}

/// On Omarchy 4.6+, Hyprland's Lua dispatcher expects `hl.dsp.focus({ workspace = "..." })`
/// and `hl.dsp.workspace.toggle_special(...)`. Try the Lua form first and fall back to the
/// original classic `hyprctl dispatch` form (and vice versa) so both Hyprland eras work.
fn build_command_attempts(cmd: &[String]) -> Vec<Vec<String>> {
    if cmd.len() >= 3 && cmd[0] == "hyprctl" && cmd[1] == "dispatch" {
        if cmd[2] == "workspace" && cmd.len() >= 4 {
            let target = cmd[3].replace('\\', "\\\\").replace('"', "\\\"");
            return vec![
                vec![
                    "hyprctl".into(),
                    "dispatch".into(),
                    format!("hl.dsp.focus({{ workspace = \"{target}\" }})"),
                ],
                cmd.to_owned(),
            ];
        }
        if cmd[2] == "togglespecialworkspace" {
            let arg = cmd.get(3).map(String::as_str).unwrap_or("");
            let lua = if arg.is_empty() {
                "hl.dsp.workspace.toggle_special()".to_string()
            } else {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("hl.dsp.workspace.toggle_special(\"{escaped}\")")
            };
            return vec![
                vec!["hyprctl".into(), "dispatch".into(), lua],
                cmd.to_owned(),
            ];
        }
    }
    vec![cmd.to_owned()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hands::Handedness;

    fn make_hand(id: u32, cx: f32, cy: f32, pinch_ratio: f32, roll_deg: f32) -> TrackedHand {
        let mut lm = [[cx, cy, 0.0]; 21];
        lm[8] = [cx, cy - 0.1, 0.0];
        TrackedHand {
            id,
            handedness: Handedness::Right,
            confidence: 0.95,
            landmarks: lm,
            palm_center: [cx, cy, 0.0],
            palm_width: 0.15,
            palm_normal: [0.0, 0.0, 1.0],
            wrist_roll_deg: roll_deg,
            pinch_ratio,
            pinched: false,
            open_palm: false,
            pointing: false,
            velocity: [0.0, 0.0, 0.0],
        }
    }

    #[test]
    fn pinch_clutch_requires_dwell_and_hysteresis() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut h = vec![make_hand(1, 0.5, 0.5, 0.30, 0.0)];

        // Frame 0: pinch candidate starts, not yet engaged
        let r0 = eng.update(&mut h, 1000);
        assert!(!h[0].pinched);
        assert_eq!(r0.gesture.kind, GestureKind::None);

        // Frame at +100 ms: engages clutch
        let r1 = eng.update(&mut h, 1100);
        assert!(h[0].pinched);
        assert_eq!(r1.gesture.kind, GestureKind::PinchDrag);

        // Mid-hysteresis ratio (0.60 < 0.75 release): stays pinched!
        h[0].pinch_ratio = 0.60;
        let _ = eng.update(&mut h, 1150);
        assert!(h[0].pinched);

        // Past release (0.80 > 0.75): releases cleanly
        h[0].pinch_ratio = 0.80;
        let _ = eng.update(&mut h, 1200);
        assert!(!h[0].pinched);
    }

    #[test]
    fn detects_pinch_swipe_right_and_respects_cooldown() {
        let mut cfg = HandsConfig::default();
        cfg.mode = HandsMode::Desktop;
        let mut eng = GestureEngine::new(cfg);

        let mut h = vec![make_hand(1, 0.4, 0.5, 0.25, 0.0)];
        eng.update(&mut h, 1000);
        eng.update(&mut h, 1100); // engaged at x = 0.4

        // Flick right by 1.5 palm widths (0.225) at high velocity
        h[0].palm_center[0] = 0.64;
        h[0].velocity = [3.2, 0.0, 0.0];
        let r = eng.update(&mut h, 1220);
        assert_eq!(r.triggered, Some(GestureKind::SwipeRight));

        // Continuing same pinch does not double-fire
        h[0].palm_center[0] = 0.78;
        let r2 = eng.update(&mut h, 1300);
        assert_eq!(r2.triggered, None);
    }

    #[test]
    fn detects_two_hand_pinch_zoom() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut hands = vec![
            make_hand(1, 0.35, 0.5, 0.25, 0.0),
            make_hand(2, 0.65, 0.5, 0.25, 0.0),
        ];
        eng.update(&mut hands, 1000);
        let r1 = eng.update(&mut hands, 1100);
        assert_eq!(r1.gesture.kind, GestureKind::TwoHandZoom);

        // Pull hands apart -> positive zoom delta
        hands[0].palm_center[0] = 0.25;
        hands[1].palm_center[0] = 0.75;
        let r2 = eng.update(&mut hands, 1150);
        assert_eq!(r2.gesture.kind, GestureKind::TwoHandZoom);
        assert!(r2.gesture.delta[2] > 0.5);
    }

    #[test]
    fn keyboard_guard_blocks_desktop_triggers_near_bottom_edge() {
        let mut cfg = HandsConfig::default();
        cfg.mode = HandsMode::Desktop;
        cfg.keyboard_guard_y = 0.85;
        let mut eng = GestureEngine::new(cfg);

        // Hand resting low over the keyboard (y = 0.92)
        let mut h = vec![make_hand(1, 0.5, 0.92, 0.20, 0.0)];
        eng.update(&mut h, 1000);
        eng.update(&mut h, 1200);
        assert!(!h[0].pinched);
    }

    #[test]
    fn short_drop_keeps_clutch_without_inventing_motion() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut h = [make_hand(1, 0.3, 0.4, 0.2, 0.)];
        eng.update(&mut h, 0);
        eng.update(&mut h, 100);
        for t in [140, 180] {
            let missed = eng.update(&mut [], t);
            assert_eq!(missed.gesture.kind, GestureKind::PinchDrag);
            assert_eq!(missed.gesture.delta, [0.; 3]);
        }
        h[0].pinch_ratio = 0.6;
        h[0].palm_center[0] = 0.6;
        h[0].velocity[0] = 3.;
        let r = eng.update(&mut h, 220);
        assert!(h[0].pinched);
        assert_eq!((r.triggered, r.gesture.delta), (None, [0.; 3]));
        for t in [260, 300, 340] {
            eng.update(&mut [], t);
        }
        eng.update(&mut h, 380);
        assert!(!h[0].pinched);
    }

    #[test]
    fn wrap_slow_twist_and_mode_reset() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut h = [make_hand(1, 0.3, 0.4, 0.2, 179.)];
        eng.update(&mut h, 0);
        eng.update(&mut h, 100);
        h[0].wrist_roll_deg = -179.;
        let r = eng.update(&mut h, 140);
        assert_eq!((r.dial_steps, r.gesture.roll_delta_deg), (0, 2.));
        for n in 1..=10 {
            h[0].wrist_roll_deg += 1.;
            assert_eq!(
                eng.update(&mut h, 140 + n * 40).dial_steps,
                i32::from(n == 10)
            );
        }
        eng.update_config(HandsConfig {
            mode: HandsMode::Spatial,
            ..Default::default()
        });
        eng.update(&mut h, 600);
        assert!(!h[0].pinched);
    }

    #[test]
    fn guard_pair_transitions_and_swipe_direction() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut h = [
            make_hand(1, 0.3, 0.4, 1., 0.),
            make_hand(2, 0.7, 0.9, 1., 0.),
        ];
        for hand in &mut h {
            hand.open_palm = true;
        }
        assert_ne!(
            eng.update(&mut h, 0).gesture.kind,
            GestureKind::TwoHandExplode
        );
        h[1].palm_center[1] = 0.4;
        eng.update(&mut h, 40);
        for hand in &mut h {
            hand.pinch_ratio = 0.2;
        }
        eng.update(&mut h, 80);
        h[0].palm_center[0] = 0.1;
        assert_eq!(eng.update(&mut h, 180).gesture.delta, [0.; 3]);
        h[0].velocity[0] = 3.;
        h[0].palm_center[0] = 0.5;
        let one = eng.update(&mut h[..1], 220);
        assert_eq!((one.triggered, one.gesture.delta), (None, [0.; 3]));
        eng.reset();
        eng.update(&mut h[..1], 0);
        eng.update(&mut h[..1], 100);
        h[0].palm_center[0] = 0.7;
        h[0].velocity = [0., 3., 0.];
        assert_eq!(eng.update(&mut h[..1], 150).triggered, None);
        h[0].velocity = [3., 0., 0.];
        assert_eq!(
            eng.update(&mut h[..1], 180).triggered,
            Some(GestureKind::SwipeRight)
        );
    }

    #[test]
    fn dwell_belongs_to_one_hand() {
        let mut eng = GestureEngine::new(HandsConfig::default());
        let mut h = [make_hand(1, 0.3, 0.4, 1., 0.)];
        h[0].pointing = true;
        eng.update(&mut h, 0);
        h[0].id = 2;
        assert_eq!(eng.update(&mut h, 510).gesture.dwell_progress, 0.);
        assert_eq!(
            eng.update(&mut h, 1010).triggered,
            Some(GestureKind::PointDwell)
        );
    }

    #[tokio::test]
    async fn launching_a_slow_binding_returns_before_it_exits() {
        let bindings = DesktopGestureBindings {
            swipe_right: vec!["sleep".into(), "0.25".into()],
            ..Default::default()
        };
        let start = std::time::Instant::now();
        assert_eq!(
            dispatch_desktop_gesture(&bindings, GestureKind::SwipeRight).as_deref(),
            Some("sleep 0.25")
        );
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    #[test]
    fn explicit_brightness_never_falls_back_to_volume() {
        let bindings = DesktopGestureBindings {
            wrist_dial: "brightness".into(),
            ..Default::default()
        };
        assert_eq!(dispatch_wrist_dial(&bindings, 1, false), None);
    }
}
