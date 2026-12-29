use clap::{Parser, Subcommand};
use holos::acoustic::{
    AcousticMode, capture as acoustic_capture,
    profile::{AcousticProfile, sanitize_sound_name},
    train::{TrainOptions, render_vu_bar, run_local_meter, run_train_wizard},
};
use holos::config::AppConfig;
use holos::control::{
    AutoShutdown, DimmerMode, GlassesCommand, GlassesControlClient, GlassesState, ScreenStepResult,
    dm_to_m, execute_when_ready, parse_distance_dm, parse_screen_step, parse_size_pct,
};
use holos::daemon::run_daemon;
use holos::drivers::{
    discover_all, execute_any_glasses_command, query_any_glasses_state, supported_catalog,
};
use holos::firmware::{self, FirmwareSupport};
use holos::hands::{HandsMode, default_models_dir, models_ready, setup_models, v4l2};
use holos::probe::{ProbeOptions, default_probe_port, run_probe};
use holos::profiles::{ProfileStore, apply_profile, capture_live_profile, slugify_profile_id};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

#[derive(Parser)]
#[command(
    name = "holos",
    version,
    about = "Unified multi-brand AR glasses daemon, standalone camera hand-gesture engine, and spatial platform"
)]
struct Cli {
    /// Override path to Unix socket (default: $XDG_RUNTIME_DIR/holos.sock)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Override path to config.toml (default: ~/.config/holos/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the unified Holos background daemon (`holosd.service`)
    Daemon,
    /// Print current glasses, worn, pose, and hand-tracking status from the daemon
    Status {
        /// Human-readable summary instead of JSON
        #[arg(long, short = 'H')]
        human: bool,
        /// Pretty-print JSON output
        #[arg(long)]
        pretty: bool,
    },
    /// Stream live JSON lines (or human readout) from the running daemon
    Watch {
        /// Target update rate in Hz (0 for events only)
        #[arg(long)]
        rate: Option<f64>,
        /// Only emit discrete events (connected, disconnected, worn_changed, gesture_triggered, ...)
        #[arg(long)]
        events_only: bool,
        /// Live human-readable single-line readout instead of JSON lines
        #[arg(long, short = 'H')]
        human: bool,
    },
    /// Zero the relative yaw/pitch/roll orientation reference on the running daemon
    Recenter,
    /// Reset online gyro bias estimation on the running daemon
    Recalibrate,
    /// Read or update Holos configuration (`holos config [get|set]`)
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// Query or safely control connected AR glasses hardware (XREAL, VITURE, Rokid, RayNeo)
    Glasses {
        #[command(subcommand)]
        action: GlassesCmd,
    },
    /// Control standalone & AR camera hand-tracking and gestures (works with or without glasses)
    Hands {
        #[command(subcommand)]
        action: HandsCmd,
    },
    /// Control offline non-language vocal & mouth-sound triggers (click, double-click, pop, hiss)
    Acoustic {
        #[command(subcommand)]
        action: AcousticCmd,
    },
    /// Inspect supported multi-brand AR glasses drivers and currently detected hardware
    Drivers {
        #[command(subcommand)]
        action: Option<DriversCmd>,
    },
    /// Manage named presets (optics, spatial mode, display, parallax & hand tracking)
    Profile {
        #[command(subcommand)]
        action: ProfileCmd,
    },
    /// Guided official-OTA firmware checker, safety preflight, maintenance mode, and verification
    Firmware {
        #[command(subcommand)]
        action: FirmwareCmd,
    },
    /// Launch a 3D/2.5D Holofact via `holofact-view`
    View {
        /// Arguments forwarded directly to `holofact-view`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Read-only live diagnostic probe against an XREAL X1 TCP stream
    Probe {
        /// Capture duration in seconds
        #[arg(long, short = 'd', default_value_t = 5.0)]
        duration: f64,
        /// Optional explicit glasses IPv4 (default: auto-discover USB vendor 3318)
        #[arg(long)]
        host: Option<Ipv4Addr>,
        /// TCP port (default: 52998)
        #[arg(long, default_value_t = default_probe_port())]
        port: u16,
        /// Also passively listen on port 52999 (strictly read-only, 0 bytes written)
        #[arg(long)]
        sniff_control: bool,
        /// Optional file path to save raw TCP bytes for offline inspection
        #[arg(long)]
        raw_dump: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print effective configuration as TOML (default) or JSON
    Get {
        /// Output JSON instead of TOML
        #[arg(long)]
        json: bool,
    },
    /// Update a config key, save config.toml, and hot-reload the running daemon
    Set {
        /// Dotted key (e.g. hands.enabled, hands.mode, worn.off_delay_secs, parallax.style)
        key: String,
        /// New value
        value: String,
    },
}

#[derive(Subcommand)]
enum GlassesCmd {
    /// Query live hardware settings and device info from connected AR glasses
    Status {
        #[arg(long, short = 'H')]
        human: bool,
        #[arg(long)]
        pretty: bool,
    },
    /// Set one allowlisted glasses hardware setting
    Set {
        setting: String,
        value: String,
        #[arg(long)]
        osd: bool,
    },
    /// Step a numeric glasses setting cleanly (ideal for keyboard keys & wrist dial)
    Step {
        setting: String,
        #[arg(allow_negative_numbers = true)]
        direction: String,
        #[arg(long)]
        osd: bool,
    },
    /// Recenter the glasses' spatial view and host relative pose
    Recenter,
}

#[derive(Subcommand)]
enum HandsCmd {
    /// Show current hand-tracking state, camera status, and model availability
    Status {
        #[arg(long, short = 'H')]
        human: bool,
    },
    /// Enable camera hand tracking (works standalone on bare laptop or with glasses)
    On {
        /// Interaction mode: desktop, spatial, or passthrough
        #[arg(long)]
        mode: Option<String>,
        /// Also persist enabled state to config.toml
        #[arg(long)]
        save: bool,
    },
    /// Disable camera hand tracking immediately (releases webcam & turns LED off)
    Off {
        #[arg(long)]
        save: bool,
    },
    /// Toggle camera hand tracking on/off (ideal for a Hyprland hotkey)
    Toggle {
        #[arg(long)]
        osd: bool,
    },
    /// Switch hand gesture mode: desktop (laptop shortcuts), spatial (3D CAD/Holofacts), passthrough
    Mode {
        mode: String,
        #[arg(long)]
        save: bool,
    },
    /// Download Apache-2.0 MediaPipe ONNX hand models (~7.8 MB) to ~/.local/share/holos/models
    Setup,
    /// List available V4L2 capture cameras
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Live terminal visualizer for hands, pinch ratio, and detected gestures
    Test,
}

#[derive(Subcommand)]
enum AcousticCmd {
    /// Show current acoustic trigger status, active mic, noise floor, and trained sounds
    Status {
        #[arg(long, short = 'H')]
        human: bool,
    },
    /// Enable acoustic mouth-sound triggers (works standalone on bare laptop or with glasses)
    On {
        /// Interaction mode: desktop, spatial, or passthrough
        #[arg(long)]
        mode: Option<String>,
        /// Show an Omarchy OSD confirmation banner
        #[arg(long)]
        osd: bool,
        /// Also persist enabled state to config.toml
        #[arg(long)]
        save: bool,
    },
    /// Disable acoustic triggers immediately (closes microphone stream)
    Off {
        #[arg(long)]
        osd: bool,
        #[arg(long)]
        save: bool,
    },
    /// Toggle acoustic triggers on/off (ideal for a Hyprland hotkey)
    Toggle {
        #[arg(long)]
        osd: bool,
        #[arg(long)]
        save: bool,
    },
    /// Switch acoustic mode: desktop (laptop shortcuts), spatial (3D Holofacts/CAD), passthrough
    Mode {
        mode: String,
        #[arg(long)]
        save: bool,
    },
    /// List available PipeWire / PulseAudio microphone input sources
    Devices {
        #[arg(long)]
        json: bool,
        /// Also include `.monitor` output monitor sources
        #[arg(long)]
        all: bool,
    },
    /// Calibrate a personal sound class (`click`, `pop`, `hiss`, `whistle`, `keyboard`/`noise`, or custom)
    Train {
        /// Sound name (e.g. click, pop, hiss, whistle, keyboard, snap)
        sound: String,
        /// Number of calibration samples to record (3..=40)
        #[arg(long, short = 'n', default_value_t = 12)]
        samples: usize,
        /// Explicit PipeWire source name (defaults to config `acoustic.device` / system default mic)
        #[arg(long)]
        device: Option<String>,
        /// Force sustained-hold calibration mode instead of discrete transient
        #[arg(long)]
        sustained: bool,
        /// Append new samples to existing calibration instead of replacing
        #[arg(long)]
        append: bool,
        /// Remove this sound class from the personal profile
        #[arg(long)]
        clear: bool,
    },
    /// Control daemon-hosted in-app calibration over holos.sock (used by Rune panel & scripts)
    Calibrate {
        #[command(subcommand)]
        action: AcousticCalibrateCmd,
    },
    /// Inspect or manage your local calibrated acoustic sound profile
    Profile {
        #[command(subcommand)]
        action: Option<AcousticProfileCmd>,
    },
    /// Live terminal VU meter, noise-floor gauge, and real-time trigger event readout
    Test {
        /// Capture directly in this terminal instead of reading from the daemon socket
        #[arg(long)]
        local: bool,
        /// Optional explicit PipeWire source when using `--local`
        #[arg(long)]
        device: Option<String>,
    },
}

#[derive(Subcommand)]
enum AcousticCalibrateCmd {
    /// Start daemon-hosted guided calibration for one sound (`click`, `pop`, `keyboard`, `hiss`, ...)
    Start {
        /// Sound name to calibrate (e.g. click, pop, keyboard, hiss)
        sound: String,
        /// Number of samples to collect (3..=40)
        #[arg(long, short = 'n')]
        samples: Option<usize>,
        /// Force sustained-hold calibration mode
        #[arg(long)]
        sustained: bool,
        /// Append samples instead of replacing existing calibration
        #[arg(long)]
        append: bool,
    },
    /// Cancel an active daemon-hosted calibration session
    Cancel,
}

#[derive(Subcommand)]
enum AcousticProfileCmd {
    /// List all trained sound classes in ~/.local/share/holos/acoustic/profile.json
    List {
        #[arg(long)]
        json: bool,
    },
    /// Delete one trained sound class
    Delete { sound: String },
    /// Clear the entire personal acoustic profile (falls back to built-in detectors)
    Reset,
}

#[derive(Subcommand)]
enum DriversCmd {
    /// List all supported multi-brand AR glasses models (XREAL, VITURE, Rokid, RayNeo)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Detect currently attached AR glasses across USB Ethernet and USB HID
    Detect {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ProfileCmd {
    List {
        #[arg(long)]
        json: bool,
    },
    Save {
        name: String,
        #[arg(long, short = 'd', default_value = "")]
        description: String,
        #[arg(long)]
        id: Option<String>,
    },
    Apply {
        id: String,
    },
    Delete {
        id: String,
    },
}

#[derive(Subcommand)]
enum FirmwareCmd {
    /// Inspect connected glasses firmware inventory, support tier, and maintenance state
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Explicitly query official vendor OTA metadata and compare installed vs target versions
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Run automated Linux / Asahi safety pre-flight checks before an official firmware update
    Preflight {
        #[arg(long)]
        json: bool,
    },
    /// Enter exclusive cross-process firmware maintenance mode (quiesces holosd & holds sleep inhibit)
    Prepare {
        /// Acknowledge destructive v1.8.1-only recovery and potential Linux/audio regressions
        #[arg(long)]
        acknowledge_risk: bool,
        /// Prepare for official recovery portal instead of normal upgrade
        #[arg(long)]
        recovery: bool,
        #[arg(long)]
        json: bool,
    },
    /// Open the allowlisted official vendor WebHID portal in an isolated native browser on eDP
    Open {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        recovery: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run strictly read-only post-upgrade verification (USB, Ethernet, IMU 52998, RPC 52999, audio)
    Verify {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        standalone: bool,
        #[arg(long)]
        json: bool,
    },
    /// Release firmware maintenance mode after verification and resume normal Holos operation
    Finish {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a firmware maintenance session (requires --force after vendor browser handoff)
    Cancel {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Play a gentle low-volume left/right stereo chime on the XREAL audio sink
    AudioTest {
        #[arg(long)]
        json: bool,
    },
    /// Internal long-lived lock holder wrapped in systemd-inhibit
    #[command(name = "_guard", hide = true)]
    Guard {
        #[arg(long)]
        session: String,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let cfg_path = cli
        .config
        .clone()
        .unwrap_or_else(AppConfig::default_config_path);

    let mut cfg = match AppConfig::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("holos: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(sock) = cli.socket {
        cfg.daemon.socket_path = Some(sock);
    }
    let sock_path = cfg.resolved_socket_path();

    let res = match cli.command {
        Commands::Daemon => run_daemon(cfg, cli.config).await,
        Commands::Status { human, pretty } => cmd_status(&sock_path, human, pretty).await,
        Commands::Watch {
            rate,
            events_only,
            human,
        } => cmd_watch(&sock_path, rate, events_only, human).await,
        Commands::Recenter => cmd_simple(&sock_path, "recenter").await,
        Commands::Recalibrate => cmd_simple(&sock_path, "recalibrate").await,
        Commands::Config { action } => cmd_config(action, &mut cfg, &cfg_path, &sock_path).await,
        Commands::Glasses { action } => cmd_glasses(action, &cfg, &sock_path).await,
        Commands::Hands { action } => cmd_hands(action, &mut cfg, &cfg_path, &sock_path).await,
        Commands::Acoustic { action } => {
            cmd_acoustic(action, &mut cfg, &cfg_path, &sock_path).await
        }
        Commands::Drivers { action } => cmd_drivers(action, cfg.daemon.imu_port),
        Commands::Profile { action } => cmd_profile(action, &mut cfg, &cfg_path, &sock_path).await,
        Commands::Firmware { action } => cmd_firmware(action, &sock_path).await,
        Commands::View { args } => cmd_view(&args).await,
        Commands::Probe {
            duration,
            host,
            port,
            sniff_control,
            raw_dump,
        } => match firmware::maintenance::assert_hardware_access_allowed() {
            Err(e) => Err(e),
            Ok(()) => {
                run_probe(ProbeOptions {
                    duration_secs: duration,
                    host,
                    port,
                    sniff_control,
                    raw_dump,
                })
                .await
            }
        },
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("holos: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn connect_daemon(sock_path: &PathBuf) -> Result<UnixStream, String> {
    if let Ok(Ok(stream)) = timeout(Duration::from_secs(2), UnixStream::connect(sock_path)).await {
        return Ok(stream);
    }
    // Seamless fallback to legacy socket path if an older daemon is still running.
    let legacy = AppConfig::legacy_socket_path();
    if &legacy != sock_path {
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(1), UnixStream::connect(&legacy)).await
        {
            return Ok(stream);
        }
    }
    Err(format!(
        "Cannot connect to Holos daemon at {}. Is holosd.service running?",
        sock_path.display()
    ))
}

async fn read_daemon_state(sock_path: &PathBuf) -> Result<serde_json::Value, String> {
    let stream = connect_daemon(sock_path).await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .map_err(|_| "Timed out reading status from daemon".to_string())?
        .map_err(|e| format!("Read error: {e}"))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("Daemon closed connection without returning status".to_string());
    }
    serde_json::from_str(trimmed).map_err(|e| format!("Invalid JSON: {e}"))
}

async fn cmd_status(sock_path: &PathBuf, human: bool, pretty: bool) -> Result<(), String> {
    let v = read_daemon_state(sock_path).await?;
    if human {
        print_human_status(&v);
    } else if pretty {
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
    } else {
        println!("{}", serde_json::to_string(&v).unwrap());
    }
    Ok(())
}

async fn cmd_watch(
    sock_path: &PathBuf,
    rate: Option<f64>,
    events_only: bool,
    human: bool,
) -> Result<(), String> {
    let stream = connect_daemon(sock_path).await?;
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    if events_only || rate.is_some() {
        let sub = serde_json::json!({
            "cmd": "subscribe",
            "events_only": events_only,
            "rate_hz": rate,
        });
        let payload = format!("{sub}\n");
        w.write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("Write error: {e}"))?;
    }

    let mut line = String::new();
    let mut stdout = std::io::stdout();
    loop {
        line.clear();
        let n = tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            res = reader.read_line(&mut line) => res.map_err(|e| format!("Read error: {e}"))?,
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if human {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                match v["type"].as_str() {
                    Some("ack") => continue,
                    Some("event") => {
                        println!(
                            "\n[event] {} worn={} detail={}",
                            v["event"].as_str().unwrap_or("?"),
                            v["worn"].as_str().unwrap_or("-"),
                            v["detail"].as_str().unwrap_or("-"),
                        );
                    }
                    Some("state") => {
                        print_human_inline(&v);
                        let _ = stdout.flush();
                    }
                    _ => {}
                }
            }
        } else {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if v["type"].as_str() == Some("ack") {
                    continue;
                }
            }
            if writeln!(stdout, "{trimmed}").is_err() {
                break;
            }
            let _ = stdout.flush();
        }
    }
    if human {
        println!();
    }
    Ok(())
}

async fn send_daemon_json(sock_path: &PathBuf, payload: &serde_json::Value, expect_cmd: &str) -> Result<(), String> {
    let stream = connect_daemon(sock_path).await?;
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    let req = format!("{payload}\n");
    w.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("Write error: {e}"))?;

    let mut line = String::new();
    for _ in 0..8 {
        line.clear();
        let n = timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .map_err(|_| "Timed out waiting for daemon ack".to_string())?
            .map_err(|e| format!("Read error: {e}"))?;
        if n == 0 {
            break;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            if v["type"].as_str() == Some("ack") && v["cmd"].as_str() == Some(expect_cmd) {
                if v["ok"].as_bool() == Some(true) {
                    return Ok(());
                }
                return Err(v["error"]
                    .as_str()
                    .unwrap_or("command failed")
                    .to_string());
            }
        }
    }
    Err("Did not receive ack from daemon".to_string())
}

async fn cmd_simple(sock_path: &PathBuf, cmd: &str) -> Result<(), String> {
    send_daemon_json(sock_path, &serde_json::json!({ "cmd": cmd }), cmd).await?;
    println!("{{\"ok\":true,\"cmd\":\"{cmd}\"}}");
    Ok(())
}

async fn try_notify_daemon(sock_path: &PathBuf, cmd: &str) -> bool {
    send_daemon_json(sock_path, &serde_json::json!({ "cmd": cmd }), cmd)
        .await
        .is_ok()
}

async fn cmd_hands(
    action: HandsCmd,
    cfg: &mut AppConfig,
    cfg_path: &std::path::Path,
    sock_path: &PathBuf,
) -> Result<(), String> {
    match action {
        HandsCmd::Status { human } => {
            let state = read_daemon_state(sock_path).await.ok();
            let cams = v4l2::list_cameras();
            let ready = models_ready();
            let hands_val = state
                .as_ref()
                .and_then(|v| v.get("hands").cloned())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "enabled": cfg.hands.enabled,
                        "active": false,
                        "mode": cfg.hands.mode.as_str(),
                        "source": "none",
                        "fps": 0.0,
                        "sleeping": false,
                        "models_ready": ready,
                        "hands": [],
                        "gesture": {"kind":"none","active":false}
                    })
                });
            if human {
                println!(
                    "Holos Hands  : {} (mode={}, source={}, fps={:.1}{})",
                    if hands_val["enabled"].as_bool().unwrap_or(false) {
                        "ON"
                    } else {
                        "OFF"
                    },
                    hands_val["mode"].as_str().unwrap_or("desktop"),
                    hands_val["source"].as_str().unwrap_or("none"),
                    hands_val["fps"].as_f64().unwrap_or(0.0),
                    if hands_val["sleeping"].as_bool().unwrap_or(false) {
                        ", sleeping 5Hz"
                    } else {
                        ""
                    }
                );
                println!(
                    "Models       : {} ({})",
                    if ready { "ready" } else { "missing — run `holos hands setup`" },
                    default_models_dir().display()
                );
                println!(
                    "Cameras      : {}",
                    if cams.is_empty() {
                        "none detected".into()
                    } else {
                        cams.iter()
                            .map(|c| format!("{} ({} [{}])", c.path, c.card, c.formats.join("/")))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                );
                if let Some(err) = hands_val.get("error").and_then(|e| e.as_str()) {
                    println!("Error        : {err}");
                }
            } else {
                let out = serde_json::json!({
                    "hands": hands_val,
                    "models_ready": ready,
                    "models_dir": default_models_dir(),
                    "cameras": cams,
                });
                println!("{out}");
            }
            Ok(())
        }
        HandsCmd::On { mode, save } => {
            let parsed_mode = match mode {
                Some(ref s) => Some(
                    HandsMode::parse_str(s)
                        .ok_or_else(|| format!("invalid mode '{s}' (use desktop, spatial, or passthrough)"))?,
                ),
                None => None,
            };
            if save {
                cfg.hands.enabled = true;
                if let Some(m) = parsed_mode {
                    cfg.hands.mode = m;
                }
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "saved": save,
                "cmd": "hands_set",
                "enabled": true,
                "mode": parsed_mode,
            });
            let daemon_ok = send_daemon_json(sock_path, &payload, "hands_set")
                .await
                .is_ok();
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "enabled": true,
                    "mode": parsed_mode.unwrap_or(cfg.hands.mode).as_str(),
                    "models_ready": models_ready(),
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        HandsCmd::Off { save } => {
            if save {
                cfg.hands.enabled = false;
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "saved": save,
                "cmd": "hands_set",
                "enabled": false,
            });
            let daemon_ok = send_daemon_json(sock_path, &payload, "hands_set")
                .await
                .is_ok();
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "enabled": false,
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        HandsCmd::Toggle { osd } => {
            let currently = read_daemon_state(sock_path)
                .await
                .ok()
                .and_then(|v| v["hands"]["enabled"].as_bool())
                .unwrap_or(cfg.hands.enabled);
            let next = !currently;
            let payload = serde_json::json!({
                "cmd": "hands_set",
                "enabled": next,
            });
            send_daemon_json(sock_path, &payload, "hands_set").await?;
            if osd {
                let msg = if next {
                    format!("Holos Hands: ON ({})", cfg.hands.mode.as_str())
                } else {
                    "Holos Hands: OFF".to_string()
                };
                spawn_detached("omarchy", &["osd", "-i", "display", "-m", &msg]);
            }
            println!("{}", serde_json::json!({ "ok": true, "enabled": next }));
            Ok(())
        }
        HandsCmd::Mode { mode, save } => {
            let parsed = HandsMode::parse_str(&mode)
                .ok_or_else(|| format!("invalid mode '{mode}' (use desktop, spatial, or passthrough)"))?;
            if save {
                cfg.hands.mode = parsed;
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "saved": save,
                "cmd": "hands_set",
                "mode": parsed,
            });
            let daemon_ok = send_daemon_json(sock_path, &payload, "hands_set")
                .await
                .is_ok();
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "mode": parsed.as_str(),
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        HandsCmd::Setup => {
            let dir = setup_models().await?;
            // Notify running daemon so `models_ready` refreshes and auto-starts if hands were enabled.
            let daemon_reloaded = send_daemon_json(
                sock_path,
                &serde_json::json!({ "cmd": "reload_config" }),
                "reload_config",
            )
            .await
            .is_ok();
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "models_dir": dir,
                    "models_ready": models_ready(),
                    "daemon_reloaded": daemon_reloaded,
                })
            );
            Ok(())
        }
        HandsCmd::Devices { json } => {
            let cams = v4l2::list_cameras();
            if json {
                println!("{}", serde_json::to_string(&cams).unwrap_or_else(|_| "[]".into()));
            } else if cams.is_empty() {
                println!("No V4L2 capture cameras found under /dev/video*");
            } else {
                for c in cams {
                    println!(
                        "{:<14} {:<24} driver={:<12} formats={}",
                        c.path,
                        c.card,
                        c.driver,
                        c.formats.join(",")
                    );
                }
            }
            Ok(())
        }
        HandsCmd::Test => {
            let stream = connect_daemon(sock_path).await?;
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(
                b"{\"cmd\":\"subscribe\",\"rate_hz\":30,\"events_only\":false,\"topics\":[\"hands\",\"gestures\"]}\n",
            )
            .await
            .map_err(|e| format!("Write error: {e}"))?;
            println!("Watching Holos hand stream (Ctrl+C to exit)...");
            let mut line = String::new();
            let mut stdout = std::io::stdout();
            loop {
                line.clear();
                let n = tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    res = reader.read_line(&mut line) => res.map_err(|e| format!("Read error: {e}"))?,
                };
                if n == 0 {
                    break;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    match v["type"].as_str() {
                        Some("event") if v["event"].as_str() == Some("gesture_triggered") => {
                            println!(
                                "\n[gesture] {}",
                                v["detail"].as_str().unwrap_or("-")
                            );
                        }
                        Some("state") => {
                            let h = &v["hands"];
                            let count = h["hands"].as_array().map(|a| a.len()).unwrap_or(0);
                            let g = h["gesture"]["kind"].as_str().unwrap_or("none");
                            let fps = h["fps"].as_f64().unwrap_or(0.0);
                            let pinch = h["hands"]
                                .get(0)
                                .and_then(|x| x["pinch_ratio"].as_f64())
                                .unwrap_or(0.0);
                            print!(
                                "\rhands={count} | mode={:<11} | gesture={:<16} | pinch={pinch:.2} | {fps:4.1} fps   ",
                                h["mode"].as_str().unwrap_or("?"),
                                g,
                            );
                            let _ = stdout.flush();
                        }
                        _ => {}
                    }
                }
            }
            println!();
            Ok(())
        }
    }
}

