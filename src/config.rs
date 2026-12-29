//! Configuration loader (`~/.config/holos/config.toml`, with seamless fallback to
//! `~/.config/xreal-sense/config.toml`) and live dotted-key mutation.

use crate::acoustic::{AcousticConfig, AcousticMode};
use crate::discovery::DEFAULT_IMU_PORT;
use crate::fusion::FusionConfig;
use crate::hands::{HandsConfig, HandsMode};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub daemon: DaemonConfig,
    pub fusion: FusionSettings,
    pub worn: WornConfig,
    pub actions: ActionsConfig,
    pub idle: IdleConfig,
    pub audio: AudioConfig,
    pub glasses_control: GlassesControlConfig,
    pub parallax: ParallaxConfig,
    pub hands: HandsConfig,
    pub acoustic: AcousticConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ParallaxConfig {
    /// Enable the GPU head-tracked 3D parallax background layer (`holos-parallax` / `xreal-parallax`).
    pub enabled: bool,
    /// Visual style: "wallpaper", "wallpaper_grid", "void_stars", or "cyber_grid".
    pub style: String,
    /// Head-tracking mode: "spring" (drift-free elastic return) or "anchor" (relative yaw/pitch).
    pub tracking: String,
    /// Parallax depth multiplier (0.2..=2.0).
    pub strength: f64,
    /// Draw live head-parallaxed cast drop-shadows beneath Hyprland tiled/floating windows.
    pub tile_shadows: bool,
    /// Opt-in subtle Hyprland gaps/rounding/inactive-translucency boost while parallax is active.
    pub floating_glass: bool,
    /// Invert parallax direction ("window into world" vs "floating canvas").
    pub invert: bool,
    /// Subtle continuous animation (forward horizon glide, cosmic star drift, ambient dust).
    pub animate: bool,
    /// Animation speed multiplier (0.1..=2.0, default 0.5 = calm glide).
    pub animation_speed: f64,
}

impl Default for ParallaxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            style: "wallpaper".to_string(),
            tracking: "spring".to_string(),
            strength: 1.0,
            tile_shadows: true,
            floating_glass: false,
            invert: false,
            animate: true,
            animation_speed: 0.5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GlassesControlConfig {
    /// Allow safe, allowlisted display/optics/power control writes to connected AR glasses.
    pub enabled: bool,
}

impl Default for GlassesControlConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Unix socket path. Defaults to `$XDG_RUNTIME_DIR/holos.sock`.
    pub socket_path: Option<PathBuf>,
    /// TCP port on XREAL X1 glasses for the IMU stream (default 52998).
    pub imu_port: u16,
    /// Default state publish frequency to streaming socket subscribers (Hz).
    pub publish_hz: f64,
    /// TCP read stall timeout (seconds) before treating the stream as disconnected.
    pub read_timeout_secs: f64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: None,
            imu_port: DEFAULT_IMU_PORT,
            publish_hz: 30.0,
            read_timeout_secs: 2.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FusionSettings {
    pub beta: f64,
    pub mount_pitch_deg: f64,
    pub initial_cal_samples: usize,
    pub zupt_std_threshold: f64,
}

impl Default for FusionSettings {
    fn default() -> Self {
        let d = FusionConfig::default();
        Self {
            beta: d.beta,
            mount_pitch_deg: d.mount_pitch_deg,
            initial_cal_samples: d.initial_cal_samples,
            zupt_std_threshold: d.zupt_std_threshold,
        }
    }
}

