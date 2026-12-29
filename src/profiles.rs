//! Named profiles (`~/.config/holos/profiles.toml`, with seamless fallback to
//! `~/.config/xreal-sense/profiles.toml`) combining:
//! - Multi-brand AR glasses hardware settings (brightness, dimming, color temp, screen size & distance, ultrawide, stabilizer, 3D, auto shutdown, proximity sleep)
//! - Host display preferences (`holos-display` / `xreal`: scale, refresh rate, laptop auto)
//! - Holos automation, parallax, and standalone/AR hand-tracking preferences

use crate::acoustic::AcousticMode;
use crate::config::AppConfig;
use crate::control::{
    AutoShutdown, DimmerMode, GlassesCommand, GlassesControlClient, GlassesState,
    execute_when_ready, m_to_dm, retry_while_busy,
};
use crate::drivers::execute_any_glasses_command;
use crate::hands::HandsMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileStore {
    pub active: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,

    // Glasses hardware
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimmer: Option<DimmerMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_temp: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultrawide: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stabilizer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_3d: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_size_pct: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_distance_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_shutdown: Option<AutoShutdown>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proximity_sleep: Option<bool>,

    // Host display & Omarchy theme
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub laptop_auto: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omarchy_theme: Option<String>,

    // Holos automation
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worn_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_delay_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_screen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_media: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub laptop_screen_on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_inhibit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_follow_me: Option<bool>,

    // Head-tracked 3D parallax desktop
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_tracking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_strength: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_tile_shadows: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_floating_glass: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_animate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_animation_speed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallax_invert: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_switch_mic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub laptop_screen_off_if_auto: Option<bool>,

    // Standalone / AR camera hand tracking
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hands_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hands_mode: Option<HandsMode>,

    // Standalone / AR acoustic triggers
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acoustic_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acoustic_mode: Option<AcousticMode>,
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

impl ProfileStore {
    pub fn default_path() -> PathBuf {
        config_root().join("holos").join("profiles.toml")
    }

    pub fn legacy_path() -> PathBuf {
        config_root().join("xreal-sense").join("profiles.toml")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let read_path = if path.exists() {
            path.to_path_buf()
        } else {
            let leg = Self::legacy_path();
            if path == Self::default_path() && leg.exists() {
                leg
            } else {
                path.to_path_buf()
            }
        };
        match fs::read_to_string(&read_path) {
            Ok(text) => toml::from_str::<ProfileStore>(&text)
                .map_err(|e| format!("Failed to parse {}: {e}", read_path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Failed to read {}: {e}", read_path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize profiles: {e}"))?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body).map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| format!("Failed to replace {}: {e}", path.display()))?;
        Ok(())
    }
}

pub fn slugify_profile_id(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_matches('-').to_string()
}

pub async fn capture_live_profile(
    name: String,
    description: String,
    cfg: &AppConfig,
    glasses: Option<&GlassesState>,
) -> Profile {
    let (scale, rate, laptop_auto) = read_display_prefs().await;
    let omarchy_theme = read_current_omarchy_theme();
    Profile {
        name,
        description,
        brightness: glasses.and_then(|g| g.brightness),
        dimmer: glasses.and_then(|g| g.dimmer),
        color_temp: glasses.and_then(|g| g.color_temp),
        ultrawide: glasses.and_then(|g| g.ultrawide),
        stabilizer: glasses.and_then(|g| g.stabilizer),
        mode_3d: glasses.and_then(|g| g.mode_3d),
        screen_size_pct: glasses.and_then(|g| g.screen_size_pct),
        screen_distance_m: glasses.and_then(|g| g.screen_distance_m),
        auto_shutdown: glasses.and_then(|g| g.auto_shutdown),
        proximity_sleep: glasses.and_then(|g| g.proximity_sleep),
        scale,
        rate,
        laptop_auto,
        omarchy_theme,
        worn_enabled: Some(cfg.worn.enabled),
        off_delay_secs: Some(cfg.worn.off_delay_secs),
        lock_screen: Some(cfg.actions.on_take_off.lock_screen),
        pause_media: Some(cfg.actions.on_take_off.pause_media),
        laptop_screen_on: Some(cfg.actions.on_take_off.laptop_screen_on),
        idle_inhibit: Some(cfg.idle.inhibit_while_worn),
        audio_follow_me: Some(cfg.audio.follow_me),
        parallax_enabled: Some(cfg.parallax.enabled),
        parallax_style: Some(cfg.parallax.style.clone()),
        parallax_tracking: Some(cfg.parallax.tracking.clone()),
        parallax_strength: Some(cfg.parallax.strength),
        parallax_tile_shadows: Some(cfg.parallax.tile_shadows),
        parallax_floating_glass: Some(cfg.parallax.floating_glass),
        parallax_animate: Some(cfg.parallax.animate),
        parallax_animation_speed: Some(cfg.parallax.animation_speed),
        parallax_invert: Some(cfg.parallax.invert),
        audio_switch_mic: Some(cfg.audio.switch_mic),
        laptop_screen_off_if_auto: Some(cfg.actions.on_put_on.laptop_screen_off_if_auto),
        hands_enabled: Some(cfg.hands.enabled),
        hands_mode: Some(cfg.hands.mode),
        acoustic_enabled: Some(cfg.acoustic.enabled),
        acoustic_mode: Some(cfg.acoustic.mode),
    }
}

