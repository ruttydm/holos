//! Real-time acoustic trigger engine: VAD gate, sub-40 ms transient & sustained hold
//! classification, double-click composer, personal profile matching, and false-positive
//! guardrails (keyboard typing guard, speech/cough rejection, refractory cooldown).

use crate::acoustic::AcousticConfig;
use crate::acoustic::dsp::{
    FeatureExtractor, FrameFeatures, NoiseFloor, frame_rms_peak, rms_to_db,
};
use crate::acoustic::profile::{
    AcousticProfile, SIGNATURE_DIM, SoundSignature, cosine_similarity,
};
use std::collections::VecDeque;

const HOP_MS: u32 = 10;
const MAX_TRANSIENT_MS: u32 = 95;
const MIN_DOUBLE_CLICK_GAP_MS: u64 = 45;
const TYPING_WINDOW_MS: u64 = 650;
const TYPING_SUPPRESS_MS: u64 = 650;
const SPEECH_SUPPRESS_MS: u32 = 350;

/// Discrete or continuous trigger event emitted by `AcousticEngine::process_hop`.
#[derive(Debug, Clone, PartialEq)]
pub enum AcousticEvent {
    /// One-shot discrete sound trigger (e.g. `click`, `double_click`, `pop`, or custom trained sound).
    Trigger {
        sound: String,
        confidence: f32,
        latency_ms: u32,
        ts_ms: u64,
    },
    /// Sustained clutch sound engaged (e.g. `hiss`, `whistle`, or custom trained hold).
    HoldStart {
        sound: String,
        confidence: f32,
        latency_ms: u32,
        ts_ms: u64,
    },
    /// Sustained clutch sound released after `duration_ms`.
    HoldEnd {
        sound: String,
        duration_ms: u64,
        ts_ms: u64,
    },
}

/// Output of processing one 10 ms (`160`-sample) audio hop.
#[derive(Debug, Clone)]
pub struct FrameStep {
    pub level_db: f32,
    pub noise_floor_db: f32,
    pub snr_db: f32,
    pub gate_open: bool,
    pub active_hold: Option<String>,
    pub hold_duration_ms: u64,
    pub suppressed_reason: Option<String>,
    pub centroid_hz: f32,
    pub zcr: f32,
    pub events: Vec<AcousticEvent>,
    /// Populated when a discrete burst finishes (useful for `holos acoustic train`).
    pub captured_signature: Option<SoundSignature>,
}

struct ActiveBurst {
    onset_ts_ms: u64,
    frames: Vec<FrameFeatures>,
    peak_rms: f32,
    peak_snr_db: f32,
    quiet_tail_frames: u32,
    tainted_speech: bool,
    promoted_to_hold: bool,
}

struct ActiveHold {
    sound: String,
    started_ts_ms: u64,
    miss_frames: u32,
}

struct PendingSingleClick {
    ts_ms: u64,
    confidence: f32,
    latency_ms: u32,
}

/// Absorbs monotonically decaying room reverb after a sharp transient exits early via `sharp_decay`,
/// while immediately re-arming if a genuine new attack (> 2.1x tail RMS) arrives for a fast double click.
struct TailDrain {
    prev_rms: f32,
    frames_left: u32,
}

pub struct AcousticEngine {
    cfg: AcousticConfig,
    profile: AcousticProfile,
    extractor: FeatureExtractor,
    noise_floor: NoiseFloor,
    burst: Option<ActiveBurst>,
    tail_drain: Option<TailDrain>,
    hold: Option<ActiveHold>,
    hold_candidate: Option<(String, u32, f32, u64)>, // (sound, consecutive_frames, conf_sum, start_ts)
    last_trigger_ms: u64,
    last_click: Option<(u64, [f32; SIGNATURE_DIM])>,
    pending_single_click: Option<PendingSingleClick>,
    recent_impulses: VecDeque<u64>,
    typing_suppress_until_ms: u64,
    speech_suppress_until_ms: u64,
    prolonged_unclassed_frames: u32,
    /// When `true`, skips guard suppression and exposes raw captured signatures for training.
    training_mode: bool,
    /// When calibrating a sustained hold (`hiss`/`whistle`), skip sharp-decay early exit.
    training_sustained: bool,
}

impl AcousticEngine {
    pub fn new(cfg: AcousticConfig, profile: AcousticProfile) -> Self {
        Self {
            cfg,
            profile,
            extractor: FeatureExtractor::new(),
            noise_floor: NoiseFloor::new(),
            burst: None,
            tail_drain: None,
            hold: None,
            hold_candidate: None,
            last_trigger_ms: 0,
            last_click: None,
            pending_single_click: None,
            recent_impulses: VecDeque::with_capacity(16),
            typing_suppress_until_ms: 0,
            speech_suppress_until_ms: 0,
            prolonged_unclassed_frames: 0,
            training_mode: false,
            training_sustained: false,
        }
    }

    pub fn set_training_mode(&mut self, training: bool) {
        self.set_training_mode_kind(training, false);
    }

    pub fn set_training_mode_kind(&mut self, training: bool, sustained: bool) {
        self.training_mode = training;
        self.training_sustained = training && sustained;
        self.burst = None;
        self.tail_drain = None;
        self.hold = None;
        self.hold_candidate = None;
    }

    pub fn update_config(&mut self, cfg: AcousticConfig) {
        self.cfg = cfg;
    }

    pub fn update_profile(&mut self, profile: AcousticProfile) {
        self.profile = profile;
    }

    pub fn profile(&self) -> &AcousticProfile {
        &self.profile
    }

    pub fn noise_floor_db(&self) -> f32 {
        self.noise_floor.floor_db()
    }

