//! Desktop integration actions triggered on take-off, put-on, and disconnect transitions:
//! - Take-off / put-on media pause, display switching, and session lock
//! - Smart Idle Inhibit (`omarchy toggle idle stay-awake` / `allow-idle`, crash-safe)
//! - Multi-brand Audio Follow-Me (PipeWire sink/source routing via `omarchy audio`, never overriding
//!   Bluetooth, AirPlay, wired headphones, or external USB DACs)
//! - Head-Tracked 3D Parallax supervision (`holos-parallax` / `xreal-parallax`)

use crate::config::{AudioConfig, IdleConfig, ParallaxConfig, PutOnActions, TakeOffActions};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const CMD_TIMEOUT: Duration = Duration::from_secs(5);

fn matches_glasses_pattern(name: &str, pattern: &str) -> bool {
    let lower = name.to_lowercase();
    pattern
        .split('|')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .any(|p| lower.contains(&p.to_lowercase()))
}

// ---------------------------------------------------------------------------
// Smart Idle Inhibit (crash-safe ownership over `omarchy toggle idle`)
// ---------------------------------------------------------------------------

pub struct IdleManager {
    cfg: Mutex<IdleConfig>,
    marker_path: PathBuf,
    owned: Mutex<bool>,
}

impl IdleManager {
    pub fn new(cfg: IdleConfig) -> Self {
        Self::with_marker_path(cfg, default_idle_marker_path())
    }

    pub fn with_marker_path(cfg: IdleConfig, marker_path: PathBuf) -> Self {
        Self {
            cfg: Mutex::new(cfg),
            marker_path,
            owned: Mutex::new(false),
        }
    }

    pub async fn apply_config(&self, next: IdleConfig, currently_worn: bool) {
        let (prev_enabled, next_enabled) = {
            let mut guard = self.cfg.lock().unwrap();
            let prev = guard.inhibit_while_worn;
            let next_en = next.inhibit_while_worn;
            *guard = next;
            (prev, next_en)
        };
        if prev_enabled && !next_enabled {
            if self.release().await {
                eprintln!("holos: released idle inhibit after config reload");
            }
        } else if !prev_enabled && next_enabled && currently_worn {
            if self.acquire().await {
                eprintln!("holos: acquired idle inhibit after config reload");
            }
        }
    }

    pub fn is_owned(&self) -> bool {
        *self.owned.lock().unwrap()
    }

    pub async fn cleanup_stale(&self) {
        let legacy = legacy_marker_path("xreal-sense.idle-owned");
        let stale = self.marker_path.exists() || legacy.exists();
        if stale {
            let _ = fs::remove_file(&self.marker_path);
            let _ = fs::remove_file(&legacy);
            if run_cmd(&[
                "omarchy".into(),
                "toggle".into(),
                "idle".into(),
                "allow-idle".into(),
            ])
            .await
            {
                eprintln!("holos: cleared stale idle inhibit from previous run");
            }
        }
    }

    pub async fn acquire(&self) -> bool {
        if !self.cfg.lock().unwrap().inhibit_while_worn {
            return false;
        }
        if *self.owned.lock().unwrap() {
            return false;
        }
        if query_stay_awake_enabled().await == Some(true) {
            return false;
        }

        if run_cmd(&[
            "omarchy".into(),
            "toggle".into(),
            "idle".into(),
            "stay-awake".into(),
        ])
        .await
        {
            *self.owned.lock().unwrap() = true;
            let _ = fs::write(&self.marker_path, format!("{}\n", std::process::id()));
            return true;
        }
        false
    }

    pub async fn release(&self) -> bool {
        let enabled = self.cfg.lock().unwrap().inhibit_while_worn;
        let was_owned = {
            let mut guard = self.owned.lock().unwrap();
            let prev = *guard;
            *guard = false;
            prev
        };
        if !was_owned && !enabled {
            return false;
        }
        let had_marker = self.marker_path.exists();
        if had_marker {
            let _ = fs::remove_file(&self.marker_path);
        }
        if !was_owned && !had_marker {
            return false;
        }

        run_cmd(&[
            "omarchy".into(),
            "toggle".into(),
            "idle".into(),
            "allow-idle".into(),
        ])
        .await
    }
}

