//! Pure-Rust real-time audio DSP for non-language mouth-sound triggers.
//!
//! Frame geometry:
//! - Sample rate: `16,000 Hz` mono `f32` (`[-1.0, 1.0]`)
//! - Hop size: `160` samples (`10 ms`, 100 frames/sec)
//! - Analysis window: `256` samples (`16 ms`, Hann-windowed radix-2 FFT, `62.5 Hz/bin`)
//!
//! Idle frames below the adaptive noise-floor gate skip FFT and Mel/MFCC computation
//! completely (< 1 µs/frame -> negligible idle CPU).

use std::f32::consts::PI;

pub const SAMPLE_RATE: u32 = 16_000;
pub const HOP_SAMPLES: usize = 160; // 10 ms at 16 kHz
pub const FFT_SIZE: usize = 256; // 16 ms at 16 kHz
pub const SPECTRUM_BINS: usize = FFT_SIZE / 2 + 1; // 129 bins (0..=8000 Hz)
pub const NUM_MEL_BANDS: usize = 16;
pub const NUM_MFCC: usize = 12;

/// Convert linear RMS amplitude (`0..=1`) to dBFS (clamped at `-96 dB`).
#[inline]
pub fn rms_to_db(rms: f32) -> f32 {
    if rms <= 1e-5 {
        -96.0
    } else {
        (20.0 * rms.log10()).clamp(-96.0, 0.0)
    }
}

/// Fast RMS + peak scan over a raw PCM hop (used for cheap pre-gate before FFT).
#[inline]
pub fn frame_rms_peak(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum_sq = 0.0f32;
    let mut peak = 0.0f32;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += s * s;
    }
    ((sum_sq / samples.len() as f32).sqrt(), peak)
}

/// Adaptive background noise floor tracker in dBFS.
///
/// Tracks room ambient / fan / HVAC noise smoothly while freezing adaptation during
/// active acoustic events so mouth clicks and hisses never inflate the noise floor.
#[derive(Debug, Clone)]
pub struct NoiseFloor {
    floor_db: f32,
    initialized: bool,
    warmup_frames: u32,
}

impl Default for NoiseFloor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseFloor {
    pub fn new() -> Self {
        Self {
            floor_db: -65.0,
            initialized: false,
            warmup_frames: 0,
        }
    }

    pub fn reset(&mut self) {
        self.floor_db = -65.0;
        self.initialized = false;
        self.warmup_frames = 0;
    }

    #[inline]
    pub fn floor_db(&self) -> f32 {
        self.floor_db
    }

    /// Update the ambient floor with the latest frame level.
    /// `in_event` freezes upward drift during short acoustic events so clicks/hisses don't
    /// inflate the floor; pass `in_event = false` when prolonged ambient noise requires recovery.
    pub fn update(&mut self, frame_db: f32, in_event: bool) -> f32 {
        let clamped = frame_db.clamp(-90.0, -5.0);
        if !self.initialized {
            self.floor_db = clamped;
            self.initialized = true;
            self.warmup_frames = 1;
            return self.floor_db;
        }

        if self.warmup_frames < 20 {
            self.warmup_frames += 1;
            // Fast convergence during the first 200 ms, favoring quieter frames.
            let alpha = if clamped < self.floor_db { 0.35 } else { 0.12 };
            self.floor_db += alpha * (clamped - self.floor_db);
            return self.floor_db;
        }

        if clamped < self.floor_db {
            // Drop quickly when room becomes quieter.
            self.floor_db += 0.08 * (clamped - self.floor_db);
        } else if !in_event {
            let excess = clamped - self.floor_db;
            if excess < 10.0 {
                // Smooth upward adaptation for steady fan / HVAC noise.
                self.floor_db += 0.015 * excess;
            } else {
                // Steady adaptation when room noise jumps (e.g. fan spins up) so the VAD gate recovers.
                self.floor_db += 0.020 * excess.min(24.0);
            }
        }
        self.floor_db = self.floor_db.clamp(-88.0, -15.0);
        self.floor_db
    }
}

