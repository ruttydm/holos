//! Interactive terminal calibration wizard (`holos acoustic train <sound>`) and
//! standalone local VU / trigger meter (`holos acoustic test --local`).
//!
//! Privacy-first: only compact 24-dim `SoundSignature` feature vectors are persisted
//! to `~/.local/share/holos/acoustic/profile.json` — raw audio is discarded immediately.

use crate::acoustic::AcousticConfig;
use crate::acoustic::capture::AudioCapture;
use crate::acoustic::dsp::{HOP_SAMPLES, SAMPLE_RATE};
use crate::acoustic::engine::{AcousticEngine, AcousticEvent};
use crate::acoustic::profile::{
    AcousticProfile, SoundSignature, is_negative_class, sanitize_sound_name,
};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Render a 28-column ASCII VU bar (`-64 dB .. 0 dB`) with a marker at `floor_db`.
pub fn render_vu_bar(level_db: f32, floor_db: f32, gate_open: bool) -> String {
    const WIDTH: usize = 28;
    let map_col = |db: f32| -> usize {
        let norm = ((db + 64.0) / 64.0).clamp(0.0, 1.0);
        ((norm * WIDTH as f32).round() as usize).min(WIDTH)
    };
    let lvl = map_col(level_db);
    let flr = map_col(floor_db).min(WIDTH.saturating_sub(1));
    let fill_ch = if gate_open { '#' } else { '=' };

    let mut bar = String::with_capacity(WIDTH + 2);
    bar.push('[');
    for i in 0..WIDTH {
        if i == flr {
            bar.push('|');
        } else if i < lvl {
            bar.push(fill_ch);
        } else {
            bar.push('.');
        }
    }
    bar.push(']');
    bar
}

#[derive(Debug, Clone)]
pub struct TrainOptions {
    pub sound: String,
    pub samples: usize,
    pub sustained: Option<bool>,
    pub device: Option<String>,
    pub append: bool,
    pub clear: bool,
}

#[derive(Debug, Clone)]
pub struct TrainSummary {
    pub sound: String,
    pub negative: bool,
    pub sustained: bool,
    pub samples_collected: usize,
    pub total_samples: usize,
    pub consistency_pct: u32,
    pub source: String,
    pub profile_path: std::path::PathBuf,
}