fn default_idle_marker_path() -> PathBuf {
    runtime_marker_path("holos.idle-owned")
}

fn runtime_marker_path(name: &str) -> PathBuf {
    if let Ok(rt) = env::var("XDG_RUNTIME_DIR") {
        if !rt.is_empty() {
            return PathBuf::from(rt).join(name);
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/{name}-{uid}"))
}

fn legacy_marker_path(name: &str) -> PathBuf {
    runtime_marker_path(name)
}

async fn query_stay_awake_enabled() -> Option<bool> {
    let out = timeout(
        CMD_TIMEOUT,
        Command::new("omarchy")
            .args(["toggle", "idle", "status"])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("enabled").and_then(|b| b.as_bool())
}

// ---------------------------------------------------------------------------
// Multi-Brand Audio Follow-Me (PipeWire via `pactl --format=json` + `omarchy audio`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeWireNode {
    pub object_id: String,
    pub name: String,
}

pub struct AudioManager {
    cfg: Mutex<AudioConfig>,
    previous_sink: Mutex<Option<String>>,
    previous_source: Mutex<Option<String>>,
}

impl AudioManager {
    pub fn new(cfg: AudioConfig) -> Self {
        Self {
            cfg: Mutex::new(cfg),
            previous_sink: Mutex::new(None),
            previous_source: Mutex::new(None),
        }
    }

    pub fn update_config(&self, next: AudioConfig) -> (bool, bool) {
        let mut guard = self.cfg.lock().unwrap();
        let prev = guard.follow_me;
        let next_en = next.follow_me;
        *guard = next;
        (prev, next_en)
    }

    fn cfg_snapshot(&self) -> AudioConfig {
        self.cfg.lock().unwrap().clone()
    }

    pub async fn route_to_glasses(&self) -> Vec<String> {
        let cfg = self.cfg_snapshot();
        if !cfg.follow_me {
            return Vec::new();
        }
        let mut ran = Vec::new();

        if let Some(switched) = self.switch_sink_to_glasses(&cfg).await {
            if switched {
                ran.push("audio_to_glasses".to_string());
            }
        }

        if cfg.switch_mic {
            if let Some(switched) = self.switch_source_to_glasses(&cfg).await {
                if switched {
                    ran.push("mic_to_glasses".to_string());
                }
            }
        }

        ran
    }

    pub async fn route_to_laptop(&self) -> Vec<String> {
        let cfg = self.cfg_snapshot();
        if !cfg.follow_me {
            return Vec::new();
        }
        let mut ran = Vec::new();

        if self.restore_sink_to_laptop(&cfg).await {
            ran.push("audio_to_laptop".to_string());
        }

        if cfg.switch_mic && self.restore_source_to_laptop(&cfg).await {
            ran.push("mic_to_laptop".to_string());
        }

        ran
    }

    async fn switch_sink_to_glasses(&self, cfg: &AudioConfig) -> Option<bool> {
        let current = pactl_default("get-default-sink").await?;

        if matches_glasses_pattern(&current, &cfg.xreal_sink_match) {
            return Some(false);
        }
        if is_protected_external_sink(&current, &cfg.xreal_sink_match, &cfg.laptop_sink) {
            return Some(false);
        }

        let sinks = list_pipewire_nodes("sinks").await?;
        let glasses_sink = sinks
            .iter()
            .find(|n| matches_glasses_pattern(&n.name, &cfg.xreal_sink_match))?;

        *self.previous_sink.lock().unwrap() = Some(current);
        let ok = set_default_output(&glasses_sink.object_id, &glasses_sink.name).await;
        Some(ok)
    }

    async fn restore_sink_to_laptop(&self, cfg: &AudioConfig) -> bool {
        let current = pactl_default("get-default-sink").await.unwrap_or_default();
        let prev = self.previous_sink.lock().unwrap().take();

        if !current.is_empty()
            && !matches_glasses_pattern(&current, &cfg.xreal_sink_match)
            && is_protected_external_sink(&current, &cfg.xreal_sink_match, &cfg.laptop_sink)
        {
            return false;
        }

        let on_glasses = matches_glasses_pattern(&current, &cfg.xreal_sink_match);
        if !on_glasses && prev.is_none() {
            return false;
        }

        let target_name = prev.unwrap_or_else(|| cfg.laptop_sink.clone());
        if current == target_name {
            return false;
        }

        let Some(sinks) = list_pipewire_nodes("sinks").await else {
            return false;
        };
        let target = sinks
            .iter()
            .find(|n| n.name == target_name)
            .or_else(|| sinks.iter().find(|n| n.name == cfg.laptop_sink));

        let Some(node) = target else {
            return false;
        };
        set_default_output(&node.object_id, &node.name).await
    }

    async fn switch_source_to_glasses(&self, cfg: &AudioConfig) -> Option<bool> {
        let current = pactl_default("get-default-source").await?;
        if matches_glasses_pattern(&current, &cfg.xreal_sink_match) {
            return Some(false);
        }
        if is_protected_external_source(&current, &cfg.xreal_sink_match, &cfg.laptop_source) {
            return Some(false);
        }
        let sources = list_pipewire_nodes("sources").await?;
        let glasses_src = sources.iter().find(|n| {
            matches_glasses_pattern(&n.name, &cfg.xreal_sink_match) && !n.name.ends_with(".monitor")
        })?;

        *self.previous_source.lock().unwrap() = Some(current);
        let ok = set_default_input(&glasses_src.object_id, &glasses_src.name).await;
        Some(ok)
    }

    async fn restore_source_to_laptop(&self, cfg: &AudioConfig) -> bool {
        let current = pactl_default("get-default-source").await.unwrap_or_default();
        let prev = self.previous_source.lock().unwrap().take();

        if !current.is_empty()
            && !matches_glasses_pattern(&current, &cfg.xreal_sink_match)
            && is_protected_external_source(&current, &cfg.xreal_sink_match, &cfg.laptop_source)
        {
            return false;
        }

        if !matches_glasses_pattern(&current, &cfg.xreal_sink_match) && prev.is_none() {
            return false;
        }
        let target_name = prev.unwrap_or_else(|| cfg.laptop_source.clone());
        if current == target_name {
            return false;
        }
        let Some(sources) = list_pipewire_nodes("sources").await else {
            return false;
        };
        let target = sources
            .iter()
            .find(|n| n.name == target_name)
            .or_else(|| sources.iter().find(|n| n.name == cfg.laptop_source));
        let Some(node) = target else {
            return false;
        };
        set_default_input(&node.object_id, &node.name).await
    }
}

pub fn is_protected_external_sink(sink_name: &str, glasses_match: &str, laptop_sink: &str) -> bool {
    if sink_name == laptop_sink {
        return false;
    }
    if matches_glasses_pattern(sink_name, glasses_match) {
        return false;
    }
    let lower = sink_name.to_lowercase();
    if lower.starts_with("bluez_output.")
        || lower.starts_with("raop_sink.")
        || lower.contains("headphones")
        || lower.contains("headset")
        || lower.starts_with("alsa_output.usb-")
    {
        return true;
    }
    false
}

pub fn is_protected_external_source(
    source_name: &str,
    glasses_match: &str,
    laptop_source: &str,
) -> bool {
    if source_name == laptop_source {
        return false;
    }
    if matches_glasses_pattern(source_name, glasses_match) {
        return false;
    }
    let lower = source_name.to_lowercase();
    if lower.starts_with("bluez_input.")
        || lower.contains("headset")
        || lower.starts_with("alsa_input.usb-")
    {
        return true;
    }
    false
}

async fn pactl_default(subcmd: &str) -> Option<String> {
    let out = timeout(CMD_TIMEOUT, Command::new("pactl").arg(subcmd).output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

async fn list_pipewire_nodes(kind: &str) -> Option<Vec<PipeWireNode>> {
    let out = timeout(
        CMD_TIMEOUT,
        Command::new("pactl")
            .args(["--format=json", "list", kind])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_pactl_nodes(&out.stdout)
}

pub fn parse_pactl_nodes(json_bytes: &[u8]) -> Option<Vec<PipeWireNode>> {
    let arr: Vec<serde_json::Value> = serde_json::from_slice(json_bytes).ok()?;
    let mut nodes = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let obj_id = item
            .get("properties")
            .and_then(|p| p.get("object.id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .or_else(|| {
                item.get("index")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
            });
        if let Some(object_id) = obj_id {
            nodes.push(PipeWireNode {
                object_id,
                name: name.to_string(),
            });
        }
    }
    Some(nodes)
}

async fn set_default_output(node_id: &str, sink_name: &str) -> bool {
    if run_cmd(&[
        "omarchy".into(),
        "audio".into(),
        "output".into(),
        "set".into(),
        "default".into(),
        node_id.into(),
        sink_name.into(),
    ])
    .await
    {
        return true;
    }
    run_cmd(&["pactl".into(), "set-default-sink".into(), sink_name.into()]).await
}

async fn set_default_input(node_id: &str, source_name: &str) -> bool {
    if run_cmd(&[
        "omarchy".into(),
        "audio".into(),
        "input".into(),
        "set".into(),
        "default".into(),
        node_id.into(),
        source_name.into(),
    ])
    .await
    {
        return true;
    }
    run_cmd(&[
        "pactl".into(),
        "set-default-source".into(),
        source_name.into(),
    ])
    .await
}

// ---------------------------------------------------------------------------
// Head-Tracked 3D Parallax Desktop Supervisor (`holos-parallax` / `xreal-parallax`)
// ---------------------------------------------------------------------------

pub struct ParallaxManager {
    child: tokio::sync::Mutex<Option<Child>>,
    glass_marker: PathBuf,
    glass_owned: Mutex<bool>,
}

impl ParallaxManager {
    pub fn new() -> Self {
        Self::with_marker_path(default_glass_marker_path())
    }

    pub fn with_marker_path(glass_marker: PathBuf) -> Self {
        Self {
            child: tokio::sync::Mutex::new(None),
            glass_marker,
            glass_owned: Mutex::new(false),
        }
    }

    pub async fn cleanup_stale(&self) {
        let legacy = legacy_marker_path("xreal-sense.glass-owned");
        if self.glass_marker.exists() {
            restore_glass_from_marker(&self.glass_marker).await;
            eprintln!("holos: restored Hyprland decoration from stale floating_glass marker");
        } else if legacy.exists() {
            restore_glass_from_marker(&legacy).await;
            eprintln!("holos: restored Hyprland decoration from legacy floating_glass marker");
        }
    }

    pub async fn sync(&self, cfg: &ParallaxConfig, connected: bool) {
        let should_run = cfg.enabled && connected;
        let should_glass = should_run && cfg.floating_glass;

        {
            let mut guard = self.child.lock().await;
            if should_run {
                let alive = match guard.as_mut() {
                    Some(c) => matches!(c.try_wait(), Ok(None)),
                    None => false,
                };
                if !alive {
                    let spawned = Command::new("holos-parallax")
                        .kill_on_drop(true)
                        .spawn()
                        .or_else(|_| Command::new("xreal-parallax").kill_on_drop(true).spawn());
                    match spawned {
                        Ok(child) => {
                            eprintln!("holos: started parallax layer (style={})", cfg.style);
                            *guard = Some(child);
                        }
                        Err(e) => {
                            eprintln!("holos: failed to start parallax layer: {e}");
                            *guard = None;
                        }
                    }
                }
            } else if let Some(mut c) = guard.take() {
                let _ = c.start_kill();
                let _ = timeout(Duration::from_secs(1), c.wait()).await;
                eprintln!("holos: stopped parallax layer");
            }
        }

        self.sync_floating_glass(should_glass).await;
    }

    pub async fn stop(&self) {
        {
            let mut guard = self.child.lock().await;
            if let Some(mut c) = guard.take() {
                let _ = c.start_kill();
                let _ = timeout(Duration::from_secs(1), c.wait()).await;
                eprintln!("holos: stopped parallax layer");
            }
        }
        self.sync_floating_glass(false).await;
    }

    async fn sync_floating_glass(&self, want: bool) {
        let currently = *self.glass_owned.lock().unwrap();
        if want && !currently {
            let restore = snapshot_glass_options().await;
            let _ = fs::write(&self.glass_marker, restore.clone().unwrap_or_default());
            if hypr_eval(GLASS_ON_LUA).await {
                *self.glass_owned.lock().unwrap() = true;
                eprintln!("holos: enabled floating_glass Hyprland boost");
            } else {
                let _ = fs::remove_file(&self.glass_marker);
            }
        } else if !want && (currently || self.glass_marker.exists()) {
            *self.glass_owned.lock().unwrap() = false;
            restore_glass_from_marker(&self.glass_marker).await;
            eprintln!("holos: restored Hyprland decoration (floating_glass off)");
        }
    }
}

const GLASS_ON_LUA: &str = "hl.config({ general = { gaps_in = 8, gaps_out = 18 }, decoration = { rounding = 10, inactive_opacity = 0.90 } })";

async fn hypr_eval(lua: &str) -> bool {
    run_cmd(&["hyprctl".into(), "eval".into(), lua.into()]).await
}

async fn cmd_stdout(argv: &[&str]) -> Option<String> {
    let (prog, args) = argv.split_first()?;
    let out = timeout(CMD_TIMEOUT, Command::new(prog).args(args).output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn glass_option_lua(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if let Some(css) = v.get("css").and_then(|c| c.as_str()) {
        let parts: Vec<&str> = css.split_whitespace().collect();
        if !parts.is_empty()
            && parts.iter().all(|p| *p == parts[0])
            && parts[0].parse::<f64>().is_ok()
        {
            return Some(parts[0].to_string());
        }
        return Some(format!("{:?}", css));
    }
    if let Some(i) = v.get("int").and_then(|i| i.as_i64()) {
        return Some(i.to_string());
    }
    if let Some(f) = v.get("float").and_then(|f| f.as_f64()) {
        return Some(format!("{f}"));
    }
    None
}

async fn snapshot_glass_options() -> Option<String> {
    let mut vals = Vec::new();
    for opt in [
        "general:gaps_in",
        "general:gaps_out",
        "decoration:rounding",
        "decoration:inactive_opacity",
    ] {
        let json = cmd_stdout(&["hyprctl", "getoption", opt, "-j"]).await?;
        vals.push(glass_option_lua(&json)?);
    }
    Some(format!(
        "hl.config({{ general = {{ gaps_in = {}, gaps_out = {} }}, decoration = {{ rounding = {}, inactive_opacity = {} }} }})",
        vals[0], vals[1], vals[2], vals[3]
    ))
}

async fn restore_glass_from_marker(marker: &std::path::Path) {
    let saved = fs::read_to_string(marker).unwrap_or_default();
    let _ = fs::remove_file(marker);
    let lua = saved.trim();
    if lua.starts_with("hl.config(") {
        if hypr_eval(lua).await {
            return;
        }
    }
    let _ = run_cmd(&["hyprctl".into(), "reload".into()]).await;
}

impl Default for ParallaxManager {
    fn default() -> Self {
        Self::new()
    }
}

fn default_glass_marker_path() -> PathBuf {
    runtime_marker_path("holos.glass-owned")
}

// ---------------------------------------------------------------------------
// Core Take-Off & Put-On Action Runners
// ---------------------------------------------------------------------------

pub async fn run_take_off_actions(
    cfg: &TakeOffActions,
    idle: &IdleManager,
    audio: &AudioManager,
) -> Vec<String> {
    let mut ran = Vec::new();

    if cfg.pause_media {
        if pause_all_media().await {
            ran.push("pause_media".to_string());
        }
    }

    ran.extend(audio.route_to_laptop().await);

    if idle.release().await {
        ran.push("idle_allow".to_string());
    }

    if cfg.laptop_screen_on && !cfg.laptop_on_command.is_empty() {
        let was_off = is_laptop_screen_off().await;
        if run_cmd(&cfg.laptop_on_command).await {
            ran.push("laptop_screen_on".to_string());
            if was_off && cfg.lock_screen {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
    }

    if cfg.lock_screen && !cfg.lock_command.is_empty() {
        if !is_session_locked().await {
            if run_cmd(&cfg.lock_command).await {
                ran.push("lock_screen".to_string());
            }
        }
    }

    ran
}

pub async fn run_put_on_actions(
    cfg: &PutOnActions,
    idle: &IdleManager,
    audio: &AudioManager,
) -> Vec<String> {
    let mut ran = Vec::new();
    let locked = is_session_locked().await;

    if !locked && idle.acquire().await {
        ran.push("idle_inhibit".to_string());
    }

    ran.extend(audio.route_to_glasses().await);

    if !locked && cfg.laptop_screen_off_if_auto && !cfg.laptop_off_command.is_empty() {
        if xreal_auto_enabled() && !is_mirror_enabled().await {
            if run_cmd(&cfg.laptop_off_command).await {
                ran.push("laptop_screen_off".to_string());
            }
        }
    }

    ran
}

pub async fn run_initial_worn_actions(idle: &IdleManager, audio: &AudioManager) -> Vec<String> {
    let mut ran = Vec::new();
    if !is_session_locked().await && idle.acquire().await {
        ran.push("idle_inhibit".to_string());
    }
    ran.extend(audio.route_to_glasses().await);
    ran
}

pub async fn run_disconnect_cleanup(idle: &IdleManager, audio: &AudioManager) -> Vec<String> {
    let mut ran = Vec::new();
    if idle.release().await {
        ran.push("idle_allow".to_string());
    }
    ran.extend(audio.route_to_laptop().await);
    ran
}

pub fn xreal_auto_enabled() -> bool {
    let state_dir = env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".local").join("state")
        });
    let holos_path = state_dir.join("holos").join("auto");
    let legacy_path = state_dir.join("xreal").join("auto");
    let chosen = if holos_path.exists() {
        holos_path
    } else {
        legacy_path
    };
    match fs::read_to_string(chosen) {
        Ok(val) => val.trim() == "on",
        Err(_) => true,
    }
}

async fn is_mirror_enabled() -> bool {
    let res = timeout(
        CMD_TIMEOUT,
        Command::new("omarchy-hyprland-toggle-enabled")
            .arg("internal-monitor-mirror")
            .status(),
    )
    .await;
    matches!(res, Ok(Ok(status)) if status.success())
}

async fn is_laptop_screen_off() -> bool {
    let res = timeout(
        CMD_TIMEOUT,
        Command::new("omarchy-hyprland-toggle-enabled")
            .arg("internal-monitor-disable")
            .status(),
    )
    .await;
    matches!(res, Ok(Ok(status)) if status.success())
}

async fn is_session_locked() -> bool {
    let res = timeout(
        CMD_TIMEOUT,
        Command::new("omarchy-hyprland-session-locked").status(),
    )
    .await;
    matches!(res, Ok(Ok(status)) if status.success())
}

async fn pause_all_media() -> bool {
    match timeout(
        CMD_TIMEOUT,
        Command::new("playerctl").args(["-a", "pause"]).status(),
    )
    .await
    {
        Ok(Ok(st)) if st.success() => return true,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(Ok(_)) => return true,
        _ => {}
    }

    let list = timeout(
        CMD_TIMEOUT,
        Command::new("busctl")
            .args(["--user", "list", "--no-legend", "--acquired"])
            .output(),
    )
    .await;

    let Ok(Ok(out)) = list else {
        return false;
    };
    if !out.status.success() {
        return false;
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut paused_any = false;
    for line in stdout.lines() {
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        let call = timeout(
            CMD_TIMEOUT,
            Command::new("busctl")
                .args([
                    "--user",
                    "call",
                    name,
                    "/org/mpris/MediaPlayer2",
                    "org.mpris.MediaPlayer2.Player",
                    "Pause",
                ])
                .status(),
        )
        .await;
        if matches!(call, Ok(Ok(st)) if st.success()) {
            paused_any = true;
        }
    }
    paused_any
}

async fn run_cmd(argv: &[String]) -> bool {
    let Some((prog, args)) = argv.split_first() else {
        return false;
    };
    match timeout(CMD_TIMEOUT, Command::new(prog).args(args).status()).await {
        Ok(Ok(status)) => {
            if !status.success() {
                eprintln!("holos: action `{}` exited with {}", argv.join(" "), status);
            }
            status.success()
        }
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound && prog == "holos-display" => {
            // Backwards-compatible fallback to `xreal` if `holos-display` isn't linked yet.
            match timeout(CMD_TIMEOUT, Command::new("xreal").args(args).status()).await {
                Ok(Ok(st)) => st.success(),
                _ => false,
            }
        }
        Ok(Err(e)) => {
            eprintln!("holos: failed to spawn `{}`: {e}", argv.join(" "));
            false
        }
        Err(_) => {
            eprintln!("holos: action `{}` timed out", argv.join(" "));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_external_sinks_while_matching_all_supported_glasses_brands() {
        let laptop = "audio_effect.j316-convolver";
        let pattern = "XREAL|VITURE|Rokid|RayNeo";
        assert!(!is_protected_external_sink(laptop, pattern, laptop));
        assert!(!is_protected_external_sink(
            "alsa_output.usb-XREAL_XREAL_1S-05.analog-stereo",
            pattern,
            laptop
        ));
        assert!(!is_protected_external_sink(
            "alsa_output.usb-VITURE_Pro_XR-01.analog-stereo",
            pattern,
            laptop
        ));
        assert!(!is_protected_external_sink(
            "alsa_output.usb-Rokid_Max-01.analog-stereo",
            pattern,
            laptop
        ));
        assert!(is_protected_external_sink(
            "bluez_output.AA_BB_CC_DD_EE_FF.1",
            pattern,
            laptop
        ));
        assert!(is_protected_external_sink(
            "raop_sink.MacBook.192.168.0.10.7000",
            pattern,
            laptop
        ));
        assert!(is_protected_external_sink(
            "alsa_output.platform-sound.HiFi__Headphones__sink",
            pattern,
            laptop
        ));
        assert!(is_protected_external_sink(
            "alsa_output.usb-Schiit_Modi-00.analog-stereo",
            pattern,
            laptop
        ));
    }

    #[test]
    fn floating_glass_snapshot_values() {
        assert_eq!(
            glass_option_lua(r#"{"option": "general:gaps_in", "css": "5 5 5 5", "set": true }"#)
                .as_deref(),
            Some("5")
        );
        assert_eq!(
            glass_option_lua(
                r#"{"option": "general:gaps_out", "css": "10 0 10 0", "set": true }"#
            )
            .as_deref(),
            Some("\"10 0 10 0\"")
        );
        assert_eq!(
            glass_option_lua(r#"{"option": "decoration:rounding", "int": 0, "set": true }"#)
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            glass_option_lua(
                r#"{"option": "decoration:inactive_opacity", "float": 1.000000, "set": false }"#
            )
            .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn parses_pipewire_object_id_from_pactl_json() {
        let sample = br#"[
          {"index": 94, "name": "audio_effect.j316-convolver", "properties": {"object.id": "87"}},
          {"index": 521, "name": "alsa_output.usb-XREAL_XREAL_1S-05.analog-stereo", "properties": {"object.id": "151"}}
        ]"#;
        let nodes = parse_pactl_nodes(sample).unwrap();
        assert_eq!(
            nodes,
            vec![
                PipeWireNode {
                    object_id: "87".into(),
                    name: "audio_effect.j316-convolver".into()
                },
                PipeWireNode {
                    object_id: "151".into(),
                    name: "alsa_output.usb-XREAL_XREAL_1S-05.analog-stereo".into()
                },
            ]
        );
    }
}