/// Complete acoustic feature snapshot for one 10 ms frame (`256`-sample Hann window).
#[derive(Debug, Clone)]
pub struct FrameFeatures {
    pub rms: f32,
    pub db: f32,
    pub peak: f32,
    pub crest_factor: f32,
    pub zcr: f32,
    pub centroid_hz: f32,
    pub bandwidth_hz: f32,
    pub rolloff85_hz: f32,
    pub flatness: f32,
    pub tonality: f32,
    pub flux: f32,
    /// Energy distribution across `[<500 Hz, 500..1500 Hz, 1500..3500 Hz, 3500..8000 Hz]`.
    pub band_ratios: [f32; 4],
    pub log_mel: [f32; NUM_MEL_BANDS],
    /// Gain-invariant cepstral coefficients C1..=C12 (C0 omitted for volume invariance).
    pub mfcc: [f32; NUM_MFCC],
}

/// Precomputed Hann window, Mel filterbank, DCT-II matrix, and sliding window ring buffer.
pub struct FeatureExtractor {
    ring: [f32; FFT_SIZE],
    window: [f32; FFT_SIZE],
    mel_filters: Vec<Vec<(usize, f32)>>,
    dct_matrix: [[f32; NUM_MEL_BANDS]; NUM_MFCC],
    prev_mag: [f32; SPECTRUM_BINS],
    re: [f32; FFT_SIZE],
    im: [f32; FFT_SIZE],
}