async fn cmd_acoustic(
    action: AcousticCmd,
    cfg: &mut AppConfig,
    cfg_path: &std::path::Path,
    sock_path: &PathBuf,
) -> Result<(), String> {
    match action {
        AcousticCmd::Status { human } => {
            let state = read_daemon_state(sock_path).await.ok();
            let sources = acoustic_capture::list_audio_sources(false);
            let prof = AcousticProfile::load_default();
            let profile_sounds = prof.positive_sound_names();
            let acoustic_val = state
                .as_ref()
                .and_then(|v| v.get("acoustic").cloned())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "enabled": cfg.acoustic.enabled,
                        "active": false,
                        "mode": cfg.acoustic.mode.as_str(),
                        "source": "none",
                        "listening": false,
                        "noise_floor_db": -65.0,
                        "level_db": -96.0,
                        "profile_sounds": profile_sounds,
                        "hold_duration_ms": 0,
                    })
                });
            if human {
                println!(
                    "Holos Acoustic: {} (mode={}, source={}, floor={:.1} dB)",
                    if acoustic_val["enabled"].as_bool().unwrap_or(false) {
                        "ON"
                    } else {
                        "OFF"
                    },
                    acoustic_val["mode"].as_str().unwrap_or("desktop"),
                    acoustic_val["source"].as_str().unwrap_or("none"),
                    acoustic_val["noise_floor_db"].as_f64().unwrap_or(-65.0),
                );
                println!(
                    "Profile       : {} ({})",
                    if prof.classes.is_empty() {
                        "built-in detectors only — personalize with `holos acoustic train click`"
                            .into()
                    } else {
                        prof.classes
                            .values()
                            .map(|c| {
                                format!(
                                    "{}({}{})",
                                    c.name,
                                    c.samples.len(),
                                    if c.negative { ", reject" } else { "" }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    },
                    AcousticProfile::default_path().display()
                );
                if let Some(last) = acoustic_val.get("last_trigger").filter(|v| v.is_object()) {
                    let act = last
                        .get("action")
                        .and_then(|v| v.as_str())
                        .map(|a| format!(" -> {a}"))
                        .unwrap_or_default();
                    println!(
                        "Last Trigger  : {} (conf={:.0}%, latency={} ms){act}",
                        last["sound"].as_str().unwrap_or("?"),
                        last["confidence"].as_f64().unwrap_or(0.0) * 100.0,
                        last["latency_ms"].as_u64().unwrap_or(0),
                    );
                }
                if let Some(hold) = acoustic_val.get("active_hold").and_then(|v| v.as_str()) {
                    println!(
                        "Active Hold   : {} ({} ms)",
                        hold,
                        acoustic_val["hold_duration_ms"].as_u64().unwrap_or(0)
                    );
                }
                println!(
                    "Microphones   : {}",
                    if sources.is_empty() {
                        "none detected".into()
                    } else {
                        sources
                            .iter()
                            .map(|s| {
                                format!(
                                    "{}{} ({})",
                                    if s.is_default { "*" } else { "" },
                                    s.name,
                                    s.description
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                );
                if let Some(err) = acoustic_val.get("error").and_then(|e| e.as_str()) {
                    println!("Error         : {err}");
                }
            } else {
                let out = serde_json::json!({
                    "acoustic": acoustic_val,
                    "profile_path": AcousticProfile::default_path(),
                    "profile_classes": prof.classes.len(),
                    "sources": sources,
                });
                println!("{out}");
            }
            Ok(())
        }
        AcousticCmd::On { mode, osd, save } => {
            let parsed_mode = match mode {
                Some(ref s) => Some(AcousticMode::parse_str(s).ok_or_else(|| {
                    format!("invalid mode '{s}' (use desktop, spatial, or passthrough)")
                })?),
                None => None,
            };
            if save {
                cfg.acoustic.enabled = true;
                if let Some(m) = parsed_mode {
                    cfg.acoustic.mode = m;
                }
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "cmd": "acoustic_set",
                "enabled": true,
                "mode": parsed_mode,
                "persisted": save,
            });
            let daemon_ok = match send_daemon_json(sock_path, &payload, "acoustic_set").await {
                Ok(()) => true,
                Err(e) if !save => return Err(e),
                Err(_) => false,
            };
            let eff_mode = parsed_mode.unwrap_or(cfg.acoustic.mode);
            if osd && daemon_ok {
                let msg = format!("Holos Acoustic: ON ({})", eff_mode.as_str());
                spawn_detached("omarchy", &["osd", "-i", "microphone", "-m", &msg]);
            } else if !daemon_ok {
                eprintln!(
                    "holos: saved acoustic.enabled = true to {}, but the Holos daemon is not reachable",
                    cfg_path.display()
                );
            }
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "enabled": true,
                    "mode": eff_mode.as_str(),
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        AcousticCmd::Off { osd, save } => {
            if save {
                cfg.acoustic.enabled = false;
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "cmd": "acoustic_set",
                "enabled": false,
                "persisted": save,
            });
            let daemon_ok = match send_daemon_json(sock_path, &payload, "acoustic_set").await {
                Ok(()) => true,
                Err(e) if !save => return Err(e),
                Err(_) => false,
            };
            if osd && daemon_ok {
                spawn_detached(
                    "omarchy",
                    &["osd", "-i", "microphone-muted", "-m", "Holos Acoustic: OFF"],
                );
            } else if !daemon_ok {
                eprintln!(
                    "holos: saved acoustic.enabled = false to {}, but could not confirm live daemon shutdown",
                    cfg_path.display()
                );
            }
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "enabled": false,
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        AcousticCmd::Toggle { osd, save } => {
            let currently = read_daemon_state(sock_path)
                .await?
                .get("acoustic")
                .and_then(|a| a["enabled"].as_bool())
                .unwrap_or(cfg.acoustic.enabled);
            let next = !currently;
            if save {
                cfg.acoustic.enabled = next;
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "cmd": "acoustic_set",
                "enabled": next,
                "persisted": save,
            });
            send_daemon_json(sock_path, &payload, "acoustic_set").await?;
            if osd {
                let (icon, msg) = if next {
                    (
                        "microphone",
                        format!("Holos Acoustic: ON ({})", cfg.acoustic.mode.as_str()),
                    )
                } else {
                    ("microphone-muted", "Holos Acoustic: OFF".to_string())
                };
                spawn_detached("omarchy", &["osd", "-i", icon, "-m", &msg]);
            }
            println!("{}", serde_json::json!({ "ok": true, "enabled": next }));
            Ok(())
        }
        AcousticCmd::Mode { mode, save } => {
            let parsed = AcousticMode::parse_str(&mode).ok_or_else(|| {
                format!("invalid mode '{mode}' (use desktop, spatial, or passthrough)")
            })?;
            if save {
                cfg.acoustic.mode = parsed;
                cfg.save(cfg_path)?;
            }
            let payload = serde_json::json!({
                "cmd": "acoustic_set",
                "mode": parsed,
                "persisted": save,
            });
            let daemon_ok = match send_daemon_json(sock_path, &payload, "acoustic_set").await {
                Ok(()) => true,
                Err(e) if !save => return Err(e),
                Err(_) => false,
            };
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "mode": parsed.as_str(),
                    "daemon_updated": daemon_ok,
                })
            );
            Ok(())
        }
        AcousticCmd::Devices { json, all } => {
            let sources = acoustic_capture::list_audio_sources(all);
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&sources).unwrap_or_else(|_| "[]".into())
                );
            } else if sources.is_empty() {
                println!("No PipeWire / PulseAudio capture sources found via `pactl`.");
            } else {
                for s in sources {
                    let star = if s.is_default { "*" } else { " " };
                    println!(
                        "{star} {:<44} {:<10} {} ({})",
                        s.name, s.state, s.description, s.sample_spec
                    );
                }
            }
            Ok(())
        }
        AcousticCmd::Train {
            sound,
            samples,
            device,
            sustained,
            append,
            clear,
        } => {
            // Pause live daemon acoustic dispatch during calibration so training clicks never
            // accidentally switch workspaces or trigger media commands.
            let was_live_enabled = if clear {
                false
            } else {
                read_daemon_state(sock_path)
                    .await
                    .ok()
                    .and_then(|v| v["acoustic"]["enabled"].as_bool())
                    .unwrap_or(false)
            };
            if was_live_enabled {
                let _ = send_daemon_json(
                    sock_path,
                    &serde_json::json!({ "cmd": "acoustic_set", "enabled": false }),
                    "acoustic_set",
                )
                .await;
            }

            let opts = TrainOptions {
                sound,
                samples,
                sustained: sustained.then_some(true),
                device,
                append,
                clear,
            };
            let acoustic_cfg = cfg.acoustic.clone();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_sig = stop.clone();
            let sig_task = tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                stop_sig.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let train_res =
                tokio::task::spawn_blocking(move || run_train_wizard(&opts, &acoustic_cfg, stop))
                    .await
                    .map_err(|e| format!("Calibration task failed: {e}"));
            sig_task.abort();

            let daemon_reloaded = try_notify_daemon(sock_path, "reload_config").await;
            if was_live_enabled {
                let _ = send_daemon_json(
                    sock_path,
                    &serde_json::json!({ "cmd": "acoustic_set", "enabled": true }),
                    "acoustic_set",
                )
                .await;
            }

            let summary = train_res??;
            if summary.samples_collected == 0 {
                println!(
                    "Cleared `{}` from {} (daemon_reloaded={})",
                    summary.sound,
                    summary.profile_path.display(),
                    daemon_reloaded
                );
            } else {
                println!(
                    "Saved `{}` ({} new, {} total samples · consistency {}%) -> {}",
                    summary.sound,
                    summary.samples_collected,
                    summary.total_samples,
                    summary.consistency_pct,
                    summary.profile_path.display()
                );
                if !summary.negative
                    && !matches!(
                        summary.sound.as_str(),
                        "click" | "pop" | "hiss" | "whistle"
                    )
                {
                    println!(
                        "Tip: bind `{}` in ~/.config/holos/config.toml under [acoustic.desktop_bindings.custom].",
                        summary.sound
                    );
                }
                if daemon_reloaded {
                    println!("Reloaded running Holos daemon with updated acoustic profile.");
                }
            }
            Ok(())
        }
        AcousticCmd::Calibrate { action } => match action {
            AcousticCalibrateCmd::Start {
                sound,
                samples,
                sustained,
                append,
            } => {
                let payload = serde_json::json!({
                    "cmd": "acoustic_calibrate_start",
                    "sound": sound,
                    "samples": samples,
                    "sustained": sustained.then_some(true),
                    "append": append,
                });
                send_daemon_json(sock_path, &payload, "acoustic_calibrate_start").await?;
                println!(
                    "{}",
                    serde_json::json!({ "ok": true, "calibrating": sound })
                );
                Ok(())
            }
            AcousticCalibrateCmd::Cancel => {
                let payload = serde_json::json!({
                    "cmd": "acoustic_calibrate_cancel",
                });
                send_daemon_json(sock_path, &payload, "acoustic_calibrate_cancel").await?;
                println!("{}", serde_json::json!({ "ok": true, "cancelled": true }));
                Ok(())
            }
        },
        AcousticCmd::Profile { action } => {
            let path = AcousticProfile::default_path();
            match action.unwrap_or(AcousticProfileCmd::List { json: false }) {
                AcousticProfileCmd::List { json } => {
                    let prof = AcousticProfile::load(&path)?;
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&prof).unwrap_or_else(|_| "{}".into())
                        );
                    } else if prof.classes.is_empty() {
                        println!(
                            "No personal sounds trained yet ({}).",
                            path.display()
                        );
                        println!(
                            "Train your mic in ~15 seconds with: `holos acoustic train click` or `holos acoustic train keyboard`"
                        );
                    } else {
                        println!(
                            "Profile: {} (source: {})",
                            path.display(),
                            prof.source_hint.as_deref().unwrap_or("any")
                        );
                        for c in prof.classes.values() {
                            let kind = if c.negative {
                                "reject"
                            } else if c.sustained {
                                "hold"
                            } else {
                                "trigger"
                            };
                            println!(
                                "  {:<16} {:<8} {:>2} samples  consistency {:>3.0}%",
                                c.name,
                                kind,
                                c.samples.len(),
                                c.consistency_score() * 100.0
                            );
                        }
                    }
                    Ok(())
                }
                AcousticProfileCmd::Delete { sound } => {
                    let canonical = sanitize_sound_name(&sound);
                    let mut prof = AcousticProfile::load(&path)?;
                    if prof.classes.remove(&canonical).is_none() {
                        return Err(format!("sound '{sound}' is not in the acoustic profile"));
                    }
                    prof.save(&path)?;
                    let reloaded = try_notify_daemon(sock_path, "reload_config").await;
                    println!(
                        "{}",
                        serde_json::json!({ "ok": true, "deleted": canonical, "reloaded": reloaded })
                    );
                    Ok(())
                }
                AcousticProfileCmd::Reset => {
                    let prof = AcousticProfile::default();
                    prof.save(&path)?;
                    let reloaded = try_notify_daemon(sock_path, "reload_config").await;
                    println!(
                        "{}",
                        serde_json::json!({ "ok": true, "reset": true, "reloaded": reloaded })
                    );
                    Ok(())
                }
            }
        }
        AcousticCmd::Test { local, device } => {
            let daemon_live = if local {
                false
            } else {
                read_daemon_state(sock_path)
                    .await
                    .ok()
                    .and_then(|v| v["acoustic"]["enabled"].as_bool())
                    .unwrap_or(false)
            };

            if !daemon_live {
                let acoustic_cfg = cfg.acoustic.clone();
                let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let stop_sig = stop.clone();
                let sig_task = tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    stop_sig.store(true, std::sync::atomic::Ordering::Relaxed);
                });
                let res = tokio::task::spawn_blocking(move || {
                    run_local_meter(&acoustic_cfg, device.as_deref(), stop)
                })
                .await
                .map_err(|e| format!("Local meter task failed: {e}"))?;
                sig_task.abort();
                return res;
            }

            let stream = connect_daemon(sock_path).await?;
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(
                b"{\"cmd\":\"subscribe\",\"rate_hz\":20,\"events_only\":false,\"topics\":[\"acoustic\"]}\n",
            )
            .await
            .map_err(|e| format!("Write error: {e}"))?;
            println!("Watching Holos daemon acoustic stream (Ctrl+C to exit; pass --local for direct capture)...");
            let mut line = String::new();
            let mut stdout = std::io::stdout();
            loop {
                line.clear();
                let n = tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    res = reader.read_line(&mut line) => res.map_err(|e| format!("Read error: {e}"))?,
                };
                if n == 0 {
                    break;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    match v["type"].as_str() {
                        Some("event") if v["event"].as_str() == Some("acoustic_triggered") => {
                            println!(
                                "\n[acoustic] {}",
                                v["detail"].as_str().unwrap_or("-")
                            );
                        }
                        Some("state") => {
                            let a = &v["acoustic"];
                            let lvl = a["level_db"].as_f64().unwrap_or(-96.0) as f32;
                            let flr = a["noise_floor_db"].as_f64().unwrap_or(-65.0) as f32;
                            let hold = a["active_hold"].as_str().unwrap_or("-");
                            let guard = a["suppressed_reason"]
                                .as_str()
                                .map(|g| format!(" [{g}]"))
                                .unwrap_or_default();
                            let bar = render_vu_bar(lvl, flr, lvl - flr >= 10.0);
                            print!(
                                "\r{bar} {:5.1} dB | floor {:5.1} | mode={:<11} | hold={:<8}{guard}   ",
                                lvl,
                                flr,
                                a["mode"].as_str().unwrap_or("?"),
                                hold,
                            );
                            let _ = stdout.flush();
                        }
                        _ => {}
                    }
                }
            }
            println!();
            Ok(())
        }
    }
}