pub async fn apply_profile(
    profile: &Profile,
    cfg: &mut AppConfig,
    cfg_path: &Path,
) -> Result<Vec<String>, String> {
    let mut applied = Vec::new();
    let glasses_width_before = glasses_output_width().await;

    let has_hw = profile.brightness.is_some()
        || profile.dimmer.is_some()
        || profile.color_temp.is_some()
        || profile.ultrawide.is_some()
        || profile.stabilizer.is_some()
        || profile.mode_3d.is_some()
        || profile.screen_size_pct.is_some()
        || profile.screen_distance_m.is_some()
        || profile.auto_shutdown.is_some()
        || profile.proximity_sleep.is_some();

    let mut replugged = false;
    let mut reached_x1 = false;
    if has_hw && cfg.glasses_control.enabled {
        if let Ok(mut client) = GlassesControlClient::connect_discovered().await {
            let live = client.query_state().await;
            reached_x1 = true;

            if let Some(v) = profile.brightness {
                if live.brightness != Some(v) {
                    client.execute(GlassesCommand::Brightness(v)).await?;
                    applied.push(format!("brightness={v}"));
                }
            }
            if let Some(v) = profile.dimmer {
                if live.dimmer != Some(v) {
                    client.execute(GlassesCommand::Dimmer(v)).await?;
                    applied.push(format!("dimmer={}", v.as_str()));
                }
            }
            if let Some(v) = profile.color_temp {
                if live.color_temp != Some(v) {
                    client.execute(GlassesCommand::ColorTemp(v)).await?;
                    applied.push(format!("color_temp={v}"));
                }
            }
            if let Some(v) = profile.stabilizer {
                if live.stabilizer != Some(v) {
                    client.execute(GlassesCommand::Stabilizer(v)).await?;
                    applied.push(format!("stabilizer={v}"));
                }
            }
            if let Some(v) = profile.auto_shutdown {
                if live.auto_shutdown != Some(v) {
                    client.execute(GlassesCommand::AutoShutdown(v)).await?;
                    applied.push(format!("auto_shutdown={}", v.as_str()));
                }
            }
            if let Some(v) = profile.proximity_sleep {
                if live.proximity_sleep != Some(v) {
                    client.execute(GlassesCommand::ProximitySleep(v)).await?;
                    applied.push(format!("proximity_sleep={v}"));
                }
            }
            if let Some(v) = profile.ultrawide {
                if live.ultrawide != Some(v) {
                    execute_when_ready(GlassesCommand::UltraWide(v)).await?;
                    applied.push(format!("ultrawide={v}"));
                    replugged = true;
                }
            }
            if let Some(v) = profile.mode_3d {
                if live.mode_3d != Some(v) {
                    execute_when_ready(GlassesCommand::Mode3d(v)).await?;
                    applied.push(format!("mode_3d={v}"));
                    replugged = true;
                }
            }
        } else {
            // Best-effort HID glasses write (brightness / dimmer / 3D)
            if let Some(v) = profile.brightness {
                if execute_any_glasses_command(GlassesCommand::Brightness(v))
                    .await
                    .is_ok()
                {
                    applied.push(format!("brightness={v}"));
                }
            }
            if let Some(v) = profile.dimmer {
                if execute_any_glasses_command(GlassesCommand::Dimmer(v))
                    .await
                    .is_ok()
                {
                    applied.push(format!("dimmer={}", v.as_str()));
                }
            }
            if let Some(v) = profile.mode_3d {
                if execute_any_glasses_command(GlassesCommand::Mode3d(v))
                    .await
                    .is_ok()
                {
                    applied.push(format!("mode_3d={v}"));
                    replugged = true;
                }
            }
        }
    }

    if replugged {
        wait_for_glasses_display(glasses_width_before).await;
    }

    let size_pct = profile.screen_size_pct;
    let distance_dm = profile.screen_distance_m.map(m_to_dm);
    if reached_x1 && (size_pct.is_some() || distance_dm.is_some()) {
        let res = retry_while_busy(|| async move {
            GlassesControlClient::connect_discovered()
                .await?
                .apply_screen_geometry(size_pct, distance_dm)
                .await
        })
        .await;
        match res {
            Ok(changes) => applied.extend(changes),
            Err(e) => eprintln!("warning: could not set screen size / distance: {e}"),
        }
    }

    // 2. Host display settings via `holos-display` (fallback `xreal`)
    let (cur_scale, cur_rate, cur_auto) = read_display_prefs().await;
    if let Some(ref s) = profile.scale {
        if cur_scale.as_deref() != Some(s.as_str()) {
            let _ = run_display_helper(&["scale", s]).await;
            applied.push(format!("scale={s}"));
        }
    }
    if let Some(ref r) = profile.rate {
        if cur_rate.as_deref() != Some(r.as_str()) {
            let _ = run_display_helper(&["rate", r]).await;
            applied.push(format!("rate={r}"));
        }
    }
    if let Some(a) = profile.laptop_auto {
        if cur_auto != Some(a) {
            let arg = if a { "on" } else { "off" };
            let _ = run_display_helper(&["auto", arg]).await;
            applied.push(format!("laptop_auto={arg}"));
        }
    }
    if let Some(ref theme) = profile.omarchy_theme {
        let cur_theme = read_current_omarchy_theme();
        if !theme.is_empty() && cur_theme.as_deref() != Some(theme.as_str()) {
            let _ = Command::new("omarchy")
                .args(["theme", "set", theme])
                .status()
                .await;
            applied.push(format!("omarchy_theme={theme}"));
        }
        if !theme.is_empty() {
            sync_appearance_auto_hold(theme);
        }
    }

    // 3. Holos config updates
    let mut cfg_changed = false;
    if let Some(v) = profile.worn_enabled {
        cfg.worn.enabled = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.off_delay_secs {
        cfg.worn.off_delay_secs = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.lock_screen {
        cfg.actions.on_take_off.lock_screen = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.pause_media {
        cfg.actions.on_take_off.pause_media = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.laptop_screen_on {
        cfg.actions.on_take_off.laptop_screen_on = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.idle_inhibit {
        cfg.idle.inhibit_while_worn = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.audio_follow_me {
        cfg.audio.follow_me = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_enabled {
        cfg.parallax.enabled = v;
        cfg_changed = true;
    }
    if let Some(ref v) = profile.parallax_style {
        cfg.parallax.style = v.clone();
        cfg_changed = true;
    }
    if let Some(ref v) = profile.parallax_tracking {
        cfg.parallax.tracking = v.clone();
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_strength {
        cfg.parallax.strength = v.clamp(0.2, 2.0);
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_tile_shadows {
        cfg.parallax.tile_shadows = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_floating_glass {
        cfg.parallax.floating_glass = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_animate {
        cfg.parallax.animate = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_animation_speed {
        cfg.parallax.animation_speed = v.clamp(0.1, 2.0);
        cfg_changed = true;
    }
    if let Some(v) = profile.parallax_invert {
        cfg.parallax.invert = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.audio_switch_mic {
        cfg.audio.switch_mic = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.laptop_screen_off_if_auto {
        cfg.actions.on_put_on.laptop_screen_off_if_auto = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.hands_enabled {
        cfg.hands.enabled = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.hands_mode {
        cfg.hands.mode = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.acoustic_enabled {
        cfg.acoustic.enabled = v;
        cfg_changed = true;
    }
    if let Some(v) = profile.acoustic_mode {
        cfg.acoustic.mode = v;
        cfg_changed = true;
    }
    if cfg_changed {
        cfg.save(cfg_path)?;
        applied.push("config".to_string());
    }

    Ok(applied)
}

async fn run_display_helper(args: &[&str]) -> Option<std::process::Output> {
    match Command::new("holos-display").args(args).output().await {
        Ok(out) => Some(out),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Command::new("xreal").args(args).output().await.ok()
        }
        Err(_) => None,
    }
}

/// Width of any connected AR glasses output in Hyprland.
pub async fn glasses_output_width() -> Option<u64> {
    let out = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .output()
        .await
        .ok()?;
    let mons: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    mons.as_array()?
        .iter()
        .find(|m| {
            m.get("description")
                .and_then(|d| d.as_str())
                .map(|d| {
                    let d = d.to_ascii_lowercase();
                    d.contains("xreal")
                        || d.contains("nreal")
                        || d.contains("viture")
                        || d.contains("rokid")
                        || d.contains("rayneo")
                })
                .unwrap_or(false)
        })
        .and_then(|m| m.get("width")?.as_u64())
}

pub async fn wait_for_glasses_display(before: Option<u64>) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        if let Some(w) = glasses_output_width().await {
            if before.map_or(true, |b| b != w) {
                break;
            }
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
}

fn omarchy_state_dir() -> PathBuf {
    env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".local").join("state")
        })
        .join("omarchy")
}

fn read_current_omarchy_theme() -> Option<String> {
    let path = omarchy_state_dir().join("current").join("theme.name");
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sync_appearance_auto_hold(theme: &str) {
    let apply_path = omarchy_state_dir().join("appearance-auto.json");
    if !apply_path.exists() {
        return;
    }

    let cfg_path = config_root().join("omarchy").join("appearance-auto.json");
    let mut is_sun_theme = false;
    if let Ok(raw) = fs::read_to_string(&cfg_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            let light = v.get("light_theme").and_then(|x| x.as_str()).unwrap_or("");
            let dark = v.get("dark_theme").and_then(|x| x.as_str()).unwrap_or("");
            is_sun_theme = theme == light || theme == dark;
        }
    }

    let mut state = fs::read_to_string(&apply_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));

    if let Some(obj) = state.as_object_mut() {
        obj.insert("last_applied".into(), serde_json::json!(theme));
        if is_sun_theme {
            obj.insert("hold_theme".into(), serde_json::json!(""));
            obj.insert("hold_until".into(), serde_json::json!(""));
        } else {
            obj.insert("hold_theme".into(), serde_json::json!(theme));
            obj.insert(
                "hold_until".into(),
                serde_json::json!("2099-01-01T00:00:00Z"),
            );
        }
        if let Ok(body) = serde_json::to_string(&state) {
            let tmp = apply_path.with_extension("json.tmp");
            if fs::write(&tmp, body).is_ok() {
                let _ = fs::rename(&tmp, &apply_path);
            }
        }
    }
}

async fn read_display_prefs() -> (Option<String>, Option<String>, Option<bool>) {
    if let Some(out) = run_display_helper(&["status"]).await {
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let scale = v
                    .get("scale")
                    .and_then(|x| x.as_f64())
                    .map(format_scale_preset);
                let rate = v
                    .get("ratePref")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                let auto = v
                    .get("auto")
                    .and_then(|x| x.as_str())
                    .map(|s| s == "on");
                return (scale, rate, auto);
            }
        }
    }
    (None, None, None)
}

fn format_scale_preset(s: f64) -> String {
    for preset in ["1", "1.25", "1.333", "1.5", "1.6", "2"] {
        if let Ok(p) = preset.parse::<f64>() {
            if (s - p).abs() < 0.01 {
                return preset.to_string();
            }
        }
    }
    format!("{s:.2}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_profile_names() {
        assert_eq!(slugify_profile_id("Reclined / Current"), "reclined-current");
        assert_eq!(slugify_profile_id("Deep Work 21:9"), "deep-work-21-9");
    }

    #[test]
    fn profiles_saved_before_size_and_hands_leave_them_alone() {
        let store: ProfileStore =
            toml::from_str("[profiles.old]\nname = \"Old\"\nultrawide = false\n").unwrap();
        assert_eq!(store.profiles["old"].screen_size_pct, None);
        assert_eq!(store.profiles["old"].hands_enabled, None);
        let text = toml::to_string_pretty(&store).unwrap();
        assert!(!text.contains("screen_"), "{text}");
        assert!(!text.contains("hands_"), "{text}");
    }

    #[test]
    fn roundtrips_profile_store_toml() {
        let mut store = ProfileStore::default();
        store.active = Some("holo".into());
        store.profiles.insert(
            "holo".into(),
            Profile {
                name: "Holo".into(),
                description: "Stark Lab setup".into(),
                brightness: Some(9),
                dimmer: Some(DimmerMode::Clear),
                screen_size_pct: Some(110),
                screen_distance_m: Some(4.5),
                hands_enabled: Some(true),
                hands_mode: Some(HandsMode::Spatial),
                ..Default::default()
            },
        );
        let text = toml::to_string_pretty(&store).unwrap();
        let parsed: ProfileStore = toml::from_str(&text).unwrap();
        assert_eq!(parsed.profiles["holo"].hands_enabled, Some(true));
        assert_eq!(parsed.profiles["holo"].hands_mode, Some(HandsMode::Spatial));
    }
}