impl Default for FeatureExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl FeatureExtractor {
    pub fn new() -> Self {
        let mut window = [0.0f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.5 - 0.5 * (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos();
        }

        let mel_filters = build_mel_filterbank(
            SAMPLE_RATE as f32,
            FFT_SIZE,
            NUM_MEL_BANDS,
            80.0,
            7_800.0,
        );

        // DCT-II matrix computing C1..=C12 (k = 1..=NUM_MFCC) from NUM_MEL_BANDS log-mel energies.
        let mut dct_matrix = [[0.0f32; NUM_MEL_BANDS]; NUM_MFCC];
        let scale = (2.0 / NUM_MEL_BANDS as f32).sqrt();
        for (row_idx, row) in dct_matrix.iter_mut().enumerate() {
            let k = (row_idx + 1) as f32;
            for (m, cell) in row.iter_mut().enumerate() {
                *cell = scale * (PI * k * (m as f32 + 0.5) / NUM_MEL_BANDS as f32).cos();
            }
        }

        Self {
            ring: [0.0; FFT_SIZE],
            window,
            mel_filters,
            dct_matrix,
            prev_mag: [0.0; SPECTRUM_BINS],
            re: [0.0; FFT_SIZE],
            im: [0.0; FFT_SIZE],
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.prev_mag.fill(0.0);
    }

    /// Push a `hop` slice (typically 160 samples = 10 ms) into the sliding 256-sample buffer.
    /// Cheap enough to run on every frame even while gated.
    pub fn push_samples(&mut self, hop: &[f32]) {
        let n = hop.len();
        if n == 0 {
            return;
        }
        if n >= FFT_SIZE {
            self.ring.copy_from_slice(&hop[n - FFT_SIZE..]);
        } else {
            self.ring.copy_within(n.., 0);
            self.ring[FFT_SIZE - n..].copy_from_slice(hop);
        }
    }

    /// Compute full spectral + Mel + MFCC features on the current 256-sample analysis window.
    /// Also accepts the most recent hop's `(rms, peak)` so crest factor reflects the exact hop.
    pub fn extract(&mut self, hop_rms: f32, hop_peak: f32) -> FrameFeatures {
        // Compute time-domain zero-crossing rate on the 256-sample buffer.
        let mut crossings = 0usize;
        let mut win_sum_sq = 0.0f32;
        let mut win_peak = 0.0f32;
        let mut prev = self.ring[0];
        for (i, &s) in self.ring.iter().enumerate() {
            if i > 0 && ((s >= 0.0) != (prev >= 0.0)) {
                crossings += 1;
            }
            prev = s;
            let a = s.abs();
            if a > win_peak {
                win_peak = a;
            }
            win_sum_sq += s * s;
            self.re[i] = s * self.window[i];
            self.im[i] = 0.0;
        }
        let zcr = crossings as f32 / (FFT_SIZE - 1) as f32;
        let win_rms = (win_sum_sq / FFT_SIZE as f32).sqrt();
        let rms = hop_rms.max(win_rms * 0.5);
        let peak = hop_peak.max(win_peak);
        let crest_factor = if rms > 1e-6 {
            (peak / rms).clamp(1.0, 20.0)
        } else {
            1.0
        };

        fft_radix2_in_place(&mut self.re, &mut self.im);

        let bin_hz = SAMPLE_RATE as f32 / FFT_SIZE as f32; // 62.5 Hz
        let mut power = [0.0f32; SPECTRUM_BINS];
        let mut mag = [0.0f32; SPECTRUM_BINS];
        let mut total_power = 0.0f32;
        let mut weighted_freq = 0.0f32;
        let mut log_power_sum = 0.0f32;
        let mut max_bin_power = 0.0f32;
        let mut flux = 0.0f32;
        let mut bands = [0.0f32; 4];

        // Skip DC bin 0 for spectral shape statistics so DC mic offset never skews features.
        for k in 1..SPECTRUM_BINS {
            let p = self.re[k] * self.re[k] + self.im[k] * self.im[k];
            let m = p.sqrt();
            power[k] = p;
            mag[k] = m;
            let f = k as f32 * bin_hz;

            total_power += p;
            weighted_freq += f * p;
            log_power_sum += (p + 1e-12).ln();
            if p > max_bin_power {
                max_bin_power = p;
            }
            let diff = m - self.prev_mag[k];
            if diff > 0.0 {
                flux += diff;
            }

            if f < 500.0 {
                bands[0] += p;
            } else if f < 1_500.0 {
                bands[1] += p;
            } else if f < 3_500.0 {
                bands[2] += p;
            } else {
                bands[3] += p;
            }
        }
        self.prev_mag.copy_from_slice(&mag);

        let inv_total = if total_power > 1e-12 {
            1.0 / total_power
        } else {
            0.0
        };
        let centroid_hz = weighted_freq * inv_total;

        let mut var_sum = 0.0f32;
        let mut accum = 0.0f32;
        let rolloff_target = 0.85 * total_power;
        let mut rolloff85_hz = 0.0f32;
        let mut found_rolloff = false;
        for k in 1..SPECTRUM_BINS {
            let p = power[k];
            let f = k as f32 * bin_hz;
            let df = f - centroid_hz;
            var_sum += df * df * p;
            accum += p;
            if !found_rolloff && accum >= rolloff_target {
                rolloff85_hz = f;
                found_rolloff = true;
            }
        }
        let bandwidth_hz = (var_sum * inv_total).max(0.0).sqrt();

        let n_bins = (SPECTRUM_BINS - 1) as f32;
        let arith_mean = total_power / n_bins;
        let geom_mean = (log_power_sum / n_bins).exp();
        let flatness = if arith_mean > 1e-12 {
            (geom_mean / arith_mean).clamp(0.0, 1.0)
        } else {
            1.0
        };

        // Normalized spectral tonality: fraction of power concentrated near the peak bin.
        let tonality = if total_power > 1e-12 {
            (max_bin_power / total_power).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let band_ratios = [
            bands[0] * inv_total,
            bands[1] * inv_total,
            bands[2] * inv_total,
            bands[3] * inv_total,
        ];

        // 16-band log-mel spectrum normalized by total frame power for exact gain invariance
        let mut log_mel = [0.0f32; NUM_MEL_BANDS];
        for (m, weights) in self.mel_filters.iter().enumerate() {
            let mut e = 0.0f32;
            for &(bin, w) in weights {
                e += power[bin] * w;
            }
            log_mel[m] = (e * inv_total + 1e-7).ln();
        }

        // 12 MFCCs (C1..=C12): subtracting DC offset C0 yields strong gain invariance!
        let mut mfcc = [0.0f32; NUM_MFCC];
        for (i, row) in self.dct_matrix.iter().enumerate() {
            let mut acc = 0.0f32;
            for m in 0..NUM_MEL_BANDS {
                acc += row[m] * log_mel[m];
            }
            mfcc[i] = acc;
        }

        FrameFeatures {
            rms,
            db: rms_to_db(hop_rms),
            peak,
            crest_factor,
            zcr,
            centroid_hz,
            bandwidth_hz,
            rolloff85_hz,
            flatness,
            tonality,
            flux,
            band_ratios,
            log_mel,
            mfcc,
        }
    }
}

#[inline]
fn hz_to_mel(hz: f32) -> f32 {
    2595.0 * (1.0 + hz / 700.0).log10()
}

#[inline]
fn mel_to_hz(mel: f32) -> f32 {
    700.0 * (10.0f32.powf(mel / 2595.0) - 1.0)
}

fn build_mel_filterbank(
    sample_rate: f32,
    fft_size: usize,
    num_bands: usize,
    min_hz: f32,
    max_hz: f32,
) -> Vec<Vec<(usize, f32)>> {
    let mel_min = hz_to_mel(min_hz);
    let mel_max = hz_to_mel(max_hz);
    let mut freqs = Vec::with_capacity(num_bands + 2);
    for i in 0..(num_bands + 2) {
        let mel = mel_min + (mel_max - mel_min) * (i as f32 / (num_bands + 1) as f32);
        freqs.push(mel_to_hz(mel));
    }

    let bin_hz = sample_rate / fft_size as f32;
    let max_bin = fft_size / 2;
    let mut filters = Vec::with_capacity(num_bands);

    for m in 0..num_bands {
        let f_left = freqs[m];
        let f_center = freqs[m + 1];
        let f_right = freqs[m + 2];
        let mut weights = Vec::new();
        for k in 1..=max_bin {
            let f = k as f32 * bin_hz;
            let w = if f >= f_left && f <= f_center && f_center > f_left {
                (f - f_left) / (f_center - f_left)
            } else if f > f_center && f <= f_right && f_right > f_center {
                (f_right - f) / (f_right - f_center)
            } else {
                0.0
            };
            if w > 0.0 {
                weights.push((k, w));
            }
        }
        // Guarantee even the lowest narrow Mel band touches its nearest FFT bin.
        if weights.is_empty() {
            let nearest = ((f_center / bin_hz).round() as usize).clamp(1, max_bin);
            weights.push((nearest, 1.0));
        }
        filters.push(weights);
    }
    filters
}

/// In-place iterative radix-2 Cooley-Tukey FFT (`len` must be a power of 2).
pub fn fft_radix2_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert_eq!(n, im.len());
    debug_assert!(n.is_power_of_two());

    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Butterfly stages
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = -2.0 * PI / len as f32;
        let w_len_re = ang.cos();
        let w_len_im = ang.sin();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * w_len_re - w_im * w_len_im;
                w_im = w_re * w_len_im + w_im * w_len_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_detects_exact_sine_frequency_and_high_tonality() {
        let mut ext = FeatureExtractor::new();
        let freq = 2_000.0f32; // bin 32 exact (32 * 62.5 = 2000 Hz)
        let samples: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (2.0 * PI * freq * i as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        ext.push_samples(&samples);
        let (rms, peak) = frame_rms_peak(&samples[FFT_SIZE - HOP_SAMPLES..]);
        let feat = ext.extract(rms, peak);

        assert!(
            (feat.centroid_hz - 2_000.0).abs() < 80.0,
            "centroid={}",
            feat.centroid_hz
        );
        assert!(feat.flatness < 0.05, "flatness={}", feat.flatness);
        assert!(feat.tonality > 0.45, "tonality={}", feat.tonality);
        assert!(feat.band_ratios[2] > 0.90, "bands={:?}", feat.band_ratios);
    }

    #[test]
    fn mfcc_is_gain_invariant_across_loud_and_soft_signals() {
        let make = |gain: f32| {
            let mut ext = FeatureExtractor::new();
            let samples: Vec<f32> = (0..FFT_SIZE)
                .map(|i| {
                    let t = i as f32 / SAMPLE_RATE as f32;
                    gain * ((2.0 * PI * 900.0 * t).sin() + 0.5 * (2.0 * PI * 2700.0 * t).sin())
                })
                .collect();
            ext.push_samples(&samples);
            let (rms, peak) = frame_rms_peak(&samples);
            ext.extract(rms, peak)
        };
        let soft = make(0.08);
        let loud = make(0.64);
        let max_diff = soft
            .mfcc
            .iter()
            .zip(loud.mfcc.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 0.05, "MFCCs should be gain-invariant, diff={max_diff}");
    }

    #[test]
    fn noise_floor_tracks_steady_background_without_spiking_on_events() {
        let mut nf = NoiseFloor::new();
        for _ in 0..40 {
            nf.update(-55.0, false);
        }
        assert!((nf.floor_db() - (-55.0)).abs() < 1.0);
        // Active event must not inflate the noise floor.
        for _ in 0..10 {
            nf.update(-18.0, true);
        }
        assert!((nf.floor_db() - (-55.0)).abs() < 1.0);
    }
}