/// Run interactive calibration for one sound class and save to `~/.local/share/holos/acoustic/profile.json`.
pub fn run_train_wizard(
    opts: &TrainOptions,
    cfg: &AcousticConfig,
    stop_flag: Arc<AtomicBool>,
) -> Result<TrainSummary, String> {
    let sound = sanitize_sound_name(&opts.sound);
    if sound.is_empty() {
        return Err("sound name must contain at least one letter or digit".into());
    }

    let profile_path = AcousticProfile::default_path();
    let mut profile = AcousticProfile::load(&profile_path)?;

    if opts.clear {
        profile.classes.remove(&sound);
        profile.save(&profile_path)?;
        return Ok(TrainSummary {
            sound: sound.clone(),
            negative: is_negative_class(&sound),
            sustained: false,
            samples_collected: 0,
            total_samples: 0,
            consistency_pct: 100,
            source: "cleared".into(),
            profile_path,
        });
    }

    let sustained = opts
        .sustained
        .unwrap_or_else(|| matches!(sound.as_str(), "hiss" | "whistle" | "hum" | "shh" | "tss"));
    let negative = is_negative_class(&sound);
    let target = opts.samples.clamp(3, 40);

    let dev_override = opts
        .device
        .as_deref()
        .or(Some(cfg.device.as_str()));
    let mut cap = AudioCapture::open(dev_override)?;

    let mut train_cfg = cfg.clone();
    // Slightly gentler VAD threshold during guided calibration so soft sounds are captured cleanly.
    train_cfg.vad_snr_db = train_cfg.vad_snr_db.min(10.0);

    let mut engine = AcousticEngine::new(train_cfg, AcousticProfile::default());
    engine.set_training_mode_kind(true, sustained);

    println!(
        "Holos Acoustic Calibration — `{sound}` ({}{})",
        if negative { "negative/reject class" } else { "trigger" },
        if sustained { ", sustained hold" } else { ", discrete" }
    );
    println!(
        "Source: {} ({}) · 16 kHz mono · zero raw audio saved",
        cap.source_label, cap.backend_name
    );
    println!();
    print!("Measuring room noise floor (stay quiet for 1 s)...");
    let _ = io::stdout().flush();

    let mut hop = [0.0f32; HOP_SAMPLES];
    let mut sim_ts = 0u64;
    let warmup_hops = SAMPLE_RATE as usize / HOP_SAMPLES; // 1.0 second
    for _ in 0..warmup_hops {
        if stop_flag.load(Ordering::Relaxed) {
            println!("\nAborted.");
            return Err("Calibration cancelled".into());
        }
        cap.read_hop(&mut hop)?;
        engine.process_hop(&hop, sim_ts);
        sim_ts += 10;
    }

    println!(" {:.1} dBFS", engine.noise_floor_db());
    if negative {
        println!(
            "Make {target} examples of `{sound}` to REJECT (e.g. type keys / tap desk). Ctrl+C to finish early."
        );
    } else if sustained {
        println!(
            "Make {target} brief bursts (~150-250 ms) of `{sound}` with a short pause between each. Ctrl+C to finish early."
        );
    } else {
        println!(
            "Make `{sound}` {target} times with a brief pause (~0.4 s) between each. Ctrl+C to finish early."
        );
    }
    println!();

    let mut collected: Vec<SoundSignature> = Vec::with_capacity(target);
    let mut last_capture_at = Instant::now() - Duration::from_secs(1);
    let mut last_ui_draw = Instant::now() - Duration::from_secs(1);

    while collected.len() < target && !stop_flag.load(Ordering::Relaxed) {
        cap.read_hop(&mut hop)?;
        let step = engine.process_hop(&hop, sim_ts);
        sim_ts += 10;

        if last_ui_draw.elapsed() >= Duration::from_millis(50) {
            last_ui_draw = Instant::now();
            let bar = render_vu_bar(step.level_db, step.noise_floor_db, step.gate_open);
            print!(
                "\r{bar} {:5.1} dB (floor {:5.1}) | {}/{}   ",
                step.level_db,
                step.noise_floor_db,
                collected.len(),
                target
            );
            let _ = io::stdout().flush();
        }

        if let Some(sig) = step.captured_signature {
            let min_gap = if negative {
                Duration::from_millis(140)
            } else {
                Duration::from_millis(260)
            };
            if last_capture_at.elapsed() < min_gap {
                continue;
            }
            // Quality gate: ignore tiny glitches (< 10 ms or faint rustles) and clipped bangs.
            let min_snr = if negative { 8.0 } else { 12.0 };
            if sig.duration_ms < 10 || sig.peak_snr_db < min_snr {
                continue;
            }
            if sig.max_peak >= 0.985 {
                println!(
                    "\r  ! skipped clipped sample (peak {:.2}) — make `{sound}` slightly softer       ",
                    sig.max_peak
                );
                last_capture_at = Instant::now();
                continue;
            }
            if !sustained && !negative && sig.duration_ms > 120 {
                println!(
                    "\r  ! skipped long sound ({} ms) — keep `{sound}` crisp (< 120 ms)          ",
                    sig.duration_ms
                );
                last_capture_at = Instant::now();
                continue;
            }
            if sustained && sig.duration_ms < 60 {
                println!(
                    "\r  ! skipped too-short sample ({} ms) — hold `{sound}` for ~150 ms       ",
                    sig.duration_ms
                );
                last_capture_at = Instant::now();
                continue;
            }

            last_capture_at = Instant::now();
            let idx = collected.len() + 1;
            println!(
                "\r  + #{idx:>2}/{target}  dur={:>3} ms  centroid={:>4.0} Hz  crest={:>3.1}  snr=+{:>4.1} dB          ",
                sig.duration_ms, sig.centroid_hz, sig.crest_factor, sig.peak_snr_db
            );
            collected.push(sig);
        }
    }

    println!();
    if collected.len() < 3 {
        return Err(format!(
            "Only captured {} sample(s); need at least 3 to save `{sound}`",
            collected.len()
        ));
    }

    let now_ms = crate::ipc::now_unix_ms();
    let canonical = profile.upsert_samples(
        &sound,
        sustained,
        collected.clone(),
        opts.append,
        Some(cap.source_label.clone()),
        now_ms,
    )?;
    profile.save(&profile_path)?;

    let cls = &profile.classes[&canonical];
    let consistency_pct = (cls.consistency_score() * 100.0).round() as u32;

    Ok(TrainSummary {
        sound: canonical,
        negative,
        sustained,
        samples_collected: collected.len(),
        total_samples: cls.samples.len(),
        consistency_pct,
        source: cap.source_label.clone(),
        profile_path,
    })
}