fn cmd_drivers(action: Option<DriversCmd>, imu_port: u16) -> Result<(), String> {
    match action.unwrap_or(DriversCmd::Detect { json: false }) {
        DriversCmd::List { json } => {
            let cat = supported_catalog();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&cat).unwrap_or_else(|_| "[]".into())
                );
            } else {
                println!(
                    "{:<8} {:<30} {:<11} {:<8} {:<6} Capabilities",
                    "Brand", "Model", "USB ID", "Link", "IMU"
                );
                for m in cat {
                    let mut caps = Vec::new();
                    if m.capabilities.has_brightness {
                        caps.push("brightness");
                    }
                    if m.capabilities.has_dimmer {
                        caps.push("dimmer");
                    }
                    if m.capabilities.has_ultrawide {
                        caps.push("ultrawide");
                    }
                    if m.capabilities.has_screen_size {
                        caps.push("size/dist");
                    }
                    if m.capabilities.has_mode_3d {
                        caps.push("3D-SBS");
                    }
                    if m.capabilities.has_proximity_sensor {
                        caps.push("prox");
                    }
                    println!(
                        "{:<8} {:<30} {:04x}:{:04x}   {:<8} {:>4}Hz {}",
                        m.brand.display_name(),
                        m.model,
                        m.vendor_id,
                        m.product_id,
                        m.transport.as_str(),
                        m.imu_hz,
                        caps.join(", ")
                    );
                }
            }
            Ok(())
        }
        DriversCmd::Detect { json } => {
            let found = discover_all(imu_port);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&found).unwrap_or_else(|_| "[]".into())
                );
            } else if found.is_empty() {
                println!("No supported AR glasses currently connected.");
                println!("Run `holos drivers list` to see all supported brands (XREAL, VITURE, Rokid, RayNeo).");
            } else {
                for d in found {
                    println!(
                        "{} {} ({}:{}) via {} [{}] -> {}",
                        d.brand.display_name(),
                        d.model,
                        d.vendor_id,
                        d.product_id,
                        d.driver_name,
                        d.transport.as_str(),
                        d.peer
                    );
                }
            }
            Ok(())
        }
    }
}

