//! Personal local acoustic signature profile (`~/.local/share/holos/acoustic/profile.json`).
//!
//! Privacy-first: stores ONLY compact 24-dimensional spectral/envelope feature vectors
//! (MFCCs + band ratios + temporal shape descriptors) — **zero raw audio recordings** are
//! written to disk.
//!
//! Supports both positive trigger classes (`click`, `pop`, `hiss`, `whistle`, or any custom
//! sound name) and negative/reject classes (`noise`, `keyboard`, `speech`, `reject`) so users
//! can teach Holos their exact microphone + room + keyboard switches in ~15 seconds.

use crate::acoustic::dsp::{FrameFeatures, NUM_MFCC};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const SIGNATURE_DIM: usize = 24;

/// Canonical names treated as explicit negative/reject classes during classification.
pub fn is_negative_class(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "noise" | "keyboard" | "clack" | "speech" | "cough" | "reject" | "negative"
    )
}

/// Sanitize a user-provided sound class name into a clean snake_case identifier.
pub fn sanitize_sound_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch == ' ') && !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Gain-invariant 24-dimensional acoustic signature extracted from a captured sound segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundSignature {
    /// 24-dim feature vector:
    /// - `[0..12]`: peak-weighted mean MFCC C1..=C12 (scaled by 0.25)
    /// - `[12..16]`: energy band ratios `[<500, 500..1500, 1500..3500, 3500..8000 Hz]`
    /// - `[16]`: `duration_ms / 120.0` (clamped `0..2.5`)
    /// - `[17]`: `attack_ms / 50.0` (clamped `0..2.0`)
    /// - `[18]`: `centroid_hz / 8000.0`
    /// - `[19]`: `rolloff85_hz / 8000.0`
    /// - `[20]`: `zcr`
    /// - `[21]`: `flatness`
    /// - `[22]`: `crest_factor / 10.0` (clamped `0..2.0`)
    /// - `[23]`: `tonality`
    pub vector: [f32; SIGNATURE_DIM],
    pub duration_ms: u32,
    pub attack_ms: u32,
    pub centroid_hz: f32,
    pub zcr: f32,
    pub flatness: f32,
    pub crest_factor: f32,
    pub peak_snr_db: f32,
    #[serde(default)]
    pub max_peak: f32,
}