/// Standalone local terminal VU & live trigger diagnostic loop (`holos acoustic test --local`).
pub fn run_local_meter(
    cfg: &AcousticConfig,
    device: Option<&str>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let dev = device.or(Some(cfg.device.as_str()));
    let mut cap = AudioCapture::open(dev)?;
    let profile = AcousticProfile::load_default();
    let trained = profile.positive_sound_names();
    let mut engine = AcousticEngine::new(cfg.clone(), profile);

    println!(
        "Holos Acoustic Live Meter (local) — source={} ({})",
        cap.source_label, cap.backend_name
    );
    println!(
        "Trained sounds: {} | typing_guard={} | speech_guard={} | Ctrl+C to exit",
        if trained.is_empty() {
            "none (using built-in click/pop/hiss/whistle)".into()
        } else {
            trained.join(", ")
        },
        cfg.typing_guard,
        cfg.speech_guard
    );

    let mut hop = [0.0f32; HOP_SAMPLES];
    let mut last_draw = Instant::now() - Duration::from_secs(1);

    while !stop_flag.load(Ordering::Relaxed) {
        cap.read_hop(&mut hop)?;
        let ts_ms = crate::ipc::now_unix_ms();
        let step = engine.process_hop(&hop, ts_ms);

        for evt in &step.events {
            match evt {
                AcousticEvent::Trigger {
                    sound,
                    confidence,
                    latency_ms,
                    ..
                } => {
                    println!(
                        "\r[trigger] {:<14} conf={:>3.0}%  latency={:>2} ms                                        ",
                        sound,
                        confidence * 100.0,
                        latency_ms
                    );
                }
                AcousticEvent::HoldStart {
                    sound,
                    confidence,
                    latency_ms,
                    ..
                } => {
                    println!(
                        "\r[hold+]   {:<14} conf={:>3.0}%  onset={:>3} ms                                        ",
                        sound,
                        confidence * 100.0,
                        latency_ms
                    );
                }
                AcousticEvent::HoldEnd {
                    sound, duration_ms, ..
                } => {
                    println!(
                        "\r[hold-]   {:<14} held={:>4} ms                                                        ",
                        sound, duration_ms
                    );
                }
            }
        }

        if last_draw.elapsed() >= Duration::from_millis(40) {
            last_draw = Instant::now();
            let bar = render_vu_bar(step.level_db, step.noise_floor_db, step.gate_open);
            let hold_tag = step
                .active_hold
                .as_deref()
                .map(|h| format!(" HOLD:{h}({}ms)", step.hold_duration_ms))
                .unwrap_or_default();
            let guard_tag = step
                .suppressed_reason
                .as_deref()
                .map(|g| format!(" [{g}]"))
                .unwrap_or_default();
            print!(
                "\r{bar} {:5.1} dB | floor {:5.1} | snr {:+5.1} | {:4.0}Hz{hold_tag}{guard_tag}      ",
                step.level_db, step.noise_floor_db, step.snr_db, step.centroid_hz
            );
            let _ = io::stdout().flush();
        }
    }
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_vu_bar_with_floor_marker() {
        let bar = render_vu_bar(-20.0, -50.0, true);
        assert!(bar.starts_with('[') && bar.ends_with(']'));
        assert!(bar.contains('|'));
        assert!(bar.contains('#'));
    }
}