async fn cmd_view(args: &[String]) -> Result<(), String> {
    let status = tokio::process::Command::new("holofact-view")
        .args(args)
        .status()
        .await
        .map_err(|e| format!("Failed to launch holofact-view: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("holofact-view exited with {status}"))
    }
}

async fn cmd_config(
    action: Option<ConfigCmd>,
    cfg: &mut AppConfig,
    cfg_path: &std::path::Path,
    sock_path: &PathBuf,
) -> Result<(), String> {
    match action {
        None | Some(ConfigCmd::Get { json: false }) => {
            let s = toml::to_string_pretty(cfg)
                .map_err(|e| format!("Failed to serialize config: {e}"))?;
            print!("{s}");
            Ok(())
        }
        Some(ConfigCmd::Get { json: true }) => {
            let s = serde_json::to_string(cfg)
                .map_err(|e| format!("Failed to serialize config: {e}"))?;
            println!("{s}");
            Ok(())
        }
        Some(ConfigCmd::Set { key, value }) => {
            cfg.set_key(&key, &value)?;
            cfg.save(cfg_path)?;
            let store_path = ProfileStore::default_path();
            if let Ok(mut store) = ProfileStore::load(&store_path) {
                if store.active.take().is_some() {
                    let _ = store.save(&store_path);
                }
            }
            let reloaded = try_notify_daemon(sock_path, "reload_config").await;
            let out = serde_json::json!({
                "ok": true,
                "key": key,
                "value": value,
                "reloaded": reloaded,
                "config": cfg,
            });
            println!("{out}");
            Ok(())
        }
    }
}

fn brightness_to_pct(level: u8, max_level: u8) -> u8 {
    let steps = (max_level as u32) + 1;
    let pct = (((level as u32) + 1) * 100 + steps / 2) / steps;
    pct.clamp(10, 100) as u8
}

async fn show_brightness_osd(level: u8, max_level: u8) {
    let pct = brightness_to_pct(level, max_level);
    spawn_detached(
        "omarchy",
        &["osd", "-i", "brightness", "-p", &pct.to_string()],
    );
}

async fn show_dimmer_osd(mode: DimmerMode) {
    let (label, pct) = match mode {
        DimmerMode::Clear => ("Holos Dimmer: Clear", "33"),
        DimmerMode::Shade => ("Holos Dimmer: Shade", "67"),
        DimmerMode::Theater => ("Holos Dimmer: Theater", "100"),
    };
    spawn_detached("omarchy", &["osd", "-i", "brightness", "-m", label, "-p", pct]);
}

const SIZE_STEP_PCT: i32 = 5;
const DISTANCE_STEP_DM: i32 = 5;

fn show_screen_osd(label: &str, step: Option<ScreenStepResult>) {
    let mut args = vec!["osd", "-i", "display", "-m", label];
    let pct = step.map(|r| {
        let span = r.max.saturating_sub(r.min).max(1) as u32;
        let pos = r.value.clamp(r.min, r.max) - r.min;
        (pos as u32 * 100 / span).to_string()
    });
    if let Some(ref p) = pct {
        args.extend(["-p", p.as_str()]);
    }
    spawn_detached("omarchy", &args);
}

fn spawn_detached(prog: &str, args: &[&str]) {
    let _ = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

struct CtrlLock(Option<std::fs::File>);

impl Drop for CtrlLock {
    fn drop(&mut self) {
        if let Some(ref f) = self.0 {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(f.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn acquire_ctrl_lock() -> Result<CtrlLock, String> {
    firmware::maintenance::assert_hardware_access_allowed()?;
    open_ctrl_lock(libc::LOCK_EX)
        .ok_or_else(|| "Could not acquire exclusive glasses control lock".to_string())
}

fn try_ctrl_lock(wait: std::time::Duration) -> Option<CtrlLock> {
    if firmware::maintenance::is_maintenance_active() {
        return None;
    }
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(l) = open_ctrl_lock(libc::LOCK_EX | libc::LOCK_NB) {
            return Some(l);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn open_ctrl_lock(op: libc::c_int) -> Option<CtrlLock> {
    use std::os::unix::io::AsRawFd;
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join("holos-ctrl.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
    if rc != 0 {
        return None;
    }
    Some(CtrlLock(Some(file)))
}

fn parse_bool_arg(val: &str) -> Result<bool, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" | "3d" | "sbs" => Ok(true),
        "false" | "0" | "off" | "no" | "2d" => Ok(false),
        _ => Err(format!("invalid boolean value '{val}'")),
    }
}

async fn cmd_glasses(
    action: GlassesCmd,
    cfg: &AppConfig,
    sock_path: &PathBuf,
) -> Result<(), String> {
    match action {
        GlassesCmd::Status { human, pretty } => {
            let _lock = acquire_ctrl_lock()?;
            let state = query_any_glasses_state().await;
            if human {
                print_human_glasses(&state);
            } else if pretty {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&state).unwrap_or_else(|_| "{}".into())
                );
            }
            Ok(())
        }
        GlassesCmd::Set {
            setting,
            value,
            osd,
        } => {
            if !cfg.glasses_control.enabled {
                return Err(
                    "glasses_control is disabled in config.toml ([glasses_control] enabled = false)"
                        .into(),
                );
            }
            let _lock = acquire_ctrl_lock()?;
            let key = setting.trim().to_ascii_lowercase();
            let cmd = match key.as_str() {
                "brightness" => {
                    let v = value
                        .trim()
                        .parse::<u8>()
                        .map_err(|_| format!("invalid brightness '{value}' (expected 0..=9)"))?;
                    GlassesCommand::Brightness(v)
                }
                "dimmer" | "dimming" | "ec" => {
                    let m = DimmerMode::parse_str(&value).ok_or_else(|| {
                        format!(
                            "invalid dimmer '{value}' (expected clear, shade, theater, or 0..2)"
                        )
                    })?;
                    GlassesCommand::Dimmer(m)
                }
                "color-temp" | "color_temp" | "colortemp" => {
                    let v = value
                        .trim()
                        .parse::<u8>()
                        .map_err(|_| format!("invalid color-temp '{value}' (expected 0..=8)"))?;
                    GlassesCommand::ColorTemp(v)
                }
                "size" | "screen-size" | "screen_size" => {
                    GlassesCommand::ScreenSize(parse_size_pct(&value)?)
                }
                "distance" | "screen-distance" | "screen_distance" => {
                    GlassesCommand::ScreenDistance(parse_distance_dm(&value)?)
                }
                "ultrawide" | "ultra-wide" => GlassesCommand::UltraWide(parse_bool_arg(&value)?),
                "stabilizer" | "eis" => GlassesCommand::Stabilizer(parse_bool_arg(&value)?),
                "mode-3d" | "mode_3d" | "3d" => GlassesCommand::Mode3d(parse_bool_arg(&value)?),
                "auto-shutdown" | "auto_shutdown" | "sleep" => {
                    let l = AutoShutdown::parse_str(&value).ok_or_else(|| {
                        format!(
                            "invalid auto-shutdown '{value}' (expected 30s, 5m, 10m, 20m, 1h, or never)"
                        )
                    })?;
                    GlassesCommand::AutoShutdown(l)
                }
                "proximity-sleep" | "proximity_sleep" | "proximity" => {
                    GlassesCommand::ProximitySleep(parse_bool_arg(&value)?)
                }
                other => {
                    return Err(format!(
                        "unknown setting '{other}' (supported: brightness, dimmer, color-temp, size, distance, ultrawide, stabilizer, mode-3d, auto-shutdown, proximity-sleep)"
                    ));
                }
            };

            execute_any_glasses_command(cmd).await?;
            drop(_lock);
            if osd {
                match cmd {
                    GlassesCommand::Brightness(v) => show_brightness_osd(v, 9).await,
                    GlassesCommand::Dimmer(m) => show_dimmer_osd(m).await,
                    GlassesCommand::ScreenSize(pct) => {
                        show_screen_osd(&format!("Holos size: {pct}%"), None);
                    }
                    GlassesCommand::ScreenDistance(dm) => {
                        show_screen_osd(&format!("Holos distance: {:.1} m", dm_to_m(dm)), None);
                    }
                    _ => {}
                }
            }
            let out = serde_json::json!({
                "ok": true,
                "setting": key,
                "value": value,
            });
            println!("{out}");
            Ok(())
        }
        GlassesCmd::Step {
            setting,
            direction,
            osd,
        } => {
            if !cfg.glasses_control.enabled {
                return Err(
                    "glasses_control is disabled in config.toml ([glasses_control] enabled = false)"
                        .into(),
                );
            }
            let Some(_lock) = try_ctrl_lock(std::time::Duration::from_millis(120)) else {
                println!("{}", serde_json::json!({ "ok": true, "skipped": "busy" }));
                return Ok(());
            };
            let key = setting.trim().to_ascii_lowercase();
            let dir = direction.trim().to_ascii_lowercase();
            let mut client = GlassesControlClient::connect_discovered().await?;
            match key.as_str() {
                "brightness" => {
                    let (level, max_level) = match dir.as_str() {
                        "up" | "+1" | "+" | "inc" => client.step_brightness(1).await?,
                        "down" | "-1" | "-" | "dec" => client.step_brightness(-1).await?,
                        "max" => {
                            let (_, m) = client.get_brightness().await?;
                            client.execute(GlassesCommand::Brightness(m)).await?;
                            (m, m)
                        }
                        "min" => {
                            let (_, m) = client.get_brightness().await?;
                            client.execute(GlassesCommand::Brightness(0)).await?;
                            (0, m)
                        }
                        other => {
                            let delta = other.parse::<i8>().map_err(|_| {
                                format!(
                                    "invalid step direction '{direction}' (use up, down, min, max, +1, -1)"
                                )
                            })?;
                            client.step_brightness(delta).await?
                        }
                    };
                    if osd {
                        show_brightness_osd(level, max_level).await;
                    }
                    let out = serde_json::json!({
                        "ok": true,
                        "setting": "brightness",
                        "level": level,
                        "max": max_level,
                        "percent": brightness_to_pct(level, max_level),
                    });
                    println!("{out}");
                    Ok(())
                }
                "dimmer" | "dimming" | "ec" => {
                    let mode = match dir.as_str() {
                        "up" | "+1" | "+" | "darker" => client.step_dimmer(1).await?,
                        "down" | "-1" | "-" | "lighter" | "clearer" => {
                            client.step_dimmer(-1).await?
                        }
                        "min" | "clear" => {
                            client.execute(GlassesCommand::Dimmer(DimmerMode::Clear)).await?;
                            DimmerMode::Clear
                        }
                        "max" | "theater" => {
                            client
                                .execute(GlassesCommand::Dimmer(DimmerMode::Theater))
                                .await?;
                            DimmerMode::Theater
                        }
                        _ => {
                            return Err(format!(
                                "invalid step direction '{direction}' (use up, down, min, max)"
                            ));
                        }
                    };
                    if osd {
                        show_dimmer_osd(mode).await;
                    }
                    let out = serde_json::json!({
                        "ok": true,
                        "setting": "dimmer",
                        "value": mode.as_str(),
                    });
                    println!("{out}");
                    Ok(())
                }
                "size" | "screen-size" | "screen_size" => {
                    let step = parse_screen_step(&dir, SIZE_STEP_PCT, 1.0)?;
                    let r = client.step_screen_size(step).await?;
                    if osd {
                        let inches = r.diagonal_in.map(|i| format!(" · {i}\"")).unwrap_or_default();
                        show_screen_osd(&format!("Holos size: {}%{inches}", r.value), Some(r));
                    }
                    let out = serde_json::json!({
                        "ok": true,
                        "setting": "size",
                        "percent": r.value,
                        "min": r.min,
                        "max": r.max,
                        "diagonal_in": r.diagonal_in,
                    });
                    println!("{out}");
                    Ok(())
                }
                "distance" | "screen-distance" | "screen_distance" => {
                    let step = parse_screen_step(&dir, DISTANCE_STEP_DM, 10.0)?;
                    let r = client.step_screen_distance(step).await?;
                    let meters = dm_to_m(r.value);
                    if osd {
                        show_screen_osd(&format!("Holos distance: {meters:.1} m"), Some(r));
                    }
                    let out = serde_json::json!({
                        "ok": true,
                        "setting": "distance",
                        "meters": meters,
                        "min": dm_to_m(r.min),
                        "max": dm_to_m(r.max),
                    });
                    println!("{out}");
                    Ok(())
                }
                other => Err(format!(
                    "unsupported step setting '{other}' (supported: brightness, dimmer, size, distance)"
                )),
            }
        }
        GlassesCmd::Recenter => {
            if !cfg.glasses_control.enabled {
                return Err(
                    "glasses_control is disabled in config.toml ([glasses_control] enabled = false)"
                        .into(),
                );
            }
            let lock = acquire_ctrl_lock()?;
            let _ = execute_when_ready(GlassesCommand::Recenter).await;
            drop(lock);
            let daemon_ok = try_notify_daemon(sock_path, "recenter").await;
            let out = serde_json::json!({
                "ok": true,
                "cmd": "recenter",
                "daemon_recentered": daemon_ok,
            });
            println!("{out}");
            Ok(())
        }
    }
}

async fn cmd_profile(
    action: ProfileCmd,
    cfg: &mut AppConfig,
    cfg_path: &std::path::Path,
    sock_path: &PathBuf,
) -> Result<(), String> {
    let store_path = ProfileStore::default_path();
    let mut store = ProfileStore::load(&store_path)?;

    match action {
        ProfileCmd::List { json } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&store).unwrap_or_else(|_| "{}".into())
                );
            } else if store.profiles.is_empty() {
                println!("No profiles saved yet. Save your live settings with:");
                println!("  holos profile save \"Current\"");
            } else {
                for (id, p) in &store.profiles {
                    let marker = if store.active.as_deref() == Some(id.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    let mut chips = Vec::new();
                    if let Some(b) = p.brightness {
                        chips.push(format!("bri {b}/9"));
                    }
                    if let Some(d) = p.dimmer {
                        chips.push(d.as_str().to_string());
                    }
                    if let Some(sz) = p.screen_size_pct {
                        chips.push(format!("size {sz}%"));
                    }
                    if let Some(m) = p.screen_distance_m {
                        chips.push(format!("{m:.1} m"));
                    }
                    if let Some(uw) = p.ultrawide {
                        chips.push(if uw { "21:9".into() } else { "16:10".into() });
                    }
                    if let Some(st) = p.stabilizer {
                        chips.push(if st { "stab on".into() } else { "stab off".into() });
                    }
                    if let Some(ref sc) = p.scale {
                        chips.push(format!("{sc}x"));
                    }
                    if let Some(ref r) = p.rate {
                        chips.push(r.clone());
                    }
                    if let Some(ref th) = p.omarchy_theme {
                        chips.push(format!("theme {th}"));
                    }
                    if p.parallax_enabled == Some(true) {
                        chips.push(format!(
                            "3D {}",
                            p.parallax_style.as_deref().unwrap_or("wallpaper")
                        ));
                    }
                    if p.hands_enabled == Some(true) {
                        chips.push(format!(
                            "hands {}",
                            p.hands_mode.unwrap_or(HandsMode::Desktop).as_str()
                        ));
                    }
                    if p.acoustic_enabled == Some(true) {
                        chips.push(format!(
                            "acoustic {}",
                            p.acoustic_mode.unwrap_or(AcousticMode::Desktop).as_str()
                        ));
                    }
                    println!(
                        "{marker} {id:16} {:18} [{}]{}",
                        p.name,
                        chips.join(" · "),
                        if p.description.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", p.description)
                        }
                    );
                }
            }
            Ok(())
        }
        ProfileCmd::Save {
            name,
            description,
            id,
        } => {
            let slug = id
                .map(|s| slugify_profile_id(&s))
                .unwrap_or_else(|| slugify_profile_id(&name));
            if slug.is_empty() {
                return Err("profile name must contain at least one letter or digit".into());
            }
            let _lock = acquire_ctrl_lock()?;
            let live_glasses = query_any_glasses_state().await;
            let live_opt = live_glasses.connected.then_some(&live_glasses);
            let profile = capture_live_profile(name, description, cfg, live_opt).await;
            store.profiles.insert(slug.clone(), profile.clone());
            store.active = Some(slug.clone());
            store.save(&store_path)?;
            let out = serde_json::json!({
                "ok": true,
                "id": slug,
                "captured_glasses": live_opt.is_some(),
                "profile": profile,
            });
            println!("{out}");
            Ok(())
        }
        ProfileCmd::Apply { id } => {
            let _lock = acquire_ctrl_lock()?;
            let resolved_id = if store.profiles.contains_key(&id) {
                id
            } else {
                let target_slug = slugify_profile_id(&id);
                store
                    .profiles
                    .iter()
                    .find(|(k, p)| **k == target_slug || p.name.eq_ignore_ascii_case(id.trim()))
                    .map(|(k, _)| k.clone())
                    .ok_or_else(|| format!("profile '{id}' not found"))?
            };

            let profile = store.profiles[&resolved_id].clone();
            let applied = apply_profile(&profile, cfg, cfg_path).await?;
            let reloaded = if applied.iter().any(|s| s == "config") {
                let ok = try_notify_daemon(sock_path, "reload_config").await;
                // Explicitly honor acoustic_enabled / acoustic_mode in a profile even if runtime state differed.
                if profile.acoustic_enabled.is_some() || profile.acoustic_mode.is_some() {
                    let _ = send_daemon_json(
                        sock_path,
                        &serde_json::json!({
                            "cmd": "acoustic_set",
                            "enabled": profile.acoustic_enabled,
                            "mode": profile.acoustic_mode,
                            "persisted": true,
                        }),
                        "acoustic_set",
                    )
                    .await;
                }
                ok
            } else {
                false
            };
            store.active = Some(resolved_id.clone());
            store.save(&store_path)?;
            let out = serde_json::json!({
                "ok": true,
                "id": resolved_id,
                "name": profile.name,
                "applied": applied,
                "reloaded": reloaded,
            });
            println!("{out}");
            Ok(())
        }
        ProfileCmd::Delete { id } => {
            if store.profiles.remove(&id).is_none() {
                return Err(format!("profile '{id}' not found"));
            }
            if store.active.as_deref() == Some(id.as_str()) {
                store.active = None;
            }
            store.save(&store_path)?;
            let out = serde_json::json!({
                "ok": true,
                "deleted": id,
            });
            println!("{out}");
            Ok(())
        }
    }
}

async fn cmd_firmware(action: FirmwareCmd, sock_path: &PathBuf) -> Result<(), String> {
    match action {
        FirmwareCmd::Guard { session } => firmware::maintenance::run_guard(&session).await,
        FirmwareCmd::Status { json } => {
            let report = firmware::collect_status().await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "Device      : {} ({}:{})",
                    report.product_name.as_deref().unwrap_or("Not connected"),
                    report.vendor_id.as_deref().unwrap_or("----"),
                    report.product_id.as_deref().unwrap_or("----"),
                );
                println!(
                    "Installed   : SW {} | System {} | DSP {}",
                    report.installed.sw_version.as_deref().unwrap_or("?"),
                    report.installed.system_version.as_deref().unwrap_or("?"),
                    report.installed.dsp_version.as_deref().unwrap_or("?"),
                );
                println!("Support     : {}", report.support.provider_id());
                if let Some(ref m) = report.maintenance {
                    println!(
                        "Maintenance : ACTIVE (phase={}, session={})",
                        m.phase,
                        m.session_id.as_deref().unwrap_or("?")
                    );
                }
            }
            Ok(())
        }
        FirmwareCmd::Check { json } => {
            let report = firmware::check_updates().await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "Firmware    : {} -> {} ({})",
                    report.installed_label.as_deref().unwrap_or("?"),
                    report.target_label.as_deref().unwrap_or("?"),
                    if report.update_available {
                        "update available"
                    } else {
                        "up to date"
                    }
                );
                for c in &report.components {
                    println!(
                        "  - {:16}: {} -> {} [{:?}]",
                        c.label,
                        c.installed.as_deref().unwrap_or("?"),
                        c.target.as_deref().unwrap_or("?"),
                        c.status
                    );
                }
                if let Some(ref rec) = report.recovery {
                    println!("Recovery    : {}", rec.notice);
                }
                println!("Official URL: {}", report.official_url);
            }
            Ok(())
        }
        FirmwareCmd::Preflight { json } => {
            let status = firmware::collect_status().await;
            let report = firmware::preflight::run_preflight(&status, sock_path).await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!("Preflight   : {} (ready={})", report.phase, report.ready);
                for c in &report.checks {
                    let badge = match c.result {
                        firmware::CheckResult::Pass => "PASS",
                        firmware::CheckResult::Warn => "WARN",
                        firmware::CheckResult::Fail => "FAIL",
                    };
                    println!("  [{badge}] {}: {}", c.title, c.message);
                    if let Some(ref rem) = c.remediation {
                        println!("         -> {rem}");
                    }
                }
            }
            Ok(())
        }
        FirmwareCmd::Prepare {
            acknowledge_risk,
            recovery,
            json,
        } => {
            if !acknowledge_risk {
                return Err(
                    "Refusing to enter firmware maintenance without --acknowledge-risk (official recovery flashes v1.8.1 and erases user data; v1.9.1 cannot be restored).".into(),
                );
            }
            if let Some(existing) = firmware::maintenance::active_maintenance_status() {
                return Err(format!(
                    "Firmware maintenance session '{}' is already active (phase: {}).",
                    existing.session_id.as_deref().unwrap_or("?"),
                    existing.phase
                ));
            }

            let status = firmware::collect_status().await;
            let preflight = firmware::preflight::run_preflight(&status, sock_path).await;
            if !preflight.ready {
                let blockers: Vec<String> = preflight
                    .checks
                    .iter()
                    .filter(|c| c.is_blocking_failure())
                    .map(|c| format!("{}: {}", c.title, c.message))
                    .collect();
                return Err(format!(
                    "Pre-flight safety checks failed: {}",
                    blockers.join(" | ")
                ));
            }

            let FirmwareSupport::GuidedWebHid { spec, .. } = &status.support else {
                return Err("Attached device is not eligible for guided firmware maintenance.".into());
            };

            // Best-effort read of expected target versions before quiescing (non-fatal if offline in recovery mode).
            let expected_versions = match firmware::xreal::fetch_and_compare(
                spec,
                &status.installed,
                status.bootloader_detected,
            )
            .await
            {
                Ok(chk) => {
                    if recovery {
                        chk.recovery.map(|r| r.versions)
                    } else {
                        Some(chk.target)
                    }
                }
                Err(_) if recovery => None,
                Err(e) => {
                    return Err(format!(
                        "Could not fetch official target firmware manifest before preparation: {e}"
                    ));
                }
            };

            // Read raw serial only for redacted snapshot (never stored verbatim).
            let raw_serial = if !status.bootloader_detected {
                GlassesControlClient::connect_discovered()
                    .await
                    .ok()
                    .and_then(|_| None::<String>)
            } else {
                None
            };

            let mut session = firmware::maintenance::build_session(
                spec,
                status.usb_path.clone().unwrap_or_else(|| "unknown".into()),
                status
                    .product_id
                    .clone()
                    .unwrap_or_else(|| spec.runtime_pid.clone()),
                status.hw_version.clone(),
                raw_serial.as_deref(),
                status.installed.clone(),
                expected_versions,
                status.audio_protocol.clone(),
                recovery || status.bootloader_detected,
            );
            session.serial_redacted = status.serial_redacted.clone();

            // 1. Spawn supervised systemd-inhibit + exclusive flock guard.
            let (inhibitor_pid, guard_pid) =
                firmware::maintenance::spawn_supervised_guard(&session.session_id)?;
            session.inhibitor_pid = Some(inhibitor_pid);
            session.guard_pid = Some(guard_pid);

            // 2. Atomically publish maintenance marker so CLI / profiles / holos-display block immediately.
            if let Err(e) = firmware::maintenance::save_session(&session) {
                firmware::maintenance::stop_supervised_guard(&session);
                return Err(e);
            }

            // 3. Instruct holosd to drain TCP/HID sessions + stop parallax and wait for real completion ACK.
            if let Err(e) = firmware::maintenance::acquire_daemon_maintenance(sock_path, &session).await {
                firmware::maintenance::stop_supervised_guard(&session);
                firmware::maintenance::remove_session_files();
                return Err(format!("Failed to quiesce holosd: {e}"));
            }

            session.phase = firmware::maintenance::MaintenancePhase::Quiesced;
            session.updated_at_ms = holos::ipc::now_unix_ms();
            firmware::maintenance::save_session(&session)?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string(&session).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "Maintenance session {} is QUIESCED (sleep/idle inhibited, holosd paused).",
                    session.session_id
                );
                println!("Next: holos firmware open --session {}", session.session_id);
            }
            Ok(())
        }
        FirmwareCmd::Open {
            session,
            recovery,
            json,
        } => {
            let mut sess = firmware::maintenance::load_session().ok_or_else(|| {
                "No active firmware maintenance session. Run `holos firmware prepare --acknowledge-risk` first.".to_string()
            })?;
            if let Some(req) = session.as_deref() {
                if sess.session_id != req {
                    return Err(format!(
                        "Session mismatch: active session is '{}', not '{req}'",
                        sess.session_id
                    ));
                }
            }
            let url = if recovery || sess.recovery_mode {
                sess.recovery_url.clone()
            } else {
                sess.updater_url.clone()
            };
            let report = firmware::preflight::open_vendor_updater(&mut sess, &url).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!("{}", report.message);
            }
            Ok(())
        }
        FirmwareCmd::Verify {
            session,
            standalone,
            json,
        } => {
            let mut active_sess = if standalone {
                None
            } else {
                let s = firmware::maintenance::load_session().ok_or_else(|| {
                    "No active firmware maintenance session (pass --standalone for a read-only check outside maintenance).".to_string()
                })?;
                if let Some(req) = session.as_deref() {
                    if s.session_id != req {
                        return Err(format!(
                            "Session mismatch: active session is '{}', not '{req}'",
                            s.session_id
                        ));
                    }
                }
                Some(s)
            };

            let report = firmware::verify::run_verification(active_sess.as_mut()).await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!("Verification: {:?} — {}", report.outcome, report.summary);
                for c in &report.checks {
                    println!("  [{:?}] {}: {}", c.result, c.title, c.message);
                }
            }
            Ok(())
        }
        FirmwareCmd::Finish {
            session,
            force,
            json,
        } => {
            let released =
                firmware::maintenance::release_session(sock_path, session.as_deref(), force)
                    .await?;
            let out = serde_json::json!({
                "ok": true,
                "action": "finish",
                "session_id": released.session_id,
            });
            if json {
                println!("{out}");
            } else {
                println!(
                    "Released firmware maintenance session {} and resumed Holos.",
                    released.session_id
                );
            }
            Ok(())
        }
        FirmwareCmd::Cancel {
            session,
            force,
            json,
        } => {
            let released =
                firmware::maintenance::release_session(sock_path, session.as_deref(), force)
                    .await?;
            let out = serde_json::json!({
                "ok": true,
                "action": "cancel",
                "session_id": released.session_id,
            });
            if json {
                println!("{out}");
            } else {
                println!("Canceled firmware maintenance session {}.", released.session_id);
            }
            Ok(())
        }
        FirmwareCmd::AudioTest { json } => {
            let msg = firmware::verify::play_low_volume_audio_test().await?;
            if json {
                println!("{}", serde_json::json!({ "ok": true, "message": msg }));
            } else {
                println!("{msg}");
            }
            Ok(())
        }
    }
}