    pub fn reset(&mut self) {
        self.extractor.reset();
        self.noise_floor.reset();
        self.burst = None;
        self.tail_drain = None;
        self.hold = None;
        self.hold_candidate = None;
        self.last_trigger_ms = 0;
        self.last_click = None;
        self.pending_single_click = None;
        self.recent_impulses.clear();
        self.typing_suppress_until_ms = 0;
        self.speech_suppress_until_ms = 0;
        self.prolonged_unclassed_frames = 0;
    }

    /// Process one 10 ms hop (`160` mono `f32` samples at 16 kHz) at wall/synthetic time `ts_ms`.
    pub fn process_hop(&mut self, hop: &[f32], ts_ms: u64) -> FrameStep {
        let mut events = Vec::new();
        let mut captured_signature = None;

        // Flush deferred single click if double-click window expired.
        if let Some(ref pending) = self.pending_single_click {
            if ts_ms.saturating_sub(pending.ts_ms) > self.cfg.double_click_window_ms {
                let p = self.pending_single_click.take().unwrap();
                self.last_trigger_ms = ts_ms;
                events.push(AcousticEvent::Trigger {
                    sound: "click".into(),
                    confidence: p.confidence,
                    latency_ms: p.latency_ms,
                    ts_ms,
                });
            }
        }

        // Always keep sliding 256-sample buffer fresh (cheap copy).
        self.extractor.push_samples(hop);
        let (hop_rms, hop_peak) = frame_rms_peak(hop);
        let level_db = rms_to_db(hop_rms);

        let in_event = self.burst.is_some() || self.hold.is_some();
        // Recover cleanly when room noise jumps permanently (e.g. laptop fan spins up):
        // after 800 ms of continuous unclassified noise, unfreeze upward noise-floor adaptation
        // so the VAD gate closes again and subsequent deliberate clicks stay detectable!
        let freeze_floor = in_event && self.prolonged_unclassed_frames < 80;
        let floor_db = self.noise_floor.update(level_db, freeze_floor);
        let snr_db = level_db - floor_db;

        let open_thresh = self.cfg.vad_snr_db as f32;
        let keep_thresh = (open_thresh * 0.50).max(5.0);
        let min_db = self.cfg.min_db as f32;

        let gate_open = if in_event {
            snr_db >= keep_thresh && level_db >= (min_db - 6.0)
        } else {
            snr_db >= open_thresh && level_db >= min_db
        };

        // Fast-path idle skip: when quiet and no event is active, skip FFT/MFCC completely!
        if !gate_open && !in_event {
            self.tail_drain = None;
            self.hold_candidate = None;
            self.prolonged_unclassed_frames = 0;
            return FrameStep {
                level_db,
                noise_floor_db: floor_db,
                snr_db,
                gate_open: false,
                active_hold: None,
                hold_duration_ms: 0,
                suppressed_reason: self.active_suppression_reason(ts_ms),
                centroid_hz: 0.0,
                zcr: 0.0,
                events,
                captured_signature: None,
            };
        }

        // Active frame or active event tail: run full 256-pt FFT + Mel + MFCC extraction.
        let feat = self.extractor.extract(hop_rms, hop_peak);
        let centroid_hz = feat.centroid_hz;
        let zcr = feat.zcr;

        // 1. Update sustained hold state machine (`hiss`, `whistle`, or trained sustained sound).
        if !self.training_mode {
            self.update_holds(&feat, gate_open, snr_db, ts_ms, &mut events);
        }

        // 2. Drain monotonically decaying reverb tail after a sharp transient exit, re-arming
        // immediately on any fresh positive attack (e.g. a fast 2nd click in a double-click!).
        if let Some(ref mut td) = self.tail_drain {
            if !gate_open || td.frames_left == 0 {
                self.tail_drain = None;
            } else if hop_rms > td.prev_rms * 2.1 && snr_db >= open_thresh {
                self.tail_drain = None;
            } else {
                td.prev_rms = td.prev_rms.min(hop_rms);
                td.frames_left -= 1;
                let (active_hold, hold_duration_ms) = match &self.hold {
                    Some(h) => (Some(h.sound.clone()), ts_ms.saturating_sub(h.started_ts_ms)),
                    None => (None, 0),
                };
                return FrameStep {
                    level_db,
                    noise_floor_db: floor_db,
                    snr_db,
                    gate_open,
                    active_hold,
                    hold_duration_ms,
                    suppressed_reason: self.active_suppression_reason(ts_ms),
                    centroid_hz,
                    zcr,
                    events,
                    captured_signature: None,
                };
            }
        }

        // 3. Update transient burst collector when not inside an already-engaged sustained hold.
        if self.hold.is_some() {
            self.burst = None;
            self.prolonged_unclassed_frames = 0;
        } else if gate_open {
            match self.burst.as_mut() {
                None => {
                    self.prolonged_unclassed_frames = 0;
                    self.burst = Some(ActiveBurst {
                        onset_ts_ms: ts_ms,
                        frames: vec![feat],
                        peak_rms: hop_rms,
                        peak_snr_db: snr_db,
                        quiet_tail_frames: 0,
                        tainted_speech: false,
                        promoted_to_hold: false,
                    });
                }
                Some(b) => {
                    if hop_rms > b.peak_rms {
                        b.peak_rms = hop_rms;
                    }
                    if snr_db > b.peak_snr_db {
                        b.peak_snr_db = snr_db;
                    }
                    b.quiet_tail_frames = 0;
                    b.frames.push(feat);

                    let dur_ms = (b.frames.len() as u32) * HOP_MS;
                    // Fast decay early-exit: shared identically between live recognition AND
                    // transient training so calibrated templates match live segmentation 1:1!
                    // (Disabled only when calibrating sustained holds like hiss/whistle.)
                    let sharp_decay = !self.training_sustained
                        && b.frames.len() >= 2
                        && dur_ms <= 60
                        && hop_rms < b.peak_rms * 0.25;

                    if sharp_decay {
                        let finished = self.burst.take().unwrap();
                        self.tail_drain = Some(TailDrain {
                            prev_rms: hop_rms,
                            frames_left: 8,
                        });
                        captured_signature = self.finalize_transient(finished, ts_ms, &mut events);
                    } else if dur_ms > MAX_TRANSIENT_MS && !self.training_mode {
                        // Longer than any discrete click/pop -> speech, cough, or sustained ambient noise.
                        b.tainted_speech = true;
                        self.prolonged_unclassed_frames =
                            self.prolonged_unclassed_frames.saturating_add(1);
                        // Keep vector bounded so long speech never grows unbounded.
                        if b.frames.len() > 32 {
                            b.frames.drain(0..16);
                        }
                    } else if self.training_mode && dur_ms >= 260 {
                        let finished = self.burst.take().unwrap();
                        captured_signature = self.finalize_transient(finished, ts_ms, &mut events);
                    }
                }
            }
        } else if let Some(b) = self.burst.as_mut() {
            b.quiet_tail_frames += 1;
            let tail_needed = if self.training_sustained { 2 } else { 1 };
            if b.quiet_tail_frames >= tail_needed {
                let finished = self.burst.take().unwrap();
                self.prolonged_unclassed_frames = 0;
                captured_signature = self.finalize_transient(finished, ts_ms, &mut events);
            }
        }

        let (active_hold, hold_duration_ms) = match &self.hold {
            Some(h) => (Some(h.sound.clone()), ts_ms.saturating_sub(h.started_ts_ms)),
            None => (None, 0),
        };

        FrameStep {
            level_db,
            noise_floor_db: floor_db,
            snr_db,
            gate_open,
            active_hold,
            hold_duration_ms,
            suppressed_reason: self.active_suppression_reason(ts_ms),
            centroid_hz,
            zcr,
            events,
            captured_signature,
        }
    }

