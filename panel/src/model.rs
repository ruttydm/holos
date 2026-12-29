//! What the panel knows, as `holos`, `holos-display` and the daemon's socket report it.
//!
//! Everything a source may leave out is an `Option`: the panel shows a gap for what it doesn't
//! know instead of a made-up default.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

/// `holos glasses status`: the settings held by the glasses themselves.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Glasses {
    pub connected: bool,
    pub product_name: Option<String>,
    pub serial_id: Option<String>,
    pub hw_version: Option<String>,
    pub sw_version: Option<String>,
    pub system_version: Option<String>,
    pub dsp_version: Option<String>,
    pub brightness: Option<u32>,
    pub brightness_levels: Option<u32>,
    pub dimmer: Option<String>,
    pub dimmer_raw: Option<u32>,
    pub color_temp: Option<u32>,
    pub color_temp_levels: Option<u32>,
    /// How large the screen hangs and how far away. Firmware that can't change it says nothing.
    pub screen_size_pct: Option<u32>,
    pub screen_size_min_pct: Option<u32>,
    pub screen_size_max_pct: Option<u32>,
    pub screen_distance_m: Option<f64>,
    pub screen_distance_min_m: Option<f64>,
    pub screen_distance_max_m: Option<f64>,
    pub screen_diagonal_in: Option<u32>,
    pub ultrawide: Option<bool>,
    pub stabilizer: Option<bool>,
    pub mode_3d: Option<bool>,
    pub auto_shutdown: Option<String>,
    pub proximity_sleep: Option<bool>,
    pub audio_protocol: Option<String>,
    pub amp_volume_pct: Option<f64>,
    pub chip_temp_c: Option<f64>,
}

impl Glasses {
    pub fn brightness_max(&self) -> u32 {
        self.brightness_levels.unwrap_or(10).max(2) - 1
    }
    pub fn color_temp_max(&self) -> u32 {
        self.color_temp_levels.unwrap_or(9).max(2) - 1
    }
}

/// `holos-display status`: how Hyprland drives the glasses and the laptop's own screen.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Display {
    pub connected: bool,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
    pub scale: Option<f64>,
    pub laptop: Option<String>,
    pub mirror: Option<String>,
    pub auto: Option<String>,
    pub rate_pref: Option<String>,
    pub rates: Vec<u32>,
}

/// `on` or `off`, as `holos-display status` writes its switches.
pub fn is_on(value: &Option<String>) -> Option<bool> {
    value.as_deref().map(|v| v == "on")
}
pub fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// `holos config get --json`, read by the same dotted keys that `config set` takes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config(pub Value);

impl Config {
    fn at(&self, key: &str) -> Option<&Value> {
        key.split('.').try_fold(&self.0, |v, part| v.get(part))
    }
    pub fn flag(&self, key: &str) -> Option<bool> {
        self.at(key)?.as_bool()
    }
    pub fn number(&self, key: &str) -> Option<f64> {
        self.at(key)?.as_f64()
    }
    pub fn text(&self, key: &str) -> Option<&str> {
        self.at(key)?.as_str()
    }
    /// A command, as the words it is made of. Empty is nothing to run.
    pub fn words(&self, key: &str) -> Option<Vec<&str>> {
        self.at(key)?.as_array()?.iter().map(Value::as_str).collect()
    }

    /// Shows a change before the daemon has confirmed it. Keys it never reported stay unknown.
    pub fn assume(&mut self, key: &str, value: impl Into<Value>) {
        let found = key.split('.').try_fold(&mut self.0, |v, part| v.get_mut(part));
        if let Some(slot) = found {
            *slot = value.into();
        }
    }