impl SoundSignature {
    /// Aggregate a contiguous slice of active `FrameFeatures` into a `SoundSignature`.
    /// Weights spectral frames by RMS energy so the core acoustic burst dominates over
    /// quiet onset/tail frames.
    pub fn from_frames(frames: &[FrameFeatures], hop_ms: u32, peak_snr_db: f32) -> Self {
        if frames.is_empty() {
            return Self {
                vector: [0.0; SIGNATURE_DIM],
                duration_ms: 0,
                attack_ms: 0,
                centroid_hz: 0.0,
                zcr: 0.0,
                flatness: 1.0,
                crest_factor: 1.0,
                peak_snr_db,
                max_peak: 0.0,
            };
        }

        let mut peak_idx = 0usize;
        let mut max_rms = 0.0f32;
        let mut max_peak = 0.0f32;
        let mut max_crest = 1.0f32;
        let mut total_w = 0.0f32;

        let mut mfcc_acc = [0.0f32; NUM_MFCC];
        let mut band_acc = [0.0f32; 4];
        let mut centroid_acc = 0.0f32;
        let mut rolloff_acc = 0.0f32;
        let mut zcr_acc = 0.0f32;
        let mut flatness_acc = 0.0f32;
        let mut tonality_acc = 0.0f32;

        for (i, f) in frames.iter().enumerate() {
            if f.rms > max_rms {
                max_rms = f.rms;
                peak_idx = i;
            }
            if f.peak > max_peak {
                max_peak = f.peak;
            }
            if f.crest_factor > max_crest {
                max_crest = f.crest_factor;
            }
            // Energy-squared weighting emphasizes the crisp core of the transient.
            let w = (f.rms * f.rms).max(1e-8);
            total_w += w;
            for c in 0..NUM_MFCC {
                mfcc_acc[c] += f.mfcc[c] * w;
            }
            for b in 0..4 {
                band_acc[b] += f.band_ratios[b] * w;
            }
            centroid_acc += f.centroid_hz * w;
            rolloff_acc += f.rolloff85_hz * w;
            zcr_acc += f.zcr * w;
            flatness_acc += f.flatness * w;
            tonality_acc += f.tonality * w;
        }

        let inv_w = if total_w > 0.0 { 1.0 / total_w } else { 1.0 };
        let duration_ms = (frames.len() as u32) * hop_ms;
        let attack_ms = ((peak_idx as u32) + 1) * hop_ms;
        let centroid_hz = centroid_acc * inv_w;
        let rolloff85_hz = rolloff_acc * inv_w;
        let zcr = zcr_acc * inv_w;
        let flatness = flatness_acc * inv_w;
        let tonality = tonality_acc * inv_w;

        let mut vec = [0.0f32; SIGNATURE_DIM];
        for c in 0..NUM_MFCC {
            // Scale MFCCs down into ~[-1.5, 1.5] so they balance cleanly with [0..1] ratios.
            vec[c] = (mfcc_acc[c] * inv_w) * 0.22;
        }
        for b in 0..4 {
            vec[12 + b] = band_acc[b] * inv_w;
        }
        vec[16] = (duration_ms as f32 / 120.0).clamp(0.0, 2.5);
        vec[17] = (attack_ms as f32 / 50.0).clamp(0.0, 2.0);
        vec[18] = (centroid_hz / 8_000.0).clamp(0.0, 1.0);
        vec[19] = (rolloff85_hz / 8_000.0).clamp(0.0, 1.0);
        vec[20] = zcr.clamp(0.0, 1.0);
        vec[21] = flatness.clamp(0.0, 1.0);
        vec[22] = (max_crest / 10.0).clamp(0.0, 2.0);
        vec[23] = tonality.clamp(0.0, 1.0);

        Self {
            vector: vec,
            duration_ms,
            attack_ms,
            centroid_hz,
            zcr,
            flatness,
            crest_factor: max_crest,
            peak_snr_db,
            max_peak,
        }
    }
}

/// Stored template set for one trained sound class.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainedSoundClass {
    pub name: String,
    pub negative: bool,
    pub sustained: bool,
    pub samples: Vec<SoundSignature>,
    pub updated_unix_ms: u64,
}

impl TrainedSoundClass {
    pub fn centroid(&self) -> [f32; SIGNATURE_DIM] {
        let mut out = [0.0f32; SIGNATURE_DIM];
        if self.samples.is_empty() {
            return out;
        }
        for s in &self.samples {
            for i in 0..SIGNATURE_DIM {
                out[i] += s.vector[i];
            }
        }
        let inv = 1.0 / self.samples.len() as f32;
        for v in &mut out {
            *v *= inv;
        }
        out
    }

    /// Per-dimension spread with a safe floor so small training sets don't overfit to zero variance.
    /// Gives gentler weight to burst duration/attack so slight live-vs-train tail differences
    /// never reject a genuine calibrated sound.
    pub fn inv_std(&self) -> [f32; SIGNATURE_DIM] {
        let mut out = [1.0f32; SIGNATURE_DIM];
        if self.samples.len() >= 3 {
            let mean = self.centroid();
            for i in 0..SIGNATURE_DIM {
                let var = self
                    .samples
                    .iter()
                    .map(|s| {
                        let d = s.vector[i] - mean[i];
                        d * d
                    })
                    .sum::<f32>()
                    / self.samples.len() as f32;
                let std = var.sqrt().clamp(0.18, 1.5);
                out[i] = (0.35 / std).clamp(0.4, 2.0);
            }
        }
        // Keep duration [16], attack [17], and crest [22] softly weighted for transients so
        // natural ring-down and volume/suction variation between click #1 and click #2 don't
        // overpower spectral MFCC + band timbre.
        out[16] *= 0.35;
        out[17] *= 0.35;
        out[22] *= 0.45;
        out
    }