fn print_human_glasses(st: &GlassesState) {
    if !st.connected {
        println!("Holos Glasses: disconnected");
        return;
    }
    println!(
        "Device       : {} (HW {}, ID {})",
        st.product_name.as_deref().unwrap_or("AR Glasses"),
        st.hw_version.as_deref().unwrap_or("?"),
        st.serial_id.as_deref().unwrap_or("?"),
    );
    println!(
        "Firmware     : SW {} | System {} | DSP {}",
        st.sw_version.as_deref().unwrap_or("?"),
        st.system_version.as_deref().unwrap_or("?"),
        st.dsp_version.as_deref().unwrap_or("?"),
    );
    println!(
        "Optics       : brightness={}/{} | dimmer={} (raw {}) | color_temp={}/{}",
        st.brightness
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        st.brightness_levels
            .map(|v| (v.saturating_sub(1)).to_string())
            .unwrap_or_else(|| "9".into()),
        st.dimmer.map(|d| d.as_str()).unwrap_or("?"),
        st.dimmer_raw
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        st.color_temp
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        st.color_temp_levels
            .map(|v| (v.saturating_sub(1)).to_string())
            .unwrap_or_else(|| "8".into()),
    );
    println!(
        "Spatial      : ultrawide={} | stabilizer={} | mode={}",
        st.ultrawide
            .map(|b| if b { "on" } else { "off" })
            .unwrap_or("?"),
        st.stabilizer
            .map(|b| if b { "on" } else { "off" })
            .unwrap_or("?"),
        st.mode_3d
            .map(|b| if b { "3D SBS" } else { "2D" })
            .unwrap_or("?"),
    );
    if st.screen_size_pct.is_some() || st.screen_distance_m.is_some() {
        println!(
            "Screen       : size={}{} | distance={}",
            st.screen_size_pct
                .map(|v| format!("{v}%"))
                .unwrap_or_else(|| "?".into()),
            st.screen_diagonal_in
                .map(|v| format!(" ({v}\")"))
                .unwrap_or_default(),
            st.screen_distance_m
                .map(|v| format!("{v:.1} m"))
                .unwrap_or_else(|| "?".into()),
        );
    }
    println!(
        "Power/Audio  : auto_shutdown={} | proximity_sleep={} | audio={} ({}%) | die={:.1}°C",
        st.auto_shutdown.map(|a| a.as_str()).unwrap_or("?"),
        st.proximity_sleep
            .map(|b| if b { "on" } else { "off" })
            .unwrap_or("?"),
        st.audio_protocol.as_deref().unwrap_or("?"),
        st.amp_volume_pct
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into()),
        st.chip_temp_c.unwrap_or(0.0),
    );
}