impl From<&FusionSettings> for FusionConfig {
    fn from(s: &FusionSettings) -> Self {
        Self {
            beta: s.beta,
            mount_pitch_deg: s.mount_pitch_deg,
            initial_cal_samples: s.initial_cal_samples,
            zupt_std_threshold: s.zupt_std_threshold,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WornConfig {
    pub enabled: bool,
    pub off_delay_secs: f64,
    pub upside_down_off_delay_secs: f64,
    pub on_delay_secs: f64,
    pub initial_decide_secs: f64,
    pub still_gyro_rms: f64,
    pub move_gyro_rms: f64,
    pub still_accel_std: f64,
    pub still_angle_excursion_deg: f64,
    pub move_angle_excursion_deg: f64,
}

impl Default for WornConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            off_delay_secs: 5.0,
            upside_down_off_delay_secs: 2.5,
            on_delay_secs: 0.6,
            initial_decide_secs: 1.5,
            still_gyro_rms: 0.0022,
            move_gyro_rms: 0.030,
            still_accel_std: 0.045,
            still_angle_excursion_deg: 0.18,
            move_angle_excursion_deg: 1.2,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionsConfig {
    pub on_take_off: TakeOffActions,
    pub on_put_on: PutOnActions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TakeOffActions {
    pub lock_screen: bool,
    pub pause_media: bool,
    pub laptop_screen_on: bool,
    pub lock_command: Vec<String>,
    pub laptop_on_command: Vec<String>,
}

impl Default for TakeOffActions {
    fn default() -> Self {
        Self {
            lock_screen: true,
            pause_media: true,
            laptop_screen_on: true,
            lock_command: vec!["omarchy".into(), "system".into(), "lock".into()],
            laptop_on_command: vec!["holos-display".into(), "laptop".into(), "on".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PutOnActions {
    pub laptop_screen_off_if_auto: bool,
    pub laptop_off_command: Vec<String>,
}

impl Default for PutOnActions {
    fn default() -> Self {
        Self {
            laptop_screen_off_if_auto: true,
            laptop_off_command: vec!["holos-display".into(), "laptop".into(), "off".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IdleConfig {
    pub inhibit_while_worn: bool,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            inhibit_while_worn: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Automatically route audio to AR glasses speakers on put-on and back to laptop speakers
    /// on take-off/unplug. Never overrides Bluetooth, AirPlay, wired headphones, or external USB DACs.
    pub follow_me: bool,
    /// Also route default microphone input to the glasses when worn (default: false, keep laptop mic).
    pub switch_mic: bool,
    /// Case-insensitive substring(s), pipe-separated, matching AR glasses PipeWire sink/source names.
    #[serde(alias = "glasses_sink_match")]
    pub xreal_sink_match: String,
    /// Fallback internal laptop speaker sink name when restoring on take-off/unplug.
    pub laptop_sink: String,
    /// Fallback internal laptop mic source name when `switch_mic = true`.
    pub laptop_source: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            follow_me: true,
            switch_mic: false,
            xreal_sink_match: "XREAL|VITURE|Rokid|RayNeo".to_string(),
            laptop_sink: "audio_effect.j316-convolver".to_string(),
            laptop_source: "omarchy_asahi_mic".to_string(),
        }
    }
}

fn config_root() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config")
}

impl AppConfig {
    pub fn default_config_path() -> PathBuf {
        config_root().join("holos").join("config.toml")
    }

    pub fn legacy_config_path() -> PathBuf {
        config_root().join("xreal-sense").join("config.toml")
    }

    pub fn default_socket_path() -> PathBuf {
        if let Ok(rt) = env::var("XDG_RUNTIME_DIR") {
            if !rt.is_empty() {
                return PathBuf::from(rt).join("holos.sock");
            }
        }
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/holos-{uid}.sock"))
    }

    pub fn legacy_socket_path() -> PathBuf {
        if let Ok(rt) = env::var("XDG_RUNTIME_DIR") {
            if !rt.is_empty() {
                return PathBuf::from(rt).join("xreal-sense.sock");
            }
        }
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/xreal-sense-{uid}.sock"))
    }

    pub fn resolved_socket_path(&self) -> PathBuf {
        self.daemon
            .socket_path
            .clone()
            .unwrap_or_else(Self::default_socket_path)
    }

    /// Load configuration from `path` if provided, else `~/.config/holos/config.toml`
    /// (falling back to `~/.config/xreal-sense/config.toml` if not yet migrated).
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, String> {
        let path = if let Some(p) = explicit_path {
            p.to_path_buf()
        } else {
            let primary = Self::default_config_path();
            if primary.exists() {
                primary
            } else {
                let legacy = Self::legacy_config_path();
                if legacy.exists() { legacy } else { primary }
            }
        };

        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<AppConfig>(&text)
                .map_err(|e| format!("Failed to parse {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit_path.is_none() => {
                Ok(Self::default())
            }
            Err(e) => Err(format!("Failed to read {}: {e}", path.display())),
        }
    }

    /// Persist configuration atomically to `path`.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize config: {e}"))?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body).map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| format!("Failed to replace {}: {e}", path.display()))?;
        Ok(())
    }

    /// Update a single dotted key (used by `holos config set <key> <value>` and UIs).
    pub fn set_key(&mut self, key: &str, value: &str) -> Result<(), String> {
        let parse_bool = |v: &str| -> Result<bool, String> {
            match v.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "on" | "yes" => Ok(true),
                "false" | "0" | "off" | "no" => Ok(false),
                _ => Err(format!("invalid boolean '{v}'")),
            }
        };
        let parse_f64 = |v: &str| -> Result<f64, String> {
            v.trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid number '{v}'"))
        };
        let parse_u64 = |v: &str| -> Result<u64, String> {
            v.trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid integer '{v}'"))
        };

        match key {
            "worn.enabled" => self.worn.enabled = parse_bool(value)?,
            "worn.off_delay_secs" => self.worn.off_delay_secs = parse_f64(value)?.clamp(1.0, 120.0),
            "worn.on_delay_secs" => self.worn.on_delay_secs = parse_f64(value)?.clamp(0.1, 10.0),
            "worn.still_gyro_rms" => self.worn.still_gyro_rms = parse_f64(value)?.clamp(0.0005, 0.05),
            "worn.move_gyro_rms" => self.worn.move_gyro_rms = parse_f64(value)?.clamp(0.005, 0.5),
            "worn.preset" => match value.trim().to_ascii_lowercase().as_str() {
                "strict" => {
                    self.worn.still_gyro_rms = 0.0014;
                    self.worn.still_accel_std = 0.038;
                    self.worn.still_angle_excursion_deg = 0.12;
                }
                "normal" => {
                    self.worn.still_gyro_rms = 0.0022;
                    self.worn.still_accel_std = 0.045;
                    self.worn.still_angle_excursion_deg = 0.18;
                }
                "reclined" => {
                    self.worn.still_gyro_rms = 0.0016;
                    self.worn.still_accel_std = 0.040;
                    self.worn.still_angle_excursion_deg = 0.14;
                    self.worn.off_delay_secs = 8.0;
                }
                _ => return Err("worn.preset must be strict, normal, or reclined".into()),
            },
            "actions.on_take_off.lock_screen" => {
                self.actions.on_take_off.lock_screen = parse_bool(value)?
            }
            "actions.on_take_off.pause_media" => {
                self.actions.on_take_off.pause_media = parse_bool(value)?
            }
            "actions.on_take_off.laptop_screen_on" => {
                self.actions.on_take_off.laptop_screen_on = parse_bool(value)?
            }
            "actions.on_put_on.laptop_screen_off_if_auto" => {
                self.actions.on_put_on.laptop_screen_off_if_auto = parse_bool(value)?
            }
            "idle.inhibit_while_worn" => self.idle.inhibit_while_worn = parse_bool(value)?,
            "audio.follow_me" => self.audio.follow_me = parse_bool(value)?,
            "audio.switch_mic" => self.audio.switch_mic = parse_bool(value)?,
            "glasses_control.enabled" => self.glasses_control.enabled = parse_bool(value)?,
            "parallax.enabled" => self.parallax.enabled = parse_bool(value)?,
            "parallax.style" => {
                let s = value.trim().to_ascii_lowercase();
                match s.as_str() {
                    "wallpaper" | "wallpaper_grid" | "void_stars" | "cyber_grid" => {
                        self.parallax.style = s;
                    }
                    _ => {
                        return Err(
                            "parallax.style must be wallpaper, wallpaper_grid, void_stars, or cyber_grid"
                                .into(),
                        );
                    }
                }
            }
            "parallax.tracking" => {
                let t = value.trim().to_ascii_lowercase();
                match t.as_str() {
                    "spring" | "anchor" => self.parallax.tracking = t,
                    _ => return Err("parallax.tracking must be spring or anchor".into()),
                }
            }
            "parallax.strength" => self.parallax.strength = parse_f64(value)?.clamp(0.2, 2.0),
            "parallax.tile_shadows" => self.parallax.tile_shadows = parse_bool(value)?,
            "parallax.floating_glass" => self.parallax.floating_glass = parse_bool(value)?,
            "parallax.invert" => self.parallax.invert = parse_bool(value)?,
            "parallax.animate" => self.parallax.animate = parse_bool(value)?,
            "parallax.animation_speed" => {
                self.parallax.animation_speed = parse_f64(value)?.clamp(0.1, 2.0)
            }
            // Hand-tracking & gesture keys
            "hands.enabled" => self.hands.enabled = parse_bool(value)?,
            "hands.mode" => {
                self.hands.mode = HandsMode::parse_str(value).ok_or_else(|| {
                    "hands.mode must be desktop, spatial, or passthrough".to_string()
                })?;
            }
            "hands.camera_device" => self.hands.camera_device = value.trim().to_string(),
            "hands.target_fps" => self.hands.target_fps = (parse_u64(value)? as u32).clamp(5, 60),
            "hands.idle_fps" => self.hands.idle_fps = (parse_u64(value)? as u32).clamp(1, 30),
            "hands.idle_sleep_secs" => {
                self.hands.idle_sleep_secs = parse_f64(value)?.clamp(5.0, 300.0)
            }
            "hands.pinch_engage_ratio" => {
                self.hands.pinch_engage_ratio = parse_f64(value)?.clamp(0.20, 0.70)
            }
            "hands.pinch_release_ratio" => {
                self.hands.pinch_release_ratio = parse_f64(value)?.clamp(0.45, 1.10)
            }
            "hands.pinch_dwell_ms" => {
                self.hands.pinch_dwell_ms = parse_u64(value)?.clamp(20, 400)
            }
            "hands.swipe_threshold" => {
                self.hands.swipe_threshold = parse_f64(value)?.clamp(0.35, 2.0)
            }
            "hands.cooldown_ms" => self.hands.cooldown_ms = parse_u64(value)?.clamp(150, 2000),
            "hands.dial_step_deg" => {
                self.hands.dial_step_deg = parse_f64(value)?.clamp(4.0, 45.0)
            }
            "hands.palm_hold_ms" => self.hands.palm_hold_ms = parse_u64(value)?.clamp(250, 2000),
            "hands.point_dwell_ms" => {
                self.hands.point_dwell_ms = parse_u64(value)?.clamp(250, 2000)
            }
            "hands.keyboard_guard_y" => {
                self.hands.keyboard_guard_y = parse_f64(value)?.clamp(0.50, 1.0)
            }
            "hands.desktop_bindings.wrist_dial" => {
                let v = value.trim().to_ascii_lowercase();
                match v.as_str() {
                    "auto" | "volume" | "brightness" | "none" | "off" => {
                        self.hands.desktop_bindings.wrist_dial = v;
                    }
                    _ => {
                        return Err(
                            "hands.desktop_bindings.wrist_dial must be auto, volume, brightness, or none"
                                .into(),
                        );
                    }
                }
            }
            // Acoustic trigger engine keys
            "acoustic.enabled" => self.acoustic.enabled = parse_bool(value)?,
            "acoustic.mode" => {
                self.acoustic.mode = AcousticMode::parse_str(value).ok_or_else(|| {
                    "acoustic.mode must be desktop, spatial, or passthrough".to_string()
                })?;
            }
            "acoustic.device" => self.acoustic.device = value.trim().to_string(),
            "acoustic.vad_snr_db" => self.acoustic.vad_snr_db = parse_f64(value)?.clamp(4.0, 30.0),
            "acoustic.min_db" => self.acoustic.min_db = parse_f64(value)?.clamp(-80.0, -15.0),
            "acoustic.confidence_threshold" => {
                self.acoustic.confidence_threshold = parse_f64(value)?.clamp(0.30, 0.95)
            }
            "acoustic.cooldown_ms" => {
                self.acoustic.cooldown_ms = parse_u64(value)?.clamp(60, 2000)
            }
            "acoustic.double_click_window_ms" => {
                self.acoustic.double_click_window_ms = parse_u64(value)?.clamp(160, 750)
            }
            "acoustic.double_click_defer_single" => {
                self.acoustic.double_click_defer_single = parse_bool(value)?
            }
            "acoustic.hold_onset_ms" => {
                self.acoustic.hold_onset_ms = parse_u64(value)?.clamp(40, 400)
            }
            "acoustic.hold_release_ms" => {
                self.acoustic.hold_release_ms = parse_u64(value)?.clamp(30, 300)
            }
            "acoustic.typing_guard" => self.acoustic.typing_guard = parse_bool(value)?,
            "acoustic.speech_guard" => self.acoustic.speech_guard = parse_bool(value)?,
            "acoustic.builtin_detectors" => self.acoustic.builtin_detectors = parse_bool(value)?,
            "acoustic.preset.double_click" => match value.trim().to_ascii_lowercase().as_str() {
                "next" | "workspace_next" => {
                    self.acoustic.desktop_bindings.double_click = vec![
                        "hyprctl".into(),
                        "dispatch".into(),
                        "hl.dsp.focus({ workspace = \"m+1\" })".into(),
                    ];
                }
                "former" | "previous_per_monitor" | "toggle" => {
                    self.acoustic.desktop_bindings.double_click = vec![
                        "hyprctl".into(),
                        "dispatch".into(),
                        "hl.dsp.focus({ workspace = \"previous_per_monitor\" })".into(),
                    ];
                }
                "prev" | "workspace_prev" => {
                    self.acoustic.desktop_bindings.double_click = vec![
                        "hyprctl".into(),
                        "dispatch".into(),
                        "hl.dsp.focus({ workspace = \"m-1\" })".into(),
                    ];
                }
                "off" | "none" => {
                    self.acoustic.desktop_bindings.double_click.clear();
                }
                _ => {
                    return Err(
                        "acoustic.preset.double_click must be next, former, prev, or off".into(),
                    );
                }
            },
            "acoustic.preset.pop" => match value.trim().to_ascii_lowercase().as_str() {
                "pause" | "media_pause" => {
                    self.acoustic.desktop_bindings.pop = vec![
                        "omarchy-shell".into(),
                        "-q".into(),
                        "media".into(),
                        "pause".into(),
                    ];
                }
                "play_pause" | "playpause" => {
                    self.acoustic.desktop_bindings.pop = vec![
                        "omarchy-shell".into(),
                        "-q".into(),
                        "media".into(),
                        "playPause".into(),
                    ];
                }
                "scratchpad" => {
                    self.acoustic.desktop_bindings.pop = vec![
                        "hyprctl".into(),
                        "dispatch".into(),
                        "hl.dsp.workspace.toggle_special(\"scratchpad\")".into(),
                    ];
                }
                "off" | "none" => {
                    self.acoustic.desktop_bindings.pop.clear();
                }
                _ => {
                    return Err(
                        "acoustic.preset.pop must be pause, play_pause, scratchpad, or off".into(),
                    );
                }
            },
            other => return Err(format!("unknown config key '{other}'")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_toml_with_defaults() {
        let raw = r#"
[worn]
off_delay_secs = 8.0

[actions.on_take_off]
lock_screen = false
"#;
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.worn.off_delay_secs, 8.0);
        assert_eq!(cfg.worn.on_delay_secs, 0.6);
        assert!(!cfg.actions.on_take_off.lock_screen);
        assert!(cfg.actions.on_take_off.pause_media);
        assert!(cfg.actions.on_take_off.laptop_screen_on);
        assert!(cfg.actions.on_put_on.laptop_screen_off_if_auto);
        assert!(cfg.idle.inhibit_while_worn);
        assert!(cfg.audio.follow_me);
        assert!(!cfg.audio.switch_mic);
        assert!(!cfg.parallax.enabled);
        assert!(!cfg.hands.enabled);
        assert_eq!(cfg.hands.mode, HandsMode::Desktop);
        assert!(!cfg.acoustic.enabled);
        assert_eq!(cfg.acoustic.mode, AcousticMode::Desktop);
        assert!(cfg.acoustic.typing_guard);
        assert!(cfg.acoustic.speech_guard);
    }

    #[test]
    fn validates_hands_and_parallax_config_keys() {
        let mut cfg = AppConfig::default();
        cfg.set_key("hands.enabled", "true").unwrap();
        cfg.set_key("hands.mode", "spatial").unwrap();
        cfg.set_key("hands.keyboard_guard_y", "0.82").unwrap();
        cfg.set_key("hands.desktop_bindings.wrist_dial", "volume")
            .unwrap();
        assert!(cfg.hands.enabled);
        assert_eq!(cfg.hands.mode, HandsMode::Spatial);
        assert!((cfg.hands.keyboard_guard_y - 0.82).abs() < 1e-6);
        assert_eq!(cfg.hands.desktop_bindings.wrist_dial, "volume");
        assert!(cfg.set_key("hands.mode", "invalid").is_err());

        cfg.set_key("acoustic.enabled", "true").unwrap();
        cfg.set_key("acoustic.mode", "spatial").unwrap();
        cfg.set_key("acoustic.vad_snr_db", "14.5").unwrap();
        cfg.set_key("acoustic.typing_guard", "false").unwrap();
        assert!(cfg.acoustic.enabled);
        assert_eq!(cfg.acoustic.mode, AcousticMode::Spatial);
        assert!((cfg.acoustic.vad_snr_db - 14.5).abs() < 1e-6);
        assert!(!cfg.acoustic.typing_guard);
        assert!(cfg.set_key("acoustic.mode", "bogus").is_err());

        cfg.set_key("acoustic.preset.double_click", "former").unwrap();
        assert_eq!(
            cfg.acoustic.desktop_bindings.double_click,
            vec![
                "hyprctl",
                "dispatch",
                "hl.dsp.focus({ workspace = \"previous_per_monitor\" })"
            ]
        );
        cfg.set_key("acoustic.preset.pop", "play_pause").unwrap();
        assert_eq!(
            cfg.acoustic.desktop_bindings.pop,
            vec!["omarchy-shell", "-q", "media", "playPause"]
        );
        cfg.set_key("acoustic.preset.pop", "off").unwrap();
        assert!(cfg.acoustic.desktop_bindings.pop.is_empty());
    }
}