    /// The name of the sensitivity preset in use. The daemon stores only the numbers it stands for.
    pub fn sensitivity(&self) -> Option<Sensitivity> {
        let still = self.number("worn.still_gyro_rms")?;
        Sensitivity::ALL.into_iter().find(|s| (s.still_gyro_rms() - still).abs() < 5e-5)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sensitivity {
    Strict,
    Normal,
    Reclined,
}

impl Sensitivity {
    pub const ALL: [Self; 3] = [Self::Strict, Self::Normal, Self::Reclined];

    pub fn id(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Normal => "normal",
            Self::Reclined => "reclined",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Strict => "Desk",
            Self::Normal => "Normal",
            Self::Reclined => "Reclined",
        }
    }
    /// As `Config::set` in `src/config.rs` fills them in.
    pub fn still_gyro_rms(self) -> f64 {
        match self {
            Self::Strict => 0.0014,
            Self::Normal => 0.0022,
            Self::Reclined => 0.0016,
        }
    }
}

/// `holos profile list --json`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Profiles {
    pub active: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
}

impl Profiles {
    pub fn active_name(&self) -> Option<&str> {
        let id = self.active.as_deref().filter(|id| !id.is_empty())?;
        Some(self.name(id))
    }
    pub fn name<'a>(&'a self, id: &'a str) -> &'a str {
        self.profiles.get(id).map(|p| p.name.as_str()).filter(|n| !n.is_empty()).unwrap_or(id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub brightness: Option<u32>,
    pub dimmer: Option<String>,
    pub color_temp: Option<u32>,
    pub screen_size_pct: Option<u32>,
    pub screen_distance_m: Option<f64>,
    pub ultrawide: Option<bool>,
    pub stabilizer: Option<bool>,
    pub mode_3d: Option<bool>,
    pub scale: Option<String>,
    pub rate: Option<String>,
    pub lock_screen: Option<bool>,
    pub parallax_enabled: Option<bool>,
    pub parallax_style: Option<String>,
    pub omarchy_theme: Option<String>,
    pub hands_enabled: Option<bool>,
    pub hands_mode: Option<String>,
    pub acoustic_enabled: Option<bool>,
    pub acoustic_mode: Option<String>,
}

impl Profile {
    /// What applying it changes, in the order someone would notice.
    pub fn summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(d) = &self.dimmer {
            out.push(format!("{} lenses", capitalized(d)));
        }
        out.extend(self.brightness.map(|b| format!("Brightness {b}")));
        if let Some(t) = self.color_temp.filter(|t| *t != COLOR_STANDARD) {
            out.push(color_name(t));
        }
        out.extend(self.screen_size_pct.map(|p| format!("Size {p}%")));
        out.extend(self.screen_distance_m.map(|m| format!("{m:.1} m away")));
        if self.ultrawide == Some(true) {
            out.push("UltraWide".into());
        }
        if self.mode_3d == Some(true) {
            out.push("3D".into());
        }
        if let Some(on) = self.stabilizer {
            out.push(if on { "Stabilized" } else { "No stabilizer" }.into());
        }
        out.extend(self.scale.as_ref().map(|s| format!("{}×", s.replace("1.333", "1.33"))));
        out.extend(self.rate.as_ref().filter(|r| *r != "max").map(|r| format!("{r} Hz")));
        if self.lock_screen == Some(false) {
            out.push("No auto-lock".into());
        }
        if self.parallax_enabled == Some(true) {
            let style = self.parallax_style.as_deref().unwrap_or("wallpaper");
            out.push(Style::named(style).map_or_else(|| style.to_owned(), |s| s.name().to_owned()));
        }
        match (self.hands_enabled, &self.hands_mode) {
            (Some(false), _) => out.push("Camera off".into()),
            (_, Some(mode)) => {
                out.push(format!("{} hands", Mode::named(mode).map_or_else(|| capitalized(mode), |m| m.name().into())));
            }
            (Some(true), None) => out.push("Hands".into()),
            (None, None) => {}
        }
        match (self.acoustic_enabled, &self.acoustic_mode) {
            (Some(false), _) => out.push("Mic off".into()),
            (_, Some(mode)) => {
                out.push(format!(
                    "{} acoustic",
                    Mode::named(mode).map_or_else(|| capitalized(mode), |m| m.name().into())
                ));
            }
            (Some(true), None) => out.push("Acoustic".into()),
            (None, None) => {}
        }
        out.extend(self.omarchy_theme.as_ref().filter(|t| !t.is_empty()).map(|t| format!("{t} theme")));
        out
    }
}

/// What the parallax layer draws behind the windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Wallpaper,
    WallpaperGrid,
    VoidStars,
    CyberGrid,
}