    fn active_suppression_reason(&self, ts_ms: u64) -> Option<String> {
        if ts_ms < self.typing_suppress_until_ms {
            Some("typing_guard".into())
        } else if ts_ms < self.speech_suppress_until_ms {
            Some("speech_guard".into())
        } else {
            None
        }
    }

    fn update_holds(
        &mut self,
        feat: &FrameFeatures,
        gate_open: bool,
        snr_db: f32,
        ts_ms: u64,
        events: &mut Vec<AcousticEvent>,
    ) {
        let onset_frames = ((self.cfg.hold_onset_ms as u32 + HOP_MS - 1) / HOP_MS).max(4);
        let release_frames = ((self.cfg.hold_release_ms as u32 + HOP_MS - 1) / HOP_MS).max(2);

        let frame_match = if gate_open {
            self.classify_sustained_frame(feat, snr_db)
        } else {
            None
        };

        if let Some(ref mut active) = self.hold {
            let matches_active = frame_match
                .as_ref()
                .is_some_and(|(s, _)| s == &active.sound);
            if matches_active {
                active.miss_frames = 0;
            } else {
                active.miss_frames += 1;
                if active.miss_frames >= release_frames {
                    let ended = self.hold.take().unwrap();
                    let dur = ts_ms.saturating_sub(ended.started_ts_ms);
                    self.last_trigger_ms = ts_ms;
                    events.push(AcousticEvent::HoldEnd {
                        sound: ended.sound,
                        duration_ms: dur,
                        ts_ms,
                    });
                }
            }
            return;
        }

        // Not currently holding: accumulate consecutive matching frames (suppressed during speech/typing guards).
        if ts_ms < self.speech_suppress_until_ms || ts_ms < self.typing_suppress_until_ms {
            self.hold_candidate = None;
            return;
        }
        match frame_match {
            Some((sound, conf)) => {
                // Whistle requires slightly more stability (~100 ms) so short speech vowels never trigger it.
                let needed = if sound == "whistle" {
                    onset_frames.max(10)
                } else {
                    onset_frames
                };
                match self.hold_candidate.as_mut() {
                    Some((cand, count, conf_sum, start_ts)) if cand == &sound => {
                        *count += 1;
                        *conf_sum += conf;
                        if *count >= needed {
                            let avg_conf = (*conf_sum / *count as f32).clamp(0.0, 0.99);
                            let latency_ms = ts_ms.saturating_sub(*start_ts) as u32;
                            if avg_conf >= self.cfg.confidence_threshold as f32 {
                                let name = cand.clone();
                                self.hold = Some(ActiveHold {
                                    sound: name.clone(),
                                    started_ts_ms: ts_ms,
                                    miss_frames: 0,
                                });
                                if let Some(ref mut b) = self.burst {
                                    b.promoted_to_hold = true;
                                }
                                self.hold_candidate = None;
                                events.push(AcousticEvent::HoldStart {
                                    sound: name,
                                    confidence: avg_conf,
                                    latency_ms,
                                    ts_ms,
                                });
                            }
                        }
                    }
                    _ => {
                        self.hold_candidate = Some((sound, 1, conf, ts_ms));
                    }
                }
            }
            None => {
                self.hold_candidate = None;
            }
        }
    }