    /// Measure intra-class consistency (`0.0..=1.0`, higher = tighter calibration) using
    /// dimension-normalized RMS distance so the score is scale-independent and robust to one
    /// slightly softer/louder sample.
    pub fn consistency_score(&self) -> f32 {
        if self.samples.len() < 2 {
            return 1.0;
        }
        let mean = self.centroid();
        let mut dists: Vec<f32> = self
            .samples
            .iter()
            .map(|s| euclidean_dist(&s.vector, &mean) / (SIGNATURE_DIM as f32).sqrt())
            .collect();
        dists.sort_by(|a, b| a.total_cmp(b));
        // Trim the single worst outlier when >= 6 samples exist so one stray breath doesn't dominate.
        let keep = if dists.len() >= 6 {
            dists.len() - 1
        } else {
            dists.len()
        };
        let rms_mean = dists[..keep].iter().sum::<f32>() / keep as f32;
        (-rms_mean * 0.95).exp().clamp(0.0, 1.0)
    }
}

/// Match outcome from querying the personal acoustic profile.
#[derive(Debug, Clone)]
pub struct ProfileMatch {
    pub sound: String,
    pub confidence: f32,
    pub distance: f32,
    pub rejected_by_negative: bool,
}

/// Complete personal acoustic profile persisted locally in `~/.local/share/holos/acoustic/profile.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AcousticProfile {
    pub version: u32,
    pub source_hint: Option<String>,
    pub classes: BTreeMap<String, TrainedSoundClass>,
}