impl Style {
    pub const ALL: [Self; 4] = [Self::Wallpaper, Self::WallpaperGrid, Self::VoidStars, Self::CyberGrid];

    pub fn id(self) -> &'static str {
        match self {
            Self::Wallpaper => "wallpaper",
            Self::WallpaperGrid => "wallpaper_grid",
            Self::VoidStars => "void_stars",
            Self::CyberGrid => "cyber_grid",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Wallpaper => "Wallpaper",
            Self::WallpaperGrid => "Wallpaper + grid",
            Self::VoidStars => "Void Stars",
            Self::CyberGrid => "Cyber Horizon",
        }
    }
    pub fn named(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }
}

/// What hands in front of the camera are for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Desktop,
    Spatial,
    Passthrough,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Desktop, Self::Spatial, Self::Passthrough];

    pub fn id(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Spatial => "spatial",
            Self::Passthrough => "passthrough",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Spatial => "Spatial",
            Self::Passthrough => "Passthrough",
        }
    }
    pub fn note(self) -> &'static str {
        match self {
            Self::Desktop => {
                "Shortcuts, with or without glasses: swipe between workspaces, twist for volume or brightness, open palm to pause"
            }
            Self::Spatial => {
                "Pinch, zoom and orbit go straight to Holofacts and to CAD in parts. Desktop shortcuts are off."
            }
            Self::Passthrough => "Joints and gestures go out over holos.sock only. Nothing on the desktop reacts.",
        }
    }
    pub fn named(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }
}

/// The middle colour temperature. Lower is warmer.
pub const COLOR_STANDARD: u32 = 4;