    fn finalize_transient(
        &mut self,
        burst: ActiveBurst,
        ts_ms: u64,
        events: &mut Vec<AcousticEvent>,
    ) -> Option<SoundSignature> {
        if burst.frames.is_empty() {
            return None;
        }
        let sig = SoundSignature::from_frames(&burst.frames, HOP_MS, burst.peak_snr_db);

        if self.training_mode {
            return Some(sig);
        }

        if burst.promoted_to_hold {
            return Some(sig);
        }

        // Long unclassed burst -> speech/cough guard suppresses trailing plosives briefly.
        if burst.tainted_speech || sig.duration_ms > MAX_TRANSIENT_MS {
            if self.cfg.speech_guard {
                self.speech_suppress_until_ms = ts_ms + SPEECH_SUPPRESS_MS as u64;
            }
            return Some(sig);
        }

        // Detect laptop-chassis keyboard thud (strong sub-500 Hz thock).
        // Note: Asahi MacBook mic EQ keeps spectral flatness very low (0.01..0.15) even on
        // keystrokes, so we rely on sub-500 Hz chassis energy rather than flatness.
        if self.cfg.typing_guard {
            let low_ratio = sig.vector[12];
            let chassis_thud = low_ratio >= 0.34 && sig.centroid_hz < 1_650.0;
            if chassis_thud {
                self.typing_suppress_until_ms = ts_ms + 500;
                return Some(sig);
            }
        }

        // Respect active guard suppressions.
        if ts_ms < self.typing_suppress_until_ms || ts_ms < self.speech_suppress_until_ms {
            return Some(sig);
        }

        // Classify transient: personal trained profile first, then built-in physics fallback.
        let classification = self.classify_transient(&sig, ts_ms);

        // Record non-calibrated / unclassified impulses for keyboard-typing cadence detection so
        // rapid typing trips `typing_guard`, while rapid intentional calibrated double-clicks
        // (e.g. switching 2-3 workspaces quickly) never lock themselves out!
        let calibrated_positive = classification
            .as_ref()
            .is_some_and(|(s, _)| self.profile.has_class(s));
        if self.cfg.typing_guard && !calibrated_positive {
            while let Some(&front) = self.recent_impulses.front() {
                if ts_ms.saturating_sub(front) > TYPING_WINDOW_MS {
                    self.recent_impulses.pop_front();
                } else {
                    break;
                }
            }
            self.recent_impulses.push_back(burst.onset_ts_ms);
            // Rapid typing train: >= 3 uncalibrated impulses inside 650 ms (real double-click is 2!).
            if self.recent_impulses.len() >= 3 {
                self.typing_suppress_until_ms = ts_ms + TYPING_SUPPRESS_MS;
                self.pending_single_click = None;
                self.last_click = None;
                return Some(sig);
            }
        }

        let Some((sound, confidence)) = classification else {
            return Some(sig);
        };

        // Biomechanically, the 2nd click of a rapid double-click ("TCK-tck") often has slightly
        // softer suction than click #1; when click #1 is already pending inside the double-click
        // window, allow a small confidence margin so the pair completes reliably on the first try.
        let click_pair_pending = sound == "click"
            && self
                .last_click
                .is_some_and(|(prev, _)| ts_ms.saturating_sub(prev) <= self.cfg.double_click_window_ms);
        let min_conf = if click_pair_pending {
            (self.cfg.confidence_threshold as f32 - 0.10).max(0.45)
        } else {
            self.cfg.confidence_threshold as f32
        };
        if confidence < min_conf {
            return Some(sig);
        }

        let latency_ms = ts_ms.saturating_sub(burst.onset_ts_ms) as u32;

        // Special handling for `click` -> `double_click` composition!
        if sound == "click" {
            if let Some((prev_click, prev_vec)) = self.last_click {
                let gap = ts_ms.saturating_sub(prev_click);
                let spectral_sim = cosine_similarity(&sig.vector, &prev_vec);
                // When `click` is personally calibrated, both clicks already matched the user's
                // trained model, so allow natural "tick-tock" mouth-shape pitch variation between
                // click #1 and click #2 instead of rejecting genuine pairs.
                let min_sim = if self.profile.has_class("click") { 0.05 } else { 0.40 };
                if gap >= MIN_DOUBLE_CLICK_GAP_MS
                    && gap <= self.cfg.double_click_window_ms
                    && spectral_sim >= min_sim
                {
                    self.last_click = None;
                    self.pending_single_click = None;
                    self.last_trigger_ms = ts_ms;
                    events.push(AcousticEvent::Trigger {
                        sound: "double_click".into(),
                        confidence,
                        latency_ms,
                        ts_ms,
                    });
                    return Some(sig);
                }
            }

            // Enforce refractory cooldown for a fresh click.
            if ts_ms.saturating_sub(self.last_trigger_ms) < self.cfg.cooldown_ms {
                return Some(sig);
            }

            self.last_click = Some((ts_ms, sig.vector));
            if self.cfg.double_click_defer_single {
                self.pending_single_click = Some(PendingSingleClick {
                    ts_ms,
                    confidence,
                    latency_ms,
                });
            } else {
                self.last_trigger_ms = ts_ms;
                events.push(AcousticEvent::Trigger {
                    sound: "click".into(),
                    confidence,
                    latency_ms,
                    ts_ms,
                });
            }
            return Some(sig);
        }

        // Standard discrete trigger (e.g. `pop` or user-trained custom sound).
        if ts_ms.saturating_sub(self.last_trigger_ms) < self.cfg.cooldown_ms {
            return Some(sig);
        }
        self.last_trigger_ms = ts_ms;
        events.push(AcousticEvent::Trigger {
            sound,
            confidence,
            latency_ms,
            ts_ms,
        });
        Some(sig)
    }

    fn classify_transient(&mut self, sig: &SoundSignature, ts_ms: u64) -> Option<(String, f32)> {
        // 1. Query personal profile first (supports custom sounds AND negative-class rejection!).
        if let Some(m) = self.profile.classify(sig, false) {
            if m.rejected_by_negative {
                if self.cfg.typing_guard {
                    self.typing_suppress_until_ms = self.typing_suppress_until_ms.max(ts_ms + 350);
                }
                return None;
            }
            return Some((m.sound, m.confidence));
        }

        // 2. Built-in zero-shot physics detectors (only for sounds not overridden by user training).
        if !self.cfg.builtin_detectors {
            return None;
        }
        classify_builtin_transient(sig, &self.profile)
    }