fn print_human_status(v: &serde_json::Value) {
    let connected = v["connected"].as_bool().unwrap_or(false);
    if !connected {
        println!("Glasses : disconnected");
    } else {
        let dev = &v["device"];
        println!(
            "Glasses : {} [{}] ({}:{}) on {} ({}) -> {} ({:.1} Hz)",
            dev["product"].as_str().unwrap_or("AR Glasses"),
            dev["brand"].as_str().unwrap_or("?"),
            dev["vendor_id"].as_str().unwrap_or("?"),
            dev["product_id"].as_str().unwrap_or("?"),
            dev["interface"].as_str().unwrap_or("?"),
            dev["driver"].as_str().unwrap_or("?"),
            dev["peer"].as_str().unwrap_or("?"),
            dev["imu_hz"].as_f64().unwrap_or(0.0),
        );
        let worn = &v["worn"];
        println!(
            "Worn    : {} (source={}, confidence={:.0}%)",
            worn["state"].as_str().unwrap_or("unknown"),
            worn["source"].as_str().unwrap_or("none"),
            worn["confidence"].as_f64().unwrap_or(0.0) * 100.0,
        );
        if let Some(m) = worn["motion"].as_object() {
            println!(
                "Motion  : gyro_rms={:.4} rad/s  accel_std={:.4} m/s²  excursion={:.2}°/s  still={:.1}s",
                m.get("gyro_rms").and_then(|x| x.as_f64()).unwrap_or(0.0),
                m.get("accel_std").and_then(|x| x.as_f64()).unwrap_or(0.0),
                m.get("angle_excursion_deg")
                    .and_then(|x| x.as_f64())
                    .unwrap_or(0.0),
                m.get("still_secs").and_then(|x| x.as_f64()).unwrap_or(0.0),
            );
        }
        if let Some(p) = v["pose"].as_object() {
            let e = &p["euler_deg"];
            let r = &p["relative_deg"];
            println!(
                "Pose    : yaw={:+6.1}° pitch={:+6.1}° roll={:+6.1}°  (rel: {:+6.1}°, {:+6.1}°, {:+6.1}°)  temp={:.1}°C  cal={}",
                e["yaw"].as_f64().unwrap_or(0.0),
                e["pitch"].as_f64().unwrap_or(0.0),
                e["roll"].as_f64().unwrap_or(0.0),
                r["yaw"].as_f64().unwrap_or(0.0),
                r["pitch"].as_f64().unwrap_or(0.0),
                r["roll"].as_f64().unwrap_or(0.0),
                p.get("temperature_c").and_then(|x| x.as_f64()).unwrap_or(0.0),
                p.get("calibrated").and_then(|x| x.as_bool()).unwrap_or(false),
            );
        }
    }
    if let Some(h) = v.get("hands") {
        let on = h["enabled"].as_bool().unwrap_or(false);
        let mode = h["mode"].as_str().unwrap_or("desktop");
        let fps = h["fps"].as_f64().unwrap_or(0.0);
        let count = h["hands"].as_array().map(|a| a.len()).unwrap_or(0);
        let g = h["gesture"]["kind"].as_str().unwrap_or("none");
        println!(
            "Hands   : {} (mode={}, tracked={}, gesture={}, {:.1} fps)",
            if on { "ON" } else { "OFF" },
            mode,
            count,
            g,
            fps,
        );
    }
    if let Some(a) = v.get("acoustic") {
        let on = a["enabled"].as_bool().unwrap_or(false);
        let mode = a["mode"].as_str().unwrap_or("desktop");
        let flr = a["noise_floor_db"].as_f64().unwrap_or(-65.0);
        let hold = a["active_hold"].as_str().unwrap_or("none");
        let last = a["last_trigger"]["sound"].as_str().unwrap_or("-");
        println!(
            "Acoustic: {} (mode={}, floor={:.1} dB, hold={}, last={})",
            if on { "ON" } else { "OFF" },
            mode,
            flr,
            hold,
            last,
        );
    }
}