pub fn color_name(level: u32) -> String {
    match level.cmp(&COLOR_STANDARD) {
        std::cmp::Ordering::Equal => "Standard".into(),
        std::cmp::Ordering::Less => format!("Warm {}", COLOR_STANDARD - level),
        std::cmp::Ordering::Greater => format!("Cool {}", level - COLOR_STANDARD),
    }
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// One `"type": "state"` line from the daemon.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Live {
    pub connected: bool,
    pub device: Option<Device>,
    pub worn: Worn,
    pub pose: Option<Pose>,
    /// Left out by daemons from before hand tracking.
    pub hands: Option<Hands>,
    /// Left out by daemons from before acoustic triggers.
    pub acoustic: Option<Acoustic>,
    /// Present while firmware maintenance mode is active.
    pub maintenance: Option<MaintenanceInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MaintenanceInfo {
    pub active: bool,
    pub kind: String,
    pub phase: String,
    pub session_id: Option<String>,
    pub hardware_access_blocked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareVersions {
    pub sw_version: Option<String>,
    pub system_version: Option<String>,
    pub dsp_version: Option<String>,
}

impl FirmwareVersions {
    pub fn short_sw(&self) -> Option<String> {
        let s = self.sw_version.as_deref()?.trim();
        if s.is_empty() {
            return None;
        }
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() >= 3 && parts[0..3].iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) {
            Some(format!("{}.{}.{}", parts[0], parts[1], parts[2]))
        } else {
            Some(s.to_owned())
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareSupportSpec {
    pub model: String,
    pub expected_hw_version: String,
    pub vendor_id: String,
    pub runtime_pid: String,
    pub bootloader_pid: String,
    pub updater_url: String,
    pub recovery_url: String,
    pub support_url: String,
}

/// Explicitly defaults to `Unsupported` — missing fields never unlock guided firmware flows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FirmwareSupport {
    #[default]
    Unsupported,
    VendorInstructions {
        provider: String,
        label: String,
        url: String,
        summary: String,
    },
    GuidedWebHid {
        provider: String,
        spec: FirmwareSupportSpec,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareSession {
    pub session_id: String,
    pub phase: String,
    pub hardware_access_blocked: bool,
    pub model: String,
    pub hw_version: Option<String>,
    pub updater_url: String,
    pub recovery_url: String,
    pub recovery_mode: bool,
    pub baseline_versions: FirmwareVersions,
    pub expected_versions: Option<FirmwareVersions>,
}

/// `holos firmware status --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareStatus {
    pub connected: bool,
    pub bootloader_detected: bool,
    pub device_count: usize,
    pub product_name: Option<String>,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub hw_version: Option<String>,
    pub installed: FirmwareVersions,
    pub support: FirmwareSupport,
    pub maintenance: Option<MaintenanceInfo>,
    pub session: Option<FirmwareSession>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ComponentDiff {
    pub component: String,
    pub label: String,
    pub installed: Option<String>,
    pub target: Option<String>,
    pub status: String,
    pub required: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ChangelogEntry {
    pub title: String,
    pub features: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RecoveryInfo {
    pub url: String,
    pub version_label: String,
    pub wipes_user_data: bool,
    pub restores_installed_version: bool,
    pub notice: String,
}

/// `holos firmware check --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareCheck {
    pub provider: String,
    pub eligible: bool,
    pub update_available: bool,
    pub installed: FirmwareVersions,
    pub target: FirmwareVersions,
    pub installed_label: Option<String>,
    pub target_label: Option<String>,
    pub change_date: Option<String>,
    pub components: Vec<ComponentDiff>,
    pub changelog: Vec<ChangelogEntry>,
    pub recovery: Option<RecoveryInfo>,
    pub official_url: String,
    pub recovery_url: Option<String>,
    pub support_url: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SafetyCheck {
    pub id: String,
    pub title: String,
    pub severity: String,
    pub result: String,
    pub message: String,
    pub remediation: Option<String>,
    pub action: Option<String>,
}

/// `holos firmware preflight --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwarePreflight {
    pub phase: String,
    pub eligible: bool,
    pub ready: bool,
    pub provider: String,
    pub host_advisory: Option<String>,
    pub browser_binary: Option<String>,
    pub internal_monitor: Option<String>,
    pub checks: Vec<SafetyCheck>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ImuVerifyMetrics {
    pub imu_reports: u64,
    pub mag_reports: u64,
    pub dropped_bytes: u64,
    pub non_finite_reports: u64,
    pub measured_hz: f64,
    pub timestamps_monotonic: bool,
}

/// `holos firmware verify --json`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct FirmwareVerify {
    pub session_id: Option<String>,
    pub outcome: String,
    pub summary: String,
    pub installed: FirmwareVersions,
    pub expected: Option<FirmwareVersions>,
    pub imu: Option<ImuVerifyMetrics>,
    pub audio_sink_found: bool,
    pub checks: Vec<SafetyCheck>,
    pub recovery_url: String,
    pub support_url: String,
}

/// `holos firmware open --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FirmwareOpenReport {
    pub session_id: String,
    pub url: String,
    pub browser: String,
    pub target_monitor: Option<String>,
    pub monitor_verified: bool,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Device {
    pub product: Option<String>,
    pub interface: Option<String>,
    pub peer: Option<String>,
    pub imu_hz: Option<f64>,
    pub brand: Option<String>,
    pub driver: Option<String>,
    pub transport: Option<String>,
    pub capabilities: Option<DeviceCapabilities>,
}

impl Device {
    /// Whose glasses they are and how they are reached: `XREAL · X1 TCP`.
    pub fn badge(&self) -> Option<String> {
        let told = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
        let brand = told(&self.brand).map(|b| match b.to_ascii_lowercase().as_str() {
            "xreal" => "XREAL".into(),
            "viture" => "VITURE".into(),
            "rokid" => "Rokid".into(),
            "rayneo" => "RayNeo".into(),
            "generic" => "AR glasses".into(),
            _ => b,
        })?;
        let link =
            told(&self.transport).or_else(|| told(&self.driver)).map(|t| match t.to_ascii_lowercase().as_str() {
                "tcp_x1" | "x1_tcp" => "X1 TCP".into(),
                "usb_hid" => "USB HID".into(),
                "websocket_xr" => "WebSocket".into(),
                _ => t,
            });
        Some(link.map_or_else(|| brand.clone(), |link| format!("{brand} · {link}")))
    }
}

/// What these glasses can do. Whatever the daemon says nothing about counts as there, so that a
/// control only goes away when it is known not to work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "BTreeMap<String, Value>")]
pub struct DeviceCapabilities {
    pub brightness: bool,
    pub dimmer: bool,
    pub color_temp: bool,
    pub ultrawide: bool,
    pub stabilizer: bool,
    pub mode_3d: bool,
    pub screen_size_distance: bool,
    pub auto_shutdown: bool,
    pub proximity_sleep: bool,
    pub recenter: bool,
}

impl Default for DeviceCapabilities {
    fn default() -> Self {
        BTreeMap::new().into()
    }
}

impl From<BTreeMap<String, Value>> for DeviceCapabilities {
    /// The daemon writes `has_brightness` and the like; the bare names are read too.
    fn from(told: BTreeMap<String, Value>) -> Self {
        let has = |name: &str| {
            let value = told.get(&format!("has_{name}")).or_else(|| told.get(name));
            value.and_then(Value::as_bool) != Some(false)
        };
        Self {
            brightness: has("brightness"),
            dimmer: has("dimmer"),
            color_temp: has("color_temp"),
            ultrawide: has("ultrawide"),
            stabilizer: has("stabilizer"),
            mode_3d: has("mode_3d"),
            screen_size_distance: has("screen_size_distance") && has("screen_size") && has("screen_distance"),
            auto_shutdown: has("auto_shutdown"),
            proximity_sleep: has("proximity_sleep"),
            recenter: has("recenter"),
        }
    }
}

/// What the camera sees of the hands. It works without glasses.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Hands {
    /// Negotiated camera width / height. Older daemons omit it.
    pub aspect_ratio: f32,
    pub enabled: bool,
    pub active: bool,
    pub mode: String,
    pub source: String,
    pub fps: f32,
    pub sleeping: bool,
    pub models_ready: bool,
    pub error: Option<String>,
    pub hands: Vec<TrackedHand>,
    pub gesture: GestureState,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TrackedHand {
    pub id: u32,
    pub handedness: String,
    pub confidence: f32,
    /// The 21 joints of MediaPipe, each from 0 to 1 across the picture and down it.
    pub landmarks: Vec<[f32; 3]>,
    pub palm_center: [f32; 3],
    pub palm_width: f32,
    pub wrist_roll_deg: f32,
    pub pinch_ratio: f32,
    pub pinched: bool,
    pub open_palm: bool,
    pub pointing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GestureState {
    pub kind: String,
    pub active: bool,
    pub delta: [f32; 3],
    pub roll_delta_deg: f32,
    pub cursor: [f32; 2],
    pub dwell_progress: f32,
}

impl GestureState {
    /// `two_hand_zoom` as `Two-Hand Zoom`. Nothing while there is no gesture.
    pub fn name(&self) -> Option<String> {
        if matches!(self.kind.as_str(), "" | "none") {
            return None;
        }
        let words: Vec<String> = self.kind.split('_').map(capitalized).collect();
        Some(words.join(" ").replace("Two Hand", "Two-Hand"))
    }
}

/// Non-language mouth-sound triggers from the local microphone. Works without glasses.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Acoustic {
    pub enabled: bool,
    pub active: bool,
    pub mode: String,
    pub source: String,
    pub listening: bool,
    pub noise_floor_db: f32,
    pub level_db: f32,
    pub profile_sounds: Vec<String>,
    pub profile_classes: Vec<ProfileClassInfo>,
    pub calibration: Option<CalibrationStatus>,
    pub last_trigger: Option<AcousticTrigger>,
    pub active_hold: Option<String>,
    pub hold_duration_ms: u64,
    pub suppressed_reason: Option<String>,
    pub error: Option<String>,
}

impl Acoustic {
    pub fn class_info(&self, name: &str) -> Option<&ProfileClassInfo> {
        self.profile_classes.iter().find(|c| c.name == name)
    }

    pub fn is_calibrating(&self) -> bool {
        self.calibration
            .as_ref()
            .is_some_and(|c| matches!(c.stage.as_str(), "warmup" | "recording"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ProfileClassInfo {
    pub name: String,
    pub negative: bool,
    pub sustained: bool,
    pub sample_count: usize,
    pub consistency_pct: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct CalibrationStatus {
    pub sound: String,
    pub negative: bool,
    pub sustained: bool,
    pub stage: String,
    pub collected: usize,
    pub target: usize,
    pub consistency_pct: u32,
    pub message: String,
    pub last_sample: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct AcousticTrigger {
    pub sound: String,
    pub confidence: f32,
    pub latency_ms: u32,
    pub ts_ms: u64,
    pub action: Option<String>,
}

pub fn human_sound_name(raw: &str) -> String {
    raw.split('_').filter(|w| !w.is_empty()).map(capitalized).collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Worn {
    pub state: String,
    pub source: String,
    pub confidence: f64,
    pub motion: Option<Motion>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Motion {
    pub gyro_rms: f64,
    pub raw_gyro_rms: f64,
    pub accel_std: f64,
    pub angle_excursion_deg: f64,
    pub still_secs: f64,
    pub upside_down: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Pose {
    pub euler_deg: Angles,
    pub relative_deg: Angles,
    pub temperature_c: Option<f64>,
    pub calibrated: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Angles {
    pub yaw: f64,
    pub pitch: f64,
    pub roll: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unplugged_glasses_report_nothing_but_that() {
        let g: Glasses =
            serde_json::from_str(r#"{"connected":false,"product_name":null,"brightness":null,"mode_3d":null}"#)
                .unwrap();
        assert_eq!(g, Glasses::default());
    }

    #[test]
    fn config_is_read_and_changed_by_its_dotted_keys() {
        let mut c = Config(serde_json::json!({"worn": {"still_gyro_rms": 0.0016}, "audio": {"follow_me": true}}));
        assert_eq!(c.flag("audio.follow_me"), Some(true));
        assert_eq!(c.flag("audio.switch_mic"), None);
        assert_eq!(c.sensitivity(), Some(Sensitivity::Reclined));
        c.assume("audio.follow_me", false);
        c.assume("audio.switch_mic", true);
        assert_eq!(c.flag("audio.follow_me"), Some(false));
        assert_eq!(c.flag("audio.switch_mic"), None, "never reported, so never invented");
        c.assume("worn.still_gyro_rms", 0.005);
        assert_eq!(c.sensitivity(), None, "hand-tuned");
    }

    #[test]
    fn a_state_with_hands_is_read_as_the_daemon_writes_it() {
        let live: Live = serde_json::from_value(serde_json::json!({
            "v": 2, "type": "state", "ts_ms": 1, "connected": false, "device": null,
            "worn": {"state": "unknown", "worn": false, "confidence": 0.0, "source": "none", "since_ms": 0, "motion": null},
            "pose": null,
            "hands": {"enabled": true, "active": true, "mode": "desktop", "source": "webcam", "fps": 24.8,
                "sleeping": false, "models_ready": true,
                "hands": [{"id": 1, "handedness": "right", "confidence": 0.97, "landmarks": vec![[0.5, 0.4, 0.0]; 21],
                    "palm_center": [0.5, 0.5, 0.0], "palm_width": 0.15, "palm_normal": [0.0, 0.0, 1.0],
                    "wrist_roll_deg": -4.0, "pinch_ratio": 0.31, "pinched": true, "open_palm": false,
                    "pointing": false, "velocity": [0.0, 0.0, 0.0]}],
                "gesture": {"kind": "two_hand_zoom", "active": true, "delta": [0.0, 0.0, 0.4], "roll_delta_deg": 0.0,
                    "cursor": [0.5, 0.5], "dwell_progress": 0.0}}
        }))
        .unwrap();
        let hands = live.hands.unwrap();
        assert!(hands.enabled && hands.models_ready && hands.error.is_none());
        assert_eq!((hands.hands[0].landmarks.len(), hands.hands[0].pinched), (21, true));
        assert_eq!(hands.gesture.name().as_deref(), Some("Two-Hand Zoom"));
        assert_eq!(GestureState { kind: "none".into(), ..Default::default() }.name(), None);

        let v1: Live =
            serde_json::from_str(r#"{"v":1,"type":"state","connected":false,"device":null,"pose":null}"#).unwrap();
        assert_eq!(v1, Live::default());
    }

    #[test]
    fn glasses_lack_only_what_the_daemon_says_they_lack() {
        let device = |v| serde_json::from_value::<Device>(v).unwrap();
        let old = device(serde_json::json!({"product": "XREAL 1S"}));
        assert_eq!((old.capabilities, old.badge()), (None, None));

        // As `DeviceCapabilities` in `src/drivers/mod.rs` is written out.
        let viture = device(serde_json::json!({"brand": "viture", "transport": "usb_hid", "driver": "viture_hid",
            "capabilities": {"dof": 3, "has_brightness": false, "brightness_levels": null, "has_dimmer": true,
                "has_color_temp": false, "has_mode_3d": true, "has_screen_size": false, "has_screen_distance": false,
                "has_recenter": false}}));
        assert_eq!(viture.badge().as_deref(), Some("VITURE · USB HID"));
        let can = viture.capabilities.unwrap();
        assert!(can.dimmer && can.mode_3d && can.ultrawide, "unsaid is there");
        assert!(!(can.brightness || can.color_temp || can.screen_size_distance || can.recenter));

        let bare = device(serde_json::json!({"capabilities": {"brightness": false, "screen_size_distance": false}}));
        let can = bare.capabilities.unwrap();
        assert!(!can.brightness && !can.screen_size_distance && can.dimmer);
    }

    #[test]
    fn a_profile_says_what_it_does_with_the_hands() {
        let told = |v| serde_json::from_value::<Profile>(v).unwrap().summary();
        assert_eq!(told(serde_json::json!({"hands_enabled": true, "hands_mode": "spatial"})), ["Spatial hands"]);
        assert_eq!(told(serde_json::json!({"hands_enabled": false, "hands_mode": "desktop"})), ["Camera off"]);
        assert!(told(serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_profile_says_what_it_changes() {
        let p: Profile = serde_json::from_str(
            r#"{"name":"Holo","dimmer":"clear","brightness":9,"color_temp":2,"screen_size_pct":110,"screen_distance_m":3.5,"ultrawide":false,"stabilizer":true,
                "scale":"1.333","rate":"max","lock_screen":true,"parallax_enabled":true,"parallax_style":"cyber_grid",
                "omarchy_theme":"xreal-holo"}"#,
        )
        .unwrap();
        assert_eq!(
            p.summary(),
            [
                "Clear lenses",
                "Brightness 9",
                "Warm 2",
                "Size 110%",
                "3.5 m away",
                "Stabilized",
                "1.33×",
                "Cyber Horizon",
                "xreal-holo theme"
            ]
        );
    }
}