    fn classify_sustained_frame(&self, feat: &FrameFeatures, snr_db: f32) -> Option<(String, f32)> {
        // Check personal sustained classes if any exist.
        let single_sig = SoundSignature::from_frames(std::slice::from_ref(feat), HOP_MS, snr_db);
        if let Some(m) = self.profile.classify(&single_sig, true) {
            if m.rejected_by_negative {
                return None;
            }
            return Some((m.sound, m.confidence));
        }

        if !self.cfg.builtin_detectors {
            return None;
        }

        // Built-in `hiss` ("tss" / "shh"): focused high-band fricative (> 3.5 kHz) with minimal
        // bass/mid-low energy and spread (non-tonal) spectrum, rejecting both broadband fan/white
        // noise and pure whistles.
        if !self.profile.has_class("hiss") {
            let low = feat.band_ratios[0];
            let mid_low = feat.band_ratios[1];
            let high = feat.band_ratios[3];
            if feat.centroid_hz >= 4_200.0
                && high >= 0.62
                && (low + mid_low) < 0.14
                && feat.zcr >= 0.42
                && feat.tonality <= 0.18
            {
                let score = (0.58
                    + 0.24 * ((high - 0.62) / 0.35).clamp(0.0, 1.0)
                    + 0.18 * ((feat.zcr - 0.42) / 0.35).clamp(0.0, 1.0))
                    .clamp(0.0, 0.98);
                return Some(("hiss".into(), score));
            }
        }

        // Built-in `whistle`: ultra-narrow tonal harmonic peak in 750..3800 Hz.
        if !self.profile.has_class("whistle") {
            let low = feat.band_ratios[0];
            if feat.flatness <= 0.12
                && feat.tonality >= 0.35
                && feat.centroid_hz >= 750.0
                && feat.centroid_hz <= 3_800.0
                && low < 0.14
            {
                let score = (0.60
                    + 0.22 * ((0.12 - feat.flatness) / 0.12).clamp(0.0, 1.0)
                    + 0.18 * ((feat.tonality - 0.35) / 0.45).clamp(0.0, 1.0))
                    .clamp(0.0, 0.98);
                return Some(("whistle".into(), score));
            }
        }

        None
    }
}