impl AcousticProfile {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn default_dir() -> PathBuf {
        if let Ok(xdg) = env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("holos").join("acoustic");
            }
        }
        let home = env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("holos")
            .join("acoustic")
    }

    pub fn default_path() -> PathBuf {
        Self::default_dir().join("profile.json")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                let parsed: AcousticProfile = serde_json::from_str(&raw)
                    .map_err(|e| format!("Failed to parse {}: {e}", path.display()))?;
                if parsed.version != 0 && parsed.version > Self::CURRENT_VERSION {
                    return Err(format!(
                        "Unsupported acoustic profile schema version {} in {}",
                        parsed.version,
                        path.display()
                    ));
                }
                Ok(parsed)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                version: Self::CURRENT_VERSION,
                source_hint: None,
                classes: BTreeMap::new(),
            }),
            Err(e) => Err(format!("Failed to read {}: {e}", path.display())),
        }
    }

    pub fn load_default() -> Self {
        Self::load(&Self::default_path()).unwrap_or_else(|e| {
            eprintln!("holos: acoustic profile load warning: {e}");
            Self {
                version: Self::CURRENT_VERSION,
                source_hint: None,
                classes: BTreeMap::new(),
            }
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let mut to_write = self.clone();
        to_write.version = Self::CURRENT_VERSION;
        let body = serde_json::to_string_pretty(&to_write)
            .map_err(|e| format!("Failed to serialize acoustic profile: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, body).map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, path).map_err(|e| format!("Failed to replace {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn upsert_samples(
        &mut self,
        raw_name: &str,
        sustained: bool,
        samples: Vec<SoundSignature>,
        append: bool,
        source_hint: Option<String>,
        now_ms: u64,
    ) -> Result<String, String> {
        let name = sanitize_sound_name(raw_name);
        if name.is_empty() {
            return Err("sound name must contain at least one letter or digit".into());
        }
        let negative = is_negative_class(&name);
        if let Some(src) = source_hint {
            self.source_hint = Some(src);
        }
        self.version = Self::CURRENT_VERSION;
        match self.classes.get_mut(&name) {
            Some(existing) if append => {
                existing.samples.extend(samples);
                existing.sustained = sustained;
                existing.negative = negative;
                existing.updated_unix_ms = now_ms;
            }
            _ => {
                self.classes.insert(
                    name.clone(),
                    TrainedSoundClass {
                        name: name.clone(),
                        negative,
                        sustained,
                        samples,
                        updated_unix_ms: now_ms,
                    },
                );
            }
        }
        Ok(name)
    }

    pub fn has_class(&self, name: &str) -> bool {
        self.classes
            .get(name)
            .is_some_and(|c| !c.samples.is_empty())
    }

    /// Names of all positive (non-negative) trained trigger classes.
    pub fn positive_sound_names(&self) -> Vec<String> {
        self.classes
            .values()
            .filter(|c| !c.negative && !c.samples.is_empty())
            .map(|c| c.name.clone())
            .collect()
    }

    /// Classify a candidate `SoundSignature` against trained classes (k-NN + standardized
    /// distance + cosine similarity + negative-class rejection).
    ///
    /// Returns `Some(ProfileMatch)` if a trained class matches strongly or if a negative
    /// class explicitly rejects the candidate (`rejected_by_negative = true`).
    pub fn classify(&self, sig: &SoundSignature, sustained: bool) -> Option<ProfileMatch> {
        if self.classes.is_empty() {
            return None;
        }

        // Score every eligible class (for negative classes, evaluate against transients & holds alike).
        struct ClassScore {
            name: String,
            negative: bool,
            dist: f32,
            cosine: f32,
        }

        let mut scores: Vec<ClassScore> = Vec::new();
        for cls in self.classes.values() {
            if cls.samples.is_empty() {
                continue;
            }
            if !cls.negative && cls.sustained != sustained {
                continue;
            }
            // For sustained holds (e.g. hiss/whistle), ignore burst duration [16] and attack [17]
            // because calibration records 150-250 ms bursts while real-time hold inference evaluates
            // 10 ms frames! The hold state machine handles duration hysteresis separately.
            let mut weights = cls.inv_std();
            if sustained {
                weights[16] = 0.0;
                weights[17] = 0.0;
            }
            let mut sample_dists: Vec<(f32, f32)> = cls
                .samples
                .iter()
                .map(|tpl| {
                    let d = weighted_rms_dist(&sig.vector, &tpl.vector, &weights);
                    let cos = masked_cosine_similarity(&sig.vector, &tpl.vector, sustained);
                    (d, cos)
                })
                .collect();
            sample_dists.sort_by(|a, b| a.0.total_cmp(&b.0));

            let k = sample_dists.len().min(3);
            let knn_dist = sample_dists[..k].iter().map(|x| x.0).sum::<f32>() / k as f32;
            let knn_cos = sample_dists[..k].iter().map(|x| x.1).sum::<f32>() / k as f32;

            // Favor k-NN (0.80) over global centroid (0.20) so natural mouth-shape pitch variation
            // across a user's real clicks (e.g. 1.4 kHz .. 4.2 kHz) matches its nearest cluster
            // cleanly while remaining robust to single outlier training samples.
            let c_vec = cls.centroid();
            let c_dist = weighted_rms_dist(&sig.vector, &c_vec, &weights);
            let blended_dist = 0.80 * knn_dist + 0.20 * c_dist;

            scores.push(ClassScore {
                name: cls.name.clone(),
                negative: cls.negative,
                dist: blended_dist,
                cosine: knn_cos,
            });
        }

        if scores.is_empty() {
            return None;
        }
        scores.sort_by(|a, b| a.dist.total_cmp(&b.dist));

        let best = &scores[0];
        let max_accept_dist = 0.40f32;
        if best.dist > max_accept_dist || best.cosine < 0.60 {
            return None;
        }

        // If closest class is a negative/reject template (e.g. trained keyboard clacks), reject!
        if best.negative {
            return Some(ProfileMatch {
                sound: best.name.clone(),
                confidence: 0.0,
                distance: best.dist,
                rejected_by_negative: true,
            });
        }

        // Check margin independently against the closest negative/reject class (not just runner-up!).
        if let Some(best_neg) = scores.iter().find(|s| s.negative) {
            let neg_ratio = best_neg.dist / best.dist.max(0.02);
            if neg_ratio < 1.18 {
                return Some(ProfileMatch {
                    sound: best_neg.name.clone(),
                    confidence: 0.0,
                    distance: best_neg.dist,
                    rejected_by_negative: true,
                });
            }
        }

        // Check margin against closest competing positive class.
        let margin_boost = if let Some(second_pos) = scores.iter().skip(1).find(|s| !s.negative) {
            let ratio = second_pos.dist / best.dist.max(0.02);
            if ratio < 1.08 { 0.78 } else { 1.0 }
        } else {
            1.0
        };

        // Smooth confidence curve calibrated for dimension-normalized RMS distance + k-NN cosine.
        let scaled = best.dist / 0.42;
        let dist_conf = (-scaled * scaled).exp();
        let cos_conf = ((best.cosine - 0.55) / 0.45).clamp(0.0, 1.0);
        let confidence = (0.55 * dist_conf + 0.45 * cos_conf) * margin_boost;

        Some(ProfileMatch {
            sound: best.name.clone(),
            confidence: confidence.clamp(0.0, 0.99),
            distance: best.dist,
            rejected_by_negative: false,
        })
    }
}

fn euclidean_dist(a: &[f32; SIGNATURE_DIM], b: &[f32; SIGNATURE_DIM]) -> f32 {
    let mut sum = 0.0f32;
    for i in 0..SIGNATURE_DIM {
        let d = a[i] - b[i];
        sum += d * d;
    }
    sum.sqrt()
}

/// Dimension-normalized weighted RMS distance (`sqrt(sum((d_i * w_i)^2) / sum(w_i^2))`).
/// Invariant to active dimensionality (24 dims for transients vs 22 dims for sustained holds).
fn weighted_rms_dist(
    a: &[f32; SIGNATURE_DIM],
    b: &[f32; SIGNATURE_DIM],
    w: &[f32; SIGNATURE_DIM],
) -> f32 {
    let mut num = 0.0f32;
    let mut den = 0.0f32;
    for i in 0..SIGNATURE_DIM {
        let d = (a[i] - b[i]) * w[i];
        num += d * d;
        den += w[i] * w[i];
    }
    if den > 1e-8 {
        (num / den).sqrt()
    } else {
        0.0
    }
}

pub fn cosine_similarity(a: &[f32; SIGNATURE_DIM], b: &[f32; SIGNATURE_DIM]) -> f32 {
    masked_cosine_similarity(a, b, false)
}

fn masked_cosine_similarity(
    a: &[f32; SIGNATURE_DIM],
    b: &[f32; SIGNATURE_DIM],
    ignore_duration_attack: bool,
) -> f32 {
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..SIGNATURE_DIM {
        if ignore_duration_attack && (i == 16 || i == 17) {
            continue;
        }
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = (na * nb).sqrt();
    if denom > 1e-8 {
        (dot / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_sig(centroid_norm: f32, mfcc0: f32, high_band: f32) -> SoundSignature {
        let mut v = [0.0f32; SIGNATURE_DIM];
        v[0] = mfcc0;
        v[1] = -mfcc0 * 0.5;
        v[12] = (1.0 - high_band).max(0.0);
        v[15] = high_band;
        v[16] = 0.25;
        v[17] = 0.20;
        v[18] = centroid_norm;
        v[19] = (centroid_norm + 0.1).min(1.0);
        v[20] = centroid_norm * 0.6;
        v[21] = 0.35;
        v[22] = 0.65;
        SoundSignature {
            vector: v,
            duration_ms: 30,
            attack_ms: 10,
            centroid_hz: centroid_norm * 8_000.0,
            zcr: v[20],
            flatness: 0.35,
            crest_factor: 6.5,
            peak_snr_db: 24.0,
            max_peak: 0.45,
        }
    }

    #[test]
    fn trained_sustained_hiss_matches_single_10ms_frame_ignoring_burst_duration() {
        let mut prof = AcousticProfile::default();
        // Trained on 200 ms bursts (vector[16] = 200/120 = 1.67, attack = 1.0)
        let mut train_samples = Vec::new();
        for delta in [-0.02f32, 0.0, 0.015, -0.01] {
            let mut s = fake_sig(0.68 + delta, -0.6 + delta, 0.85);
            s.duration_ms = 200;
            s.attack_ms = 50;
            s.vector[16] = 200.0 / 120.0;
            s.vector[17] = 1.0;
            train_samples.push(s);
        }
        prof.upsert_samples("hiss", true, train_samples, false, None, 1000)
            .unwrap();

        // Live 10 ms frame probe has duration_ms = 10, attack_ms = 10
        let mut live_frame = fake_sig(0.68, -0.6, 0.85);
        live_frame.duration_ms = 10;
        live_frame.attack_ms = 10;
        live_frame.vector[16] = 10.0 / 120.0;
        live_frame.vector[17] = 10.0 / 50.0;

        let matched = prof
            .classify(&live_frame, true)
            .expect("trained sustained hiss must match 10 ms live frame");
        assert!(!matched.rejected_by_negative);
        assert_eq!(matched.sound, "hiss");
        assert!(matched.confidence >= 0.80, "conf={}", matched.confidence);
    }

    #[test]
    fn personal_profile_matches_custom_sound_and_rejects_trained_keyboard_noise() {
        let mut prof = AcousticProfile::default();
        let snap_samples = vec![
            fake_sig(0.55, 1.1, 0.72),
            fake_sig(0.57, 1.05, 0.70),
            fake_sig(0.53, 1.15, 0.74),
            fake_sig(0.56, 1.08, 0.71),
        ];
        let kb_samples = vec![
            fake_sig(0.18, -0.9, 0.15),
            fake_sig(0.20, -0.85, 0.18),
            fake_sig(0.17, -0.95, 0.14),
            fake_sig(0.19, -0.88, 0.16),
        ];

        prof.upsert_samples("Finger Snap!", false, snap_samples, false, None, 1000)
            .unwrap();
        prof.upsert_samples("keyboard", false, kb_samples, false, None, 1000)
            .unwrap();

        assert_eq!(prof.positive_sound_names(), vec!["finger_snap"]);

        // Test close snap -> positive match
        let probe_snap = fake_sig(0.55, 1.11, 0.73);
        let m = prof.classify(&probe_snap, false).unwrap();
        assert!(!m.rejected_by_negative);
        assert_eq!(m.sound, "finger_snap");
        assert!(m.confidence > 0.85, "conf={}", m.confidence);

        // Test keyboard clack -> rejected by negative class
        let probe_kb = fake_sig(0.19, -0.90, 0.16);
        let r = prof.classify(&probe_kb, false).unwrap();
        assert!(r.rejected_by_negative);
    }

    #[test]
    fn profile_roundtrips_json_atomically() {
        let path = std::env::temp_dir().join(format!(
            "holos-acoustic-prof-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);

        let mut prof = AcousticProfile::default();
        prof.upsert_samples(
            "click",
            false,
            vec![fake_sig(0.50, 0.9, 0.65)],
            false,
            Some("omarchy_asahi_mic".into()),
            42,
        )
        .unwrap();
        prof.save(&path).unwrap();

        let loaded = AcousticProfile::load(&path).unwrap();
        assert_eq!(loaded.version, AcousticProfile::CURRENT_VERSION);
        assert_eq!(loaded.source_hint.as_deref(), Some("omarchy_asahi_mic"));
        assert!(loaded.has_class("click"));
        let _ = fs::remove_file(&path);
    }
}