fn print_human_inline(v: &serde_json::Value) {
    let h = &v["hands"];
    let h_str = if h["enabled"].as_bool().unwrap_or(false) {
        format!(
            "hands:{}({})",
            h["hands"].as_array().map(|a| a.len()).unwrap_or(0),
            h["gesture"]["kind"].as_str().unwrap_or("none")
        )
    } else {
        "hands:off".into()
    };
    let a = &v["acoustic"];
    let a_str = if a["enabled"].as_bool().unwrap_or(false) {
        format!(
            "mic:on({})",
            a["active_hold"]
                .as_str()
                .or_else(|| a["last_trigger"]["sound"].as_str())
                .unwrap_or("idle")
        )
    } else {
        "mic:off".into()
    };
    if !v["connected"].as_bool().unwrap_or(false) {
        print!("\rglasses:off | {h_str} | {a_str}                                           ");
        return;
    }
    let worn = v["worn"]["state"].as_str().unwrap_or("?");
    let e = &v["pose"]["euler_deg"];
    let hz = v["device"]["imu_hz"].as_f64().unwrap_or(0.0);
    print!(
        "\r{:8} | yaw {:+6.1}° pitch {:+6.1}° roll {:+6.1}° | {:5.0}Hz | {h_str} | {a_str}   ",
        worn,
        e["yaw"].as_f64().unwrap_or(0.0),
        e["pitch"].as_f64().unwrap_or(0.0),
        e["roll"].as_f64().unwrap_or(0.0),
        hz,
    );
}