/// Zero-shot acoustic physics classifier for canonical mouth transients (`click`, `pop`).
fn classify_builtin_transient(
    sig: &SoundSignature,
    profile: &AcousticProfile,
) -> Option<(String, f32)> {
    let low = sig.vector[12];
    let mid_low = sig.vector[13];
    let mid_high = sig.vector[14];
    let high = sig.vector[15];

    let mut best: Option<(String, f32)> = None;

    // 1. Tongue click ("tck"): crisp short impulse concentrated in 1.8..6 kHz, minimal bass rumble.
    if !profile.has_class("click")
        && (10..=75).contains(&sig.duration_ms)
        && sig.attack_ms <= 30
        && sig.centroid_hz >= 1_850.0
        && sig.centroid_hz <= 6_800.0
        && low < 0.25
        && (mid_high + high) >= 0.52
        && sig.crest_factor >= 2.2
        && sig.flatness <= 0.85
    {
        let hf_score = ((mid_high + high - 0.50) / 0.45).clamp(0.0, 1.0);
        let crisp_score = ((sig.crest_factor - 2.0) / 3.5).clamp(0.0, 1.0);
        let dur_score = if sig.duration_ms <= 45 { 1.0 } else { 0.72 };
        let conf = (0.58 + 0.20 * hf_score + 0.14 * crisp_score + 0.06 * dur_score).clamp(0.0, 0.97);
        best = Some(("click".into(), conf));
    }

    // 2. Lip pop ("pop"): tight bilabial oral-cavity resonance (500..1450 Hz) with minimal bass
    // thud and minimal high-frequency scatter, avoiding false triggers from laptop keyboard switches.
    if !profile.has_class("pop")
        && (20..=85).contains(&sig.duration_ms)
        && sig.attack_ms <= 35
        && sig.centroid_hz >= 520.0
        && sig.centroid_hz <= 1_450.0
        && mid_low >= 0.52
        && low < 0.28
        && high < 0.10
        && (mid_high + high) < 0.36
        && sig.flatness < 0.35
        && sig.crest_factor >= 2.5
    {
        let cavity_score = ((mid_low - 0.50) / 0.45).clamp(0.0, 1.0);
        let tone_score = ((0.35 - sig.flatness) / 0.32).clamp(0.0, 1.0);
        let crisp_score = ((sig.crest_factor - 2.4) / 3.0).clamp(0.0, 1.0);
        let conf =
            (0.58 + 0.20 * cavity_score + 0.14 * tone_score + 0.06 * crisp_score).clamp(0.0, 0.96);
        if best.as_ref().is_none_or(|(_, b)| conf > *b) {
            best = Some(("pop".into(), conf));
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acoustic::dsp::{HOP_SAMPLES, SAMPLE_RATE};
    use std::f32::consts::PI;

    /// Deterministic xorshift32 PRNG for reproducible synthetic audio waveforms.
    struct Rng(u32);
    impl Rng {
        fn new(seed: u32) -> Self {
            Self(seed.max(1))
        }
        fn next_f32(&mut self) -> f32 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.0 = x;
            (x as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }

    /// Feed silence/room floor so the adaptive noise floor stabilizes cleanly.
    fn feed_ambient(engine: &mut AcousticEngine, rng: &mut Rng, ms: u64, amp: f32, t: &mut u64) {
        let hops = (ms / 10) as usize;
        for _ in 0..hops {
            let mut buf = [0.0f32; HOP_SAMPLES];
            for s in &mut buf {
                *s = rng.next_f32() * amp;
            }
            engine.process_hop(&buf, *t);
            *t += 10;
        }
    }

    /// Synthesize a crisp ~20 ms alveolar tongue click ("tck") around 3.4 kHz.
    fn synth_tongue_click(rng: &mut Rng, gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * 22) / 1000; // 22 ms
        let mut out = vec![0.0f32; n];
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE as f32;
            let env = (-(t * 220.0)).exp() * (1.0 - (-(t * 2400.0)).exp());
            let burst = 0.65 * (2.0 * PI * 3_400.0 * t).sin()
                + 0.35 * (2.0 * PI * 4_600.0 * t).sin()
                + 0.25 * rng.next_f32();
            *s = gain * env * burst;
        }
        out
    }

    /// Synthesize a ~32 ms bilabial lip pop around 850 Hz.
    fn synth_lip_pop(gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * 32) / 1000;
        let mut out = vec![0.0f32; n];
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE as f32;
            let env = (-(t * 140.0)).exp() * (1.0 - (-(t * 1200.0)).exp());
            let freq = 750.0 + 350.0 * (-(t * 100.0)).exp();
            *s = gain * env * (2.0 * PI * freq * t).sin();
        }
        out
    }

    /// Synthesize sustained soft alveolar hiss ("tss"/"shh") using a high-pass filtered noise source.
    fn synth_hiss(rng: &mut Rng, ms: usize, gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * ms) / 1000;
        let mut out = vec![0.0f32; n];
        let mut prev1 = 0.0f32;
        let mut prev2 = 0.0f32;
        for s in &mut out {
            let x = rng.next_f32();
            // 2nd-order differencer pushes energy strongly above 3.5 kHz.
            let hp = x - 1.6 * prev1 + 0.64 * prev2;
            prev2 = prev1;
            prev1 = x;
            *s = (hp * 0.45 * gain).clamp(-1.0, 1.0);
        }
        out
    }

    /// Synthesize sustained pure whistle at 1,800 Hz.
    fn synth_whistle(ms: usize, gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * ms) / 1000;
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                gain * (2.0 * PI * 1_800.0 * t).sin()
            })
            .collect()
    }

    /// Synthesize a laptop keyboard switch clack (strong low-frequency chassis thock + broadband noise).
    fn synth_keystroke(rng: &mut Rng, gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * 30) / 1000;
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                let env = (-(t * 110.0)).exp();
                let thock = 0.75 * (2.0 * PI * 210.0 * t).sin();
                let clack = 0.35 * rng.next_f32();
                gain * env * (thock + clack)
            })
            .collect()
    }

    /// Synthesize a ~240 ms spoken syllable (voiced 170 Hz fundamental + formants) followed by a trailing 't'.
    fn synth_speech_syllable(rng: &mut Rng, gain: f32) -> Vec<f32> {
        let n = (SAMPLE_RATE as usize * 240) / 1000;
        let mut out = vec![0.0f32; n];
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE as f32;
            let env = (PI * i as f32 / n as f32).sin();
            let voiced = 0.55 * (2.0 * PI * 170.0 * t).sin()
                + 0.30 * (2.0 * PI * 680.0 * t).sin()
                + 0.20 * (2.0 * PI * 1_850.0 * t).sin()
                + 0.10 * rng.next_f32();
            *s = gain * env * voiced;
        }
        out
    }

    fn feed_pcm(
        engine: &mut AcousticEngine,
        pcm: &[f32],
        ambient_amp: f32,
        rng: &mut Rng,
        t: &mut u64,
    ) -> Vec<AcousticEvent> {
        let mut all = Vec::new();
        for chunk in pcm.chunks(HOP_SAMPLES) {
            let mut hop = [0.0f32; HOP_SAMPLES];
            for (i, slot) in hop.iter_mut().enumerate() {
                let sig = chunk.get(i).copied().unwrap_or(0.0);
                *slot = sig + rng.next_f32() * ambient_amp;
            }
            let step = engine.process_hop(&hop, *t);
            all.extend(step.events);
            *t += 10;
        }
        all
    }

    #[test]
    fn single_tongue_click_triggers_under_40ms_and_double_click_composes() {
        let mut engine = AcousticEngine::new(AcousticConfig::default(), AcousticProfile::default());
        let mut rng = Rng::new(7);
        let mut t = 1_000u64;
        feed_ambient(&mut engine, &mut rng, 400, 0.001, &mut t);

        // Single click
        let click1 = synth_tongue_click(&mut rng, 0.45);
        let mut evts = feed_pcm(&mut engine, &click1, 0.001, &mut rng, &mut t);
        evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 4], 0.001, &mut rng, &mut t));

        assert_eq!(evts.len(), 1, "expected 1 click event, got {evts:?}");
        match &evts[0] {
            AcousticEvent::Trigger {
                sound,
                confidence,
                latency_ms,
                ..
            } => {
                assert_eq!(sound, "click");
                assert!(*confidence >= 0.65, "conf={confidence}");
                assert!(
                    *latency_ms <= 40,
                    "single click latency must be <= 40 ms, got {latency_ms} ms"
                );
            }
            other => panic!("unexpected event {other:?}"),
        }

        // Wait 120 ms, then 2nd click -> double_click!
        feed_ambient(&mut engine, &mut rng, 120, 0.001, &mut t);
        let click2 = synth_tongue_click(&mut rng, 0.45);
        let mut evts2 = feed_pcm(&mut engine, &click2, 0.001, &mut rng, &mut t);
        evts2.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 4], 0.001, &mut rng, &mut t));
        assert!(
            evts2.iter().any(|e| matches!(e, AcousticEvent::Trigger { sound, .. } if sound == "double_click")),
            "expected double_click, got {evts2:?}"
        );
    }

    #[test]
    fn lip_pop_detected_cleanly_distinct_from_click() {
        let mut engine = AcousticEngine::new(AcousticConfig::default(), AcousticProfile::default());
        let mut rng = Rng::new(19);
        let mut t = 1_000u64;
        feed_ambient(&mut engine, &mut rng, 400, 0.001, &mut t);

        let pop = synth_lip_pop(0.45);
        let mut evts = feed_pcm(&mut engine, &pop, 0.001, &mut rng, &mut t);
        evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 5], 0.001, &mut rng, &mut t));
        assert!(
            evts.iter().any(|e| matches!(e, AcousticEvent::Trigger { sound, .. } if sound == "pop")),
            "expected pop, got {evts:?}"
        );
    }

    #[test]
    fn soft_hiss_and_whistle_engage_and_release_hold_clutch() {
        let mut engine = AcousticEngine::new(AcousticConfig::default(), AcousticProfile::default());
        let mut rng = Rng::new(42);
        let mut t = 1_000u64;
        feed_ambient(&mut engine, &mut rng, 400, 0.001, &mut t);

        // 220 ms soft hiss followed by 120 ms quiet
        let hiss = synth_hiss(&mut rng, 220, 0.25);
        let mut evts = feed_pcm(&mut engine, &hiss, 0.001, &mut rng, &mut t);
        evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 12], 0.001, &mut rng, &mut t));
        assert!(
            evts.iter().any(|e| matches!(e, AcousticEvent::HoldStart { sound, .. } if sound == "hiss")),
            "expected hiss HoldStart, got {evts:?}"
        );
        assert!(
            evts.iter().any(|e| matches!(e, AcousticEvent::HoldEnd { sound, .. } if sound == "hiss")),
            "expected hiss HoldEnd, got {evts:?}"
        );

        // 240 ms whistle followed by 120 ms quiet
        feed_ambient(&mut engine, &mut rng, 250, 0.001, &mut t);
        let whistle = synth_whistle(240, 0.25);
        let mut w_evts = feed_pcm(&mut engine, &whistle, 0.001, &mut rng, &mut t);
        w_evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 12], 0.001, &mut rng, &mut t));
        assert!(
            w_evts.iter().any(|e| matches!(e, AcousticEvent::HoldStart { sound, .. } if sound == "whistle")),
            "expected whistle HoldStart, got {w_evts:?}"
        );
        assert!(
            w_evts.iter().any(|e| matches!(e, AcousticEvent::HoldEnd { sound, .. } if sound == "whistle")),
            "expected whistle HoldEnd, got {w_evts:?}"
        );
    }

    #[test]
    fn rejects_keyboard_typing_speech_and_steady_fan_noise() {
        let mut engine = AcousticEngine::new(AcousticConfig::default(), AcousticProfile::default());
        let mut rng = Rng::new(99);
        let mut t = 1_000u64;
        feed_ambient(&mut engine, &mut rng, 400, 0.001, &mut t);

        // 1. Rapid keyboard typing (6 keystrokes 110 ms apart)
        let mut kb_evts = Vec::new();
        for _ in 0..6 {
            let k = synth_keystroke(&mut rng, 0.35);
            kb_evts.extend(feed_pcm(&mut engine, &k, 0.001, &mut rng, &mut t));
            kb_evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 8], 0.001, &mut rng, &mut t));
        }
        assert!(kb_evts.is_empty(), "keyboard typing must be rejected, got {kb_evts:?}");

        // 2. Speech syllable immediately followed by a trailing plosive (within speech guard window)
        feed_ambient(&mut engine, &mut rng, 800, 0.001, &mut t);
        let speech = synth_speech_syllable(&mut rng, 0.35);
        let mut sp_evts = feed_pcm(&mut engine, &speech, 0.001, &mut rng, &mut t);
        sp_evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 5], 0.001, &mut rng, &mut t));
        let trailing_t = synth_tongue_click(&mut rng, 0.35);
        sp_evts.extend(feed_pcm(&mut engine, &trailing_t, 0.001, &mut rng, &mut t));
        sp_evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 5], 0.001, &mut rng, &mut t));
        assert!(sp_evts.is_empty(), "speech + trailing plosive must be rejected, got {sp_evts:?}");

        // 3. Steady pink/broadband fan noise jump (-34 dBFS continuous):
        // must produce 0 triggers, adapt the noise floor upward so the gate closes again,
        // and still detect a deliberate click afterward!
        let mut fan_evts = Vec::new();
        let mut lp = 0.0f32;
        let mut last_gate = true;
        for frame_i in 0..320 {
            let mut hop = [0.0f32; HOP_SAMPLES];
            for s in &mut hop {
                let w = rng.next_f32() * 0.02;
                if frame_i < 160 {
                    lp = 0.75 * lp + 0.25 * w;
                    *s = lp * 2.0;
                } else {
                    *s = w;
                }
            }
            let step = engine.process_hop(&hop, t);
            last_gate = step.gate_open;
            fan_evts.extend(step.events);
            t += 10;
        }
        assert!(fan_evts.is_empty(), "fan/white noise must produce 0 triggers, got {fan_evts:?}");
        assert!(
            !last_gate && engine.noise_floor_db() > -48.0,
            "noise floor must recover upward after ambient jump (floor={:.1}, gate={last_gate})",
            engine.noise_floor_db()
        );
        // Deliberate click above the adapted fan floor must still be recognized!
        let click = synth_tongue_click(&mut rng, 0.55);
        let mut post_evts = feed_pcm(&mut engine, &click, 0.015, &mut rng, &mut t);
        post_evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 5], 0.015, &mut rng, &mut t));
        assert!(
            post_evts
                .iter()
                .any(|e| matches!(e, AcousticEvent::Trigger { sound, .. } if sound == "click")),
            "click must still trigger after noise-floor adaptation, got {post_evts:?}"
        );
    }

    #[test]
    fn deferred_single_click_mode_emits_only_double_click_when_paired() {
        let mut cfg = AcousticConfig::default();
        cfg.double_click_defer_single = true;
        let mut engine = AcousticEngine::new(cfg, AcousticProfile::default());
        let mut rng = Rng::new(123);
        let mut t = 1_000u64;
        feed_ambient(&mut engine, &mut rng, 400, 0.001, &mut t);

        let c1 = synth_tongue_click(&mut rng, 0.45);
        let mut evts = feed_pcm(&mut engine, &c1, 0.001, &mut rng, &mut t);
        evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 12], 0.001, &mut rng, &mut t));
        assert!(evts.is_empty(), "single click should still be deferred");

        let c2 = synth_tongue_click(&mut rng, 0.45);
        evts.extend(feed_pcm(&mut engine, &c2, 0.001, &mut rng, &mut t));
        evts.extend(feed_pcm(&mut engine, &[0.0; HOP_SAMPLES * 35], 0.001, &mut rng, &mut t));
        assert_eq!(evts.len(), 1);
        assert!(matches!(&evts[0], AcousticEvent::Trigger { sound, .. } if sound == "double_click"));
    }

    #[test]
    fn reverberant_tail_and_back_to_back_calibrated_double_clicks_fire_on_first_try() {
        // Synthesize a tongue click at variable cavity frequency (dark 1.7 kHz vs bright 3.6 kHz)
        // plus realistic 60 ms room reverb tail that stays well above the VAD floor!
        let synth_reverb_click = |rng: &mut Rng, freq: f32, gain: f32| -> Vec<f32> {
            let n = (SAMPLE_RATE as usize * 75) / 1000;
            (0..n)
                .map(|i| {
                    let t = i as f32 / SAMPLE_RATE as f32;
                    let core = (-t * 240.0).exp()
                        * (0.72 * (2.0 * PI * freq * t).sin() + 0.25 * rng.next_f32());
                    // Smooth 60 ms room reverb tail starting ~14 dB below peak
                    let tail = if t >= 0.015 {
                        0.12 * (-(t - 0.015) * 45.0).exp() * (2.0 * PI * (freq * 0.7) * t).sin()
                    } else {
                        0.0
                    };
                    gain * (core + tail)
                })
                .collect()
        };

        // 1. Calibrate a personal click profile spanning both dark (1.8 kHz) and bright (3.6 kHz) clicks.
        let mut train_engine =
            AcousticEngine::new(AcousticConfig::default(), AcousticProfile::default());
        train_engine.set_training_mode_kind(true, false);
        let mut rng = Rng::new(77);
        let mut t = 1_000u64;
        feed_ambient(&mut train_engine, &mut rng, 400, 0.0008, &mut t);

        let mut samples = Vec::new();
        for freq in [1_800.0, 2_000.0, 2_300.0, 3_300.0, 3_600.0, 3_800.0] {
            let pcm = synth_reverb_click(&mut rng, freq, 0.45);
            for chunk in pcm.chunks(HOP_SAMPLES) {
                let mut hop = [0.0f32; HOP_SAMPLES];
                for (i, slot) in hop.iter_mut().enumerate() {
                    *slot = chunk.get(i).copied().unwrap_or(0.0) + rng.next_f32() * 0.0008;
                }
                let step = train_engine.process_hop(&hop, t);
                if let Some(sig) = step.captured_signature {
                    samples.push(sig);
                }
                t += 10;
            }
            feed_ambient(&mut train_engine, &mut rng, 150, 0.0008, &mut t);
        }
        assert_eq!(samples.len(), 6, "tail_drain must prevent ghost reverb samples during training");

        let mut profile = AcousticProfile::default();
        profile
            .upsert_samples("click", false, samples, false, None, 1000)
            .unwrap();

        // 2. Live engine with BOTH typing_guard AND speech_guard enabled!
        let mut cfg = AcousticConfig::default();
        cfg.typing_guard = true;
        cfg.speech_guard = true;
        let mut live = AcousticEngine::new(cfg, profile);
        let mut t = 1_000u64;
        feed_ambient(&mut live, &mut rng, 400, 0.0008, &mut t);

        // Attempt 1: dark click (1.8 kHz, loud) with reverb tail, then 75 ms later bright softer click (3.6 kHz)!
        let c1 = synth_reverb_click(&mut rng, 1_800.0, 0.48);
        let mut evts = feed_pcm(&mut live, &c1, 0.0008, &mut rng, &mut t);
        evts.extend(feed_pcm(&mut live, &[0.0; HOP_SAMPLES * 3], 0.0008, &mut rng, &mut t));
        let c2 = synth_reverb_click(&mut rng, 3_600.0, 0.24);
        evts.extend(feed_pcm(&mut live, &c2, 0.0008, &mut rng, &mut t));
        evts.extend(feed_pcm(&mut live, &[0.0; HOP_SAMPLES * 6], 0.0008, &mut rng, &mut t));

        let d1 = evts
            .iter()
            .filter(|e| matches!(e, AcousticEvent::Trigger { sound, .. } if sound == "double_click"))
            .count();
        assert_eq!(d1, 1, "first dark->bright reverberant double click must fire on first try: {evts:?}");

        // Attempt 2: immediately 180 ms later, do a SECOND double click (workspace 1 -> 2 -> 3)!
        feed_ambient(&mut live, &mut rng, 180, 0.0008, &mut t);
        let c3 = synth_reverb_click(&mut rng, 3_500.0, 0.45);
        let mut evts2 = feed_pcm(&mut live, &c3, 0.0008, &mut rng, &mut t);
        evts2.extend(feed_pcm(&mut live, &[0.0; HOP_SAMPLES * 3], 0.0008, &mut rng, &mut t));
        let c4 = synth_reverb_click(&mut rng, 1_900.0, 0.25);
        evts2.extend(feed_pcm(&mut live, &c4, 0.0008, &mut rng, &mut t));
        evts2.extend(feed_pcm(&mut live, &[0.0; HOP_SAMPLES * 6], 0.0008, &mut rng, &mut t));

        let d2 = evts2
            .iter()
            .filter(|e| matches!(e, AcousticEvent::Trigger { sound, .. } if sound == "double_click"))
            .count();
        assert_eq!(d2, 1, "back-to-back calibrated double click must not self-trigger typing_guard: {evts2:?}");
    }
}
