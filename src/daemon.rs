//! Main `holos` background daemon loop.
//!
//! Unified lifecycle:
//! - Binds `$XDG_RUNTIME_DIR/holos.sock` (plus compat symlink `xreal-sense.sock`).
//! - Runs standalone camera hand tracking (`HandsManager`) completely independently of AR glasses
//!   so laptop hand gestures work with zero glasses attached (0% CPU / camera off by default).
//! - Parks on Linux `NETLINK_ROUTE` + `NETLINK_KOBJECT_UEVENT` with zero CPU when no AR glasses
//!   are connected and hand tracking is off.
//! - Supports BOTH XREAL X1-series TCP glasses (`xreal_x1`) AND multi-brand USB HID glasses
//!   (`xreal_air`, `viture`, `rokid`, `rayneo`) through the same fusion, worn-detection, IPC,
//!   and desktop action pipeline.

use crate::acoustic::{AcousticManager, AcousticUpdate};
use crate::actions::{
    AudioManager, IdleManager, ParallaxManager, run_disconnect_cleanup, run_initial_worn_actions,
    run_put_on_actions, run_take_off_actions,
};
use crate::config::AppConfig;
use crate::discovery::{NetlinkWatcher, XrealLink, discover_links, is_xreal_usb_net_present};
use crate::drivers::{
    DetectedGlasses, UsbUeventWatcher, discover_sysfs_hid_glasses, is_any_glasses_usb_present,
    spawn_hid_stream, xreal_x1,
};
use crate::fusion::{FusionConfig, SensorFusion};
use crate::hands::{HandsManager, HandsUpdate};
use crate::ipc::{
    DaemonControl, DeviceInfo, EventMessage, IpcHub, MaintenanceStatus,
    PoseSnapshot, SocketGuard, bind_socket, now_unix_ms, serve_socket,
};
use crate::protocol::{ReportType, StreamParser};
use crate::worn::{WornDetector, WornState, WornTransition};
use std::net::{SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpSocket, TcpStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

pub async fn run_daemon(mut cfg: AppConfig, config_path: Option<PathBuf>) -> Result<(), String> {
    let sock_path = cfg.resolved_socket_path();
    let listener = bind_socket(&sock_path).await?;
    let _sock_guard = if cfg.daemon.socket_path.is_none() {
        SocketGuard::with_legacy_symlink(sock_path.clone(), AppConfig::legacy_socket_path())
    } else {
        SocketGuard {
            primary: sock_path.clone(),
            legacy_symlink: None,
        }
    };

    let (hub, mut ctrl_rx) = IpcHub::new(cfg.daemon.publish_hz);
    let (shut_tx, mut shut_rx) = watch::channel(false);
    let glasses_connected = Arc::new(AtomicBool::new(false));
    let idle = Arc::new(IdleManager::new(cfg.idle.clone()));
    let audio = Arc::new(AudioManager::new(cfg.audio.clone()));
    let parallax = Arc::new(ParallaxManager::new());
    idle.cleanup_stale().await;
    parallax.cleanup_stale().await;

    // Standalone + AR hand-tracking engine (starts camera ONLY if `cfg.hands.enabled == true`).
    // Publish inline with frame consumption. A queued frame cannot overtake
    // a camera disable or restart, and capture remains on independent threads.
    let hands_hub = hub.clone();
    let hands_connected = glasses_connected.clone();
    let hands_mgr = HandsManager::with_publisher(
        cfg.hands.clone(),
        glasses_connected.clone(),
        move |update| {
            publish_hands_update(&hands_hub, &hands_connected, update);
        },
    );
    let init_hands = hands_mgr.sync_config(cfg.hands.clone()).await;
    hub.update_hands(init_hands, false, false);

    // Standalone + AR acoustic trigger engine (opens mic ONLY if `cfg.acoustic.enabled == true`).
    let (acoustic_mgr, mut acoustic_rx) = AcousticManager::new(cfg.acoustic.clone());
    let init_acoustic = acoustic_mgr.sync_config(cfg.acoustic.clone()).await;
    hub.update_acoustic(init_acoustic, false, false);

    // Forward acoustic updates continuously into the IPC hub regardless of glasses connection.
    let acoustic_hub = hub.clone();
    let acoustic_connected_flag = glasses_connected.clone();
    let mut acoustic_shut = shut_rx.clone();
    let acoustic_forwarder = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = acoustic_shut.changed() => {
                    if *acoustic_shut.borrow() {
                        break;
                    }
                }
                Some(upd) = acoustic_rx.recv() => {
                    publish_acoustic_update(&acoustic_hub, &acoustic_connected_flag, upd);
                }
            }
        }
    });
    let server_handle = tokio::spawn(serve_socket(listener, hub.clone(), shut_rx.clone()));

    eprintln!(
        "holos: listening on {} (multi-brand AR glasses + hands + acoustic triggers ready)",
        sock_path.display()
    );

    let shut_sig = shut_tx.clone();
    tokio::spawn(async move {
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigterm { s.recv().await; } else { std::future::pending::<()>().await; }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigint { s.recv().await; } else { std::future::pending::<()>().await; }
            } => {}
        }
        let _ = shut_sig.send(true);
    });

    let netlink = NetlinkWatcher::new();
    let uevent = UsbUeventWatcher::new();
    let mut backoff_ms = 250u64;

    // Honor any persisted/unresolved firmware maintenance session BEFORE starting hardware discovery.
    let mut active_maintenance: Option<MaintenanceStatus> =
        crate::firmware::maintenance::active_maintenance_status();
    if let Some(ref m) = active_maintenance {
        eprintln!(
            "holos: starting parked in firmware maintenance mode (phase={}, session={})",
            m.phase,
            m.session_id.as_deref().unwrap_or("?")
        );
        hub.set_maintenance(Some(m.clone()));
    }

    loop {
        if *shut_rx.borrow() {
            break;
        }

        while let Ok(cmd) = ctrl_rx.try_recv() {
            if let Some(req) = handle_control_command(
                cmd,
                &mut cfg,
                config_path.as_deref(),
                &idle,
                &audio,
                &parallax,
                &hands_mgr,
                &acoustic_mgr,
                &hub,
                &glasses_connected,
                &mut active_maintenance,
                None,
                None,
            )
            .await
            {
                enter_maintenance(
                    req,
                    &idle,
                    &parallax,
                    &hub,
                    &glasses_connected,
                    &mut active_maintenance,
                )
                .await;
            }
        }

        // While firmware maintenance is active, NEVER touch USB, TCP 52998/52999, or HID devices.
        if active_maintenance.is_some() {
            tokio::select! {
                _ = shut_rx.changed() => break,
                Some(cmd) = ctrl_rx.recv() => {
                    if let Some(req) = handle_control_command(
                        cmd,
                        &mut cfg,
                        config_path.as_deref(),
                        &idle,
                        &audio,
                        &parallax,
                        &hands_mgr,
                        &acoustic_mgr,
                        &hub,
                        &glasses_connected,
                        &mut active_maintenance,
                        None,
                        None,
                    )
                    .await
                    {
                        enter_maintenance(
                            req,
                            &idle,
                            &parallax,
                            &hub,
                            &glasses_connected,
                            &mut active_maintenance,
                        )
                        .await;
                    }
                }
            }
            continue;
        }

        // 1. Check XREAL X1 USB Ethernet links first.
        let links = discover_links(cfg.daemon.imu_port);
        if !links.is_empty() {
            let mut connected_pair: Option<(XrealLink, TcpStream)> = None;
            for link in links {
                match connect_link(&link).await {
                    Ok(stream) => {
                        connected_pair = Some((link, stream));
                        break;
                    }
                    Err(e) => {
                        eprintln!(
                            "holos: connect {}:{} via {} ({}) failed: {e}",
                            link.peer_ip, link.port, link.interface, link.driver
                        );
                    }
                }
            }

            if let Some((link, stream)) = connected_pair {
                glasses_connected.store(true, Ordering::Relaxed);
                eprintln!(
                    "holos: connected to {} ({}:{}) on {} ({}) -> {}:{}",
                    link.product,
                    link.vendor_id,
                    link.product_id,
                    link.interface,
                    link.driver,
                    link.peer_ip,
                    link.port
                );

                let pending_maint = run_x1_tcp_session(
                    &mut cfg,
                    config_path.as_deref(),
                    &link,
                    stream,
                    &hub,
                    &idle,
                    &audio,
                    &parallax,
                    &hands_mgr,
                    &acoustic_mgr,
                    &glasses_connected,
                    &mut active_maintenance,
                    &mut ctrl_rx,
                    &mut shut_rx,
                )
                .await;

                glasses_connected.store(false, Ordering::Relaxed);
                eprintln!("holos: disconnected from {}", link.interface);
                if let Some(req) = pending_maint {
                    enter_maintenance(
                        req,
                        &idle,
                        &parallax,
                        &hub,
                        &glasses_connected,
                        &mut active_maintenance,
                    )
                    .await;
                    continue;
                }
                hub.disconnect_glasses();
                hub.emit_event(EventMessage::new(
                    "disconnected",
                    false,
                    Some(WornState::Unknown),
                    None,
                    Some(link.interface),
                ));

                if !is_xreal_usb_net_present() {
                    parallax.stop().await;
                    let cleaned = run_disconnect_cleanup(&idle, &audio).await;
                    if !cleaned.is_empty() {
                        eprintln!("holos: unplug cleanup executed: {}", cleaned.join(", "));
                    }
                }

                tokio::select! {
                    _ = shut_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
                continue;
            }
        }

        // 2. Check multi-brand USB HID glasses (XREAL Air, VITURE, Rokid, RayNeo).
        let hid_devs = discover_sysfs_hid_glasses();
        if let Some(dev) = hid_devs.into_iter().next() {
            let started = Instant::now();
            glasses_connected.store(true, Ordering::Relaxed);
            eprintln!(
                "holos: connected to {} {} ({}:{}) via {}",
                dev.brand.display_name(),
                dev.model,
                dev.vendor_id,
                dev.product_id,
                dev.driver_name
            );

            let pending_maint = run_hid_session(
                &mut cfg,
                config_path.as_deref(),
                &dev,
                &hub,
                &idle,
                &audio,
                &parallax,
                &hands_mgr,
                &acoustic_mgr,
                &glasses_connected,
                &mut active_maintenance,
                &mut ctrl_rx,
                &mut shut_rx,
            )
            .await;

            glasses_connected.store(false, Ordering::Relaxed);
            eprintln!("holos: disconnected from {} ({})", dev.model, dev.interface);
            if let Some(req) = pending_maint {
                enter_maintenance(
                    req,
                    &idle,
                    &parallax,
                    &hub,
                    &glasses_connected,
                    &mut active_maintenance,
                )
                .await;
                continue;
            }
            hub.disconnect_glasses();
            hub.emit_event(EventMessage::new(
                "disconnected",
                false,
                Some(WornState::Unknown),
                None,
                Some(dev.interface),
            ));

            if !is_any_glasses_usb_present() {
                parallax.stop().await;
                let cleaned = run_disconnect_cleanup(&idle, &audio).await;
                if !cleaned.is_empty() {
                    eprintln!("holos: unplug cleanup executed: {}", cleaned.join(", "));
                }
            }

            if started.elapsed() > Duration::from_secs(3) {
                backoff_ms = 250;
            }
            let wait = Duration::from_millis(backoff_ms);
            backoff_ms = (backoff_ms * 2).min(2000);
            tokio::select! {
                _ = shut_rx.changed() => break,
                _ = uevent.wait_event() => { backoff_ms = 250; }
                _ = tokio::time::sleep(wait) => {}
            }
            continue;
        }

        // 3. No glasses connected: clean up lingering glasses state and park with 0% CPU.
        if is_xreal_usb_net_present() {
            tokio::select! {
                _ = shut_rx.changed() => break,
                _ = netlink.wait_event() => {}
                _ = uevent.wait_event() => {}
                Some(cmd) = ctrl_rx.recv() => {
                    if let Some(req) = handle_control_command(cmd, &mut cfg, config_path.as_deref(), &idle, &audio, &parallax, &hands_mgr, &acoustic_mgr, &hub, &glasses_connected, &mut active_maintenance, None, None).await {
                        enter_maintenance(req, &idle, &parallax, &hub, &glasses_connected, &mut active_maintenance).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
        } else {
            parallax.stop().await;
            let cleaned = run_disconnect_cleanup(&idle, &audio).await;
            if !cleaned.is_empty() {
                eprintln!("holos: unplug cleanup executed: {}", cleaned.join(", "));
            }
            tokio::select! {
                _ = shut_rx.changed() => break,
                _ = netlink.wait_event() => {}
                _ = uevent.wait_event() => {}
                Some(cmd) = ctrl_rx.recv() => {
                    if let Some(req) = handle_control_command(cmd, &mut cfg, config_path.as_deref(), &idle, &audio, &parallax, &hands_mgr, &acoustic_mgr, &hub, &glasses_connected, &mut active_maintenance, None, None).await {
                        enter_maintenance(req, &idle, &parallax, &hub, &glasses_connected, &mut active_maintenance).await;
                    }
                }
            }
        }
    }

    hands_mgr.stop_camera().await;
    acoustic_mgr.stop_capture().await;
    parallax.stop().await;
    if idle.release().await {
        eprintln!("holos: released idle inhibit on shutdown");
    }
    let _ = shut_tx.send(true);
    let _ = acoustic_forwarder.await;
    let _ = server_handle.await;
    eprintln!("holos: shutdown complete");
    Ok(())
}

pub(crate) fn publish_hands_update(hub: &Arc<IpcHub>, glasses_connected: &AtomicBool, upd: HandsUpdate) {
    let connected = glasses_connected.load(Ordering::Relaxed);
    let immediate = upd.snapshot.error.is_some() || upd.triggered.is_some();
    hub.update_hands(upd.snapshot, true, immediate);
    if let Some(kind) = upd.triggered {
        let detail = match upd.action_ran {
            Some(act) => format!("{}:{}", kind.as_str(), act),
            None => kind.as_str().to_string(),
        };
        hub.emit_event(EventMessage::new(
            "gesture_triggered",
            connected,
            None,
            None,
            Some(detail),
        ));
    }
}

struct PendingMaintenanceAcquire {
    session_id: String,
    kind: String,
    phase: String,
    reply: tokio::sync::oneshot::Sender<Result<MaintenanceStatus, String>>,
}

async fn enter_maintenance(
    req: PendingMaintenanceAcquire,
    idle: &Arc<IdleManager>,
    parallax: &Arc<ParallaxManager>,
    hub: &Arc<IpcHub>,
    glasses_connected: &AtomicBool,
    active_maintenance: &mut Option<MaintenanceStatus>,
) {
    // Active TCP/HID sessions have already dropped/joined before reaching here.
    glasses_connected.store(false, Ordering::Relaxed);
    parallax.stop().await;
    // Note: do NOT touch user's Omarchy stay-awake state except releasing our own worn-idle hold;
    // the supervised firmware guard holds its own systemd-inhibit lock.
    let _ = idle.release().await;

    let status = MaintenanceStatus {
        active: true,
        kind: req.kind,
        phase: req.phase,
        session_id: Some(req.session_id.clone()),
        hardware_access_blocked: true,
    };
    *active_maintenance = Some(status.clone());
    hub.set_maintenance(Some(status.clone()));
    hub.emit_event(EventMessage::new(
        "maintenance_changed",
        false,
        Some(WornState::Unknown),
        None,
        Some(format!("acquired:{}", req.session_id)),
    ));
    eprintln!(
        "holos: entered firmware maintenance mode (quiesced, session={})",
        req.session_id
    );
    let _ = req.reply.send(Ok(status));
}

fn publish_acoustic_update(hub: &Arc<IpcHub>, glasses_connected: &AtomicBool, upd: AcousticUpdate) {
    let connected = glasses_connected.load(Ordering::Relaxed);
    let immediate = upd.immediate || upd.snapshot.error.is_some() || upd.triggered_label.is_some();
    hub.update_acoustic(upd.snapshot, true, immediate);
    if let Some(label) = upd.triggered_label {
        let detail = match upd.action_ran {
            Some(act) => format!("{label}:{act}"),
            None => label,
        };
        hub.emit_event(EventMessage::new(
            "acoustic_triggered",
            connected,
            None,
            None,
            Some(detail),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_command(
    cmd: DaemonControl,
    cfg: &mut AppConfig,
    config_path: Option<&Path>,
    idle: &Arc<IdleManager>,
    audio: &Arc<AudioManager>,
    parallax: &Arc<ParallaxManager>,
    hands_mgr: &Arc<HandsManager>,
    acoustic_mgr: &Arc<AcousticManager>,
    hub: &Arc<IpcHub>,
    glasses_connected: &AtomicBool,
    active_maintenance: &mut Option<MaintenanceStatus>,
    fusion: Option<&mut SensorFusion>,
    worn: Option<&mut WornDetector>,
) -> Option<PendingMaintenanceAcquire> {
    let connected = glasses_connected.load(Ordering::Relaxed);
    match cmd {
        DaemonControl::Recenter => {
            if let Some(f) = fusion {
                f.recenter();
            }
            let w_state = worn.map(|w| w.snapshot().state);
            hub.emit_event(EventMessage::new("recentered", connected, w_state, None, None));
            None
        }
        DaemonControl::Recalibrate => {
            if let Some(f) = fusion {
                f.recalibrate();
            }
            let w_state = worn.map(|w| w.snapshot().state);
            hub.emit_event(EventMessage::new(
                "recalibrated",
                connected,
                w_state,
                None,
                None,
            ));
            None
        }
        DaemonControl::ReloadConfig => {
            reload_config_in_place(
                cfg,
                config_path,
                idle,
                audio,
                parallax,
                hands_mgr,
                acoustic_mgr,
                hub,
                worn,
                active_maintenance.is_some(),
            )
            .await;
            None
        }
        DaemonControl::HandsSet {
            enabled,
            mode,
            saved,
        } => {
            if let Some(en) = enabled {
                cfg.hands.enabled = en;
            }
            if let Some(m) = mode {
                cfg.hands.mode = m;
            }
            let snap = hands_mgr.apply_command(enabled, mode, saved).await;
            hub.update_hands(snap, true, true);
            None
        }
        DaemonControl::InjectHands(frame) => {
            let upd = hands_mgr.inject_raw_frame(frame, now_unix_ms()).await;
            publish_hands_update(hub, glasses_connected, upd);
            None
        }
        DaemonControl::MaintenanceAcquire {
            session_id,
            kind,
            phase,
            reply,
        } => {
            // If another distinct session already holds maintenance, reject.
            if let Some(cur) = active_maintenance.as_ref() {
                if cur.session_id.as_deref() != Some(session_id.as_str()) {
                    let _ = reply.send(Err(format!(
                        "Maintenance already held by session '{}'",
                        cur.session_id.as_deref().unwrap_or("active")
                    )));
                    return None;
                }
            }
            Some(PendingMaintenanceAcquire {
                session_id,
                kind,
                phase,
                reply,
            })
        }
        DaemonControl::MaintenanceRelease { session_id, reply } => {
            if let (Some(req_id), Some(cur)) = (session_id.as_deref(), active_maintenance.as_ref()) {
                if cur.session_id.as_deref() != Some(req_id) {
                    let _ = reply.send(Err(format!(
                        "Cannot release session '{req_id}': active session is '{}'",
                        cur.session_id.as_deref().unwrap_or("?")
                    )));
                    return None;
                }
            }
            *active_maintenance = None;
            hub.set_maintenance(None);
            hub.emit_event(EventMessage::new(
                "maintenance_changed",
                false,
                Some(WornState::Unknown),
                None,
                Some("released".into()),
            ));
            eprintln!("holos: released firmware maintenance mode; resuming discovery");
            let _ = reply.send(Ok(()));
            None
        }
        DaemonControl::AcousticSet {
            enabled,
            mode,
            persisted,
        } => {
            if let Some(en) = enabled {
                cfg.acoustic.enabled = en;
            }
            if let Some(m) = mode {
                cfg.acoustic.mode = m;
            }
            let snap = acoustic_mgr.set_runtime(enabled, mode, persisted).await;
            let detail = format!("enabled={} mode={}", snap.enabled, snap.mode.as_str());
            hub.update_acoustic(snap, true, true);
            hub.emit_event(EventMessage::new(
                "acoustic_state_changed",
                connected,
                None,
                None,
                Some(detail),
            ));
            None
        }
        DaemonControl::AcousticCalibrateStart {
            sound,
            samples,
            sustained,
            append,
        } => {
            let snap = acoustic_mgr
                .start_calibration(sound, samples, sustained, append)
                .await;
            let detail = snap
                .calibration
                .as_ref()
                .map(|c| format!("start:{}", c.sound));
            hub.update_acoustic(snap, true, true);
            hub.emit_event(EventMessage::new(
                "acoustic_calibration",
                connected,
                None,
                None,
                detail,
            ));
            None
        }
        DaemonControl::AcousticCalibrateCancel => {
            let snap = acoustic_mgr.cancel_calibration().await;
            hub.update_acoustic(snap, true, true);
            hub.emit_event(EventMessage::new(
                "acoustic_calibration",
                connected,
                None,
                None,
                Some("cancelled".into()),
            ));
            None
        }
        DaemonControl::InjectAcoustic(event) => {
            let upd = acoustic_mgr.inject_event(event, now_unix_ms()).await;
            publish_acoustic_update(hub, glasses_connected, upd);
            None
        }
    }
}

async fn connect_link(link: &XrealLink) -> Result<TcpStream, std::io::Error> {
    let sock = TcpSocket::new_v4()?;
    let local_addr = SocketAddr::V4(SocketAddrV4::new(link.local_ip, 0));
    sock.bind(local_addr)?;
    let remote_addr = SocketAddr::V4(SocketAddrV4::new(link.peer_ip, link.port));
    let stream = timeout(Duration::from_secs(2), sock.connect(remote_addr))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timeout"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[allow(clippy::too_many_arguments)]
async fn reload_config_in_place(
    cfg: &mut AppConfig,
    config_path: Option<&Path>,
    idle: &Arc<IdleManager>,
    audio: &Arc<AudioManager>,
    parallax: &Arc<ParallaxManager>,
    hands_mgr: &Arc<HandsManager>,
    acoustic_mgr: &Arc<AcousticManager>,
    hub: &Arc<IpcHub>,
    worn: Option<&mut WornDetector>,
    in_maintenance: bool,
) {
    match AppConfig::load(config_path) {
        Ok(next) => {
            let (connected, worn_state, currently_worn) = match worn {
                Some(w) => {
                    w.update_config(next.worn.clone());
                    let snap = w.snapshot();
                    (true, Some(snap.state), snap.worn)
                }
                None => (false, None, false),
            };
            if !in_maintenance {
                idle.apply_config(next.idle.clone(), currently_worn).await;
                parallax.sync(&next.parallax, connected).await;
            }
            let hands_snap = hands_mgr.sync_disk_config(next.hands.clone()).await;
            let acoustic_snap = acoustic_mgr.sync_disk_config(next.acoustic.clone()).await;
            let mut next = next;
            next.hands.enabled = hands_snap.enabled;
            next.hands.mode = hands_snap.mode;
            next.acoustic.enabled = acoustic_snap.enabled;
            next.acoustic.mode = acoustic_snap.mode;
            hub.update_hands(hands_snap, true, true);
            hub.update_acoustic(acoustic_snap, true, true);
            let (prev_audio, next_audio) = audio.update_config(next.audio.clone());
            if !in_maintenance && !prev_audio && next_audio && currently_worn {
                let audio_clone = audio.clone();
                tokio::spawn(async move {
                    let ran = audio_clone.route_to_glasses().await;
                    if !ran.is_empty() {
                        eprintln!(
                            "holos: audio follow-me routed after config reload: {}",
                            ran.join(", ")
                        );
                    }
                });
            }
            hub.set_default_publish_hz(next.daemon.publish_hz);
            *cfg = next;
            eprintln!("holos: reloaded configuration");
            hub.emit_event(EventMessage::new(
                "config_reloaded",
                connected,
                worn_state,
                None,
                None,
            ));
        }
        Err(e) => {
            eprintln!("holos: config reload failed: {e}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_x1_tcp_session(
    cfg: &mut AppConfig,
    config_path: Option<&Path>,
    link: &XrealLink,
    mut stream: TcpStream,
    hub: &Arc<IpcHub>,
    idle: &Arc<IdleManager>,
    audio: &Arc<AudioManager>,
    parallax: &Arc<ParallaxManager>,
    hands_mgr: &Arc<HandsManager>,
    acoustic_mgr: &Arc<AcousticManager>,
    glasses_connected: &AtomicBool,
    active_maintenance: &mut Option<MaintenanceStatus>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<DaemonControl>,
    shut_rx: &mut watch::Receiver<bool>,
) -> Option<PendingMaintenanceAcquire> {
    parallax.sync(&cfg.parallax, true).await;
    let mut parser = StreamParser::new();
    let mut fusion = SensorFusion::new(FusionConfig::from(&cfg.fusion));
    let mut worn = WornDetector::new(cfg.worn.clone(), now_unix_ms());

    let mut device_id: Option<u64> = None;
    let mut latest_mag: Option<[f32; 3]> = None;
    let mut latest_pose: Option<PoseSnapshot> = None;

    let mut hz_window_start = Instant::now();
    let mut hz_window_count = 0u64;
    let mut measured_hz = 0.0f64;

    let init_interval = Duration::from_secs_f64(1.0 / hub.effective_broadcast_hz());
    let mut last_publish = Instant::now() - init_interval;
    let read_timeout = Duration::from_secs_f64(cfg.daemon.read_timeout_secs.clamp(0.5, 10.0));

    let caps = xreal_x1::x1_capabilities();
    let make_device = |dev_id: Option<u64>, hz: f64| DeviceInfo {
        brand: "xreal".into(),
        transport: "tcp_x1".into(),
        vendor_id: link.vendor_id.clone(),
        product_id: link.product_id.clone(),
        product: link.product.clone(),
        interface: link.interface.clone(),
        driver: link.driver.clone(),
        peer: format!("{}:{}", link.peer_ip, link.port),
        device_id: dev_id,
        imu_hz: (hz * 10.0).round() / 10.0,
        capabilities: caps.clone(),
    };

    hub.update_glasses(
        |state| {
            state.ts_ms = now_unix_ms();
            state.connected = true;
            state.device = Some(make_device(None, 0.0));
            state.worn = worn.snapshot();
            state.pose = None;
        },
        true,
    );
    hub.emit_event(EventMessage::new(
        "connected",
        true,
        Some(WornState::Unknown),
        None,
        Some(format!("{}:{} ({})", link.peer_ip, link.port, link.interface)),
    ));

    let mut buf = [0u8; 8192];
    let mut last_rx = Instant::now();
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        while let Ok(cmd) = ctrl_rx.try_recv() {
            if let Some(req) = handle_control_command(
                cmd,
                cfg,
                config_path,
                idle,
                audio,
                parallax,
                hands_mgr,
                acoustic_mgr,
                hub,
                glasses_connected,
                active_maintenance,
                Some(&mut fusion),
                Some(&mut worn),
            )
            .await
            {
                return Some(req);
            }
        }

        let n = tokio::select! {
            biased;
            res = stream.read(&mut buf) => match res {
                Ok(0) => break,
                Ok(n) => {
                    last_rx = Instant::now();
                    n
                }
                Err(e) => {
                    eprintln!("holos: TCP read error on {}: {e}", link.interface);
                    break;
                }
            },
            Some(cmd) = ctrl_rx.recv() => {
                if let Some(req) = handle_control_command(
                    cmd,
                    cfg,
                    config_path,
                    idle,
                    audio,
                    parallax,
                    hands_mgr,
                    acoustic_mgr,
                    hub,
                    glasses_connected,
                    active_maintenance,
                    Some(&mut fusion),
                    Some(&mut worn),
                )
                .await
                {
                    return Some(req);
                }
                continue;
            }
            _ = watchdog.tick() => {
                if last_rx.elapsed() >= read_timeout {
                    eprintln!(
                        "holos: stream stalled for {:.1}s on {}, reconnecting",
                        read_timeout.as_secs_f64(),
                        link.interface
                    );
                    break;
                }
                continue;
            }
            _ = shut_rx.changed() => {
                if *shut_rx.borrow() {
                    return None;
                }
                continue;
            }
        };

        parser.push(&buf[..n]);
        let now_ms = now_unix_ms();
        let mut state_dirty_event = false;

        while let Some(report) = parser.next_report() {
            if device_id.is_none() && report.device_id != 0 {
                device_id = Some(report.device_id);
            }

            match report.report_type {
                ReportType::Magnetometer => {
                    latest_mag = Some(report.mag);
                }
                ReportType::Imu => {
                    hz_window_count += 1;
                    let fused = fusion.update(
                        report.hmd_time_nanos,
                        report.gyro,
                        report.accel,
                        report.temperature_c,
                    );

                    if let Some(transition) = worn.update_imu(
                        report.hmd_time_nanos,
                        fused.gyro_rad_s,
                        fused.accel_m_s2,
                        now_ms,
                    ) {
                        state_dirty_event = true;
                        handle_worn_transition(cfg, hub, idle, audio, transition);
                    }

                    latest_pose = Some(PoseSnapshot::from_fused(fused, latest_mag));
                }
                ReportType::Unknown(_) => {}
            }
        }

        let hz_elapsed = hz_window_start.elapsed().as_secs_f64();
        if hz_elapsed >= 1.0 {
            measured_hz = hz_window_count as f64 / hz_elapsed;
            hz_window_count = 0;
            hz_window_start = Instant::now();
        }

        let broadcast_interval = Duration::from_secs_f64(1.0 / hub.effective_broadcast_hz());
        if state_dirty_event || last_publish.elapsed() >= broadcast_interval {
            last_publish = Instant::now();
            hub.update_glasses(
                |state| {
                    state.ts_ms = now_ms;
                    state.connected = true;
                    state.device = Some(make_device(device_id, measured_hz));
                    state.worn = worn.snapshot();
                    state.pose = latest_pose.clone();
                },
                state_dirty_event,
            );
        }
    }
    None
}

/// Connected session runner for multi-brand USB HID AR glasses (XREAL Air, VITURE, Rokid, RayNeo).
#[allow(clippy::too_many_arguments)]
async fn run_hid_session(
    cfg: &mut AppConfig,
    config_path: Option<&Path>,
    dev: &DetectedGlasses,
    hub: &Arc<IpcHub>,
    idle: &Arc<IdleManager>,
    audio: &Arc<AudioManager>,
    parallax: &Arc<ParallaxManager>,
    hands_mgr: &Arc<HandsManager>,
    acoustic_mgr: &Arc<AcousticManager>,
    glasses_connected: &AtomicBool,
    active_maintenance: &mut Option<MaintenanceStatus>,
    ctrl_rx: &mut mpsc::UnboundedReceiver<DaemonControl>,
    shut_rx: &mut watch::Receiver<bool>,
) -> Option<PendingMaintenanceAcquire> {
    parallax.sync(&cfg.parallax, true).await;
    let mut fusion = SensorFusion::new(FusionConfig::from(&cfg.fusion));
    let mut worn = WornDetector::new(cfg.worn.clone(), now_unix_ms());

    let (sample_tx, mut sample_rx) = mpsc::channel(256);
    let stop = Arc::new(AtomicBool::new(false));
    let handle = spawn_hid_stream(dev.clone(), sample_tx, stop.clone());

    let mut hz_window_start = Instant::now();
    let mut hz_window_count = 0u64;
    let mut measured_hz = 0.0f64;
    let mut last_publish = Instant::now();

    let make_device = |hz: f64| DeviceInfo {
        brand: dev.brand.as_str().into(),
        transport: dev.transport.as_str().into(),
        vendor_id: dev.vendor_id.clone(),
        product_id: dev.product_id.clone(),
        product: dev.model.clone(),
        interface: dev.interface.clone(),
        driver: dev.driver_name.clone(),
        peer: dev.peer.clone(),
        device_id: None,
        imu_hz: (hz * 10.0).round() / 10.0,
        capabilities: dev.capabilities.clone(),
    };

    hub.update_glasses(
        |state| {
            state.ts_ms = now_unix_ms();
            state.connected = true;
            state.device = Some(make_device(0.0));
            state.worn = worn.snapshot();
            state.pose = None;
        },
        true,
    );
    hub.emit_event(EventMessage::new(
        "connected",
        true,
        Some(WornState::Unknown),
        None,
        Some(format!("{} ({})", dev.model, dev.interface)),
    ));

    let mut pending_maint: Option<PendingMaintenanceAcquire> = None;

    loop {
        tokio::select! {
            sample = sample_rx.recv() => {
                let Some(s) = sample else { break; };
                hz_window_count += 1;
                let now_ms = now_unix_ms();
                let fused = fusion.update(s.timestamp_ns, s.gyro_rad_s, s.accel_m_s2, s.temperature_c);
                let mut dirty = false;
                if let Some(transition) = worn.update_imu(s.timestamp_ns, fused.gyro_rad_s, fused.accel_m_s2, now_ms) {
                    dirty = true;
                    handle_worn_transition(cfg, hub, idle, audio, transition);
                }

                let hz_elapsed = hz_window_start.elapsed().as_secs_f64();
                if hz_elapsed >= 1.0 {
                    measured_hz = hz_window_count as f64 / hz_elapsed;
                    hz_window_count = 0;
                    hz_window_start = Instant::now();
                }

                let broadcast_interval = Duration::from_secs_f64(1.0 / hub.effective_broadcast_hz());
                if dirty || last_publish.elapsed() >= broadcast_interval {
                    last_publish = Instant::now();
                    hub.update_glasses(
                        |state| {
                            state.ts_ms = now_ms;
                            state.connected = true;
                            state.device = Some(make_device(measured_hz));
                            state.worn = worn.snapshot();
                            state.pose = Some(PoseSnapshot::from_fused(fused, s.mag_ut));
                        },
                        dirty,
                    );
                }
            }
            Some(cmd) = ctrl_rx.recv() => {
                if let Some(req) = handle_control_command(
                    cmd,
                    cfg,
                    config_path,
                    idle,
                    audio,
                    parallax,
                    hands_mgr,
                    acoustic_mgr,
                    hub,
                    glasses_connected,
                    active_maintenance,
                    Some(&mut fusion),
                    Some(&mut worn),
                )
                .await
                {
                    pending_maint = Some(req);
                    break;
                }
            }
            _ = shut_rx.changed() => {
                if *shut_rx.borrow() {
                    break;
                }
            }
        }
    }

    // Signal stop AND drop the bounded receiver first so a worker blocked in `blocking_send`
    // wakes up immediately instead of deadlocking `handle.join()`.
    stop.store(true, Ordering::Relaxed);
    drop(sample_rx);
    let _ = handle.join();
    pending_maint
}

fn handle_worn_transition(
    cfg: &AppConfig,
    hub: &Arc<IpcHub>,
    idle: &Arc<IdleManager>,
    audio: &Arc<AudioManager>,
    transition: WornTransition,
) {
    let (prev, next, label) = match transition {
        WornTransition::InitialWorn => (WornState::Unknown, WornState::Worn, "initial_worn"),
        WornTransition::InitialNotWorn => {
            (WornState::Unknown, WornState::NotWorn, "initial_not_worn")
        }
        WornTransition::TakenOff => (WornState::Worn, WornState::NotWorn, "taken_off"),
        WornTransition::PutOn => (WornState::NotWorn, WornState::Worn, "put_on"),
    };

    eprintln!("holos: worn transition {prev:?} -> {next:?} ({label})");
    hub.emit_event(EventMessage::new(
        "worn_changed",
        true,
        Some(next),
        Some(prev),
        Some(label.to_string()),
    ));

    match transition {
        WornTransition::TakenOff => {
            let take_off_cfg = cfg.actions.on_take_off.clone();
            let hub_clone = hub.clone();
            let idle_clone = idle.clone();
            let audio_clone = audio.clone();
            tokio::spawn(async move {
                let ran = run_take_off_actions(&take_off_cfg, &idle_clone, &audio_clone).await;
                if !ran.is_empty() {
                    eprintln!("holos: take-off actions executed: {}", ran.join(", "));
                    hub_clone.emit_event(EventMessage::new(
                        "actions_executed",
                        true,
                        Some(WornState::NotWorn),
                        None,
                        Some(ran.join(",")),
                    ));
                }
            });
        }
        WornTransition::PutOn => {
            let put_on_cfg = cfg.actions.on_put_on.clone();
            let hub_clone = hub.clone();
            let idle_clone = idle.clone();
            let audio_clone = audio.clone();
            tokio::spawn(async move {
                let ran = run_put_on_actions(&put_on_cfg, &idle_clone, &audio_clone).await;
                if !ran.is_empty() {
                    eprintln!("holos: put-on actions executed: {}", ran.join(", "));
                    hub_clone.emit_event(EventMessage::new(
                        "actions_executed",
                        true,
                        Some(WornState::Worn),
                        None,
                        Some(ran.join(",")),
                    ));
                }
            });
        }
        WornTransition::InitialWorn => {
            let hub_clone = hub.clone();
            let idle_clone = idle.clone();
            let audio_clone = audio.clone();
            tokio::spawn(async move {
                let ran = run_initial_worn_actions(&idle_clone, &audio_clone).await;
                if !ran.is_empty() {
                    eprintln!("holos: initial-worn actions executed: {}", ran.join(", "));
                    hub_clone.emit_event(EventMessage::new(
                        "actions_executed",
                        true,
                        Some(WornState::Worn),
                        None,
                        Some(ran.join(",")),
                    ));
                }
            });
        }
        WornTransition::InitialNotWorn => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PRIMARY_MAGIC, REPORT_BODY_LEN, REPORT_FRAME_LEN};
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, UnixStream};

    fn make_imu_frame(ts_ns: u64, gyro: [f32; 3], accel: [f32; 3]) -> [u8; REPORT_FRAME_LEN] {
        let mut frame = [0u8; REPORT_FRAME_LEN];
        frame[0..2].copy_from_slice(&PRIMARY_MAGIC);
        frame[2..6].copy_from_slice(&(REPORT_BODY_LEN as u32).to_be_bytes());
        let body = &mut frame[6..];
        body[0x00..0x08].copy_from_slice(&0x00fe_49f8u64.to_le_bytes());
        body[0x08..0x10].copy_from_slice(&ts_ns.to_le_bytes());
        body[0x18..0x1c].copy_from_slice(&0x0Bu32.to_le_bytes());
        body[0x1c..0x20].copy_from_slice(&gyro[0].to_le_bytes());
        body[0x20..0x24].copy_from_slice(&gyro[1].to_le_bytes());
        body[0x24..0x28].copy_from_slice(&gyro[2].to_le_bytes());
        body[0x28..0x2c].copy_from_slice(&accel[0].to_le_bytes());
        body[0x2c..0x30].copy_from_slice(&accel[1].to_le_bytes());
        body[0x30..0x34].copy_from_slice(&accel[2].to_le_bytes());
        body[0x40..0x44].copy_from_slice(&33.0f32.to_le_bytes());
        frame
    }

    #[tokio::test]
    async fn end_to_end_tcp_stream_to_unix_socket() {
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();

        let producer = tokio::spawn(async move {
            let (mut sock, _) = tcp_listener.accept().await.unwrap();
            let mut ts = 1_000_000u64;
            let mut batch = Vec::with_capacity(REPORT_FRAME_LEN * 50);

            for _ in 0..600 {
                batch.extend_from_slice(&make_imu_frame(ts, [0.001, -0.001, 0.0], [0.0, -9.81, 0.0]));
                ts += 1_000_000;
                if batch.len() >= REPORT_FRAME_LEN * 50 {
                    sock.write_all(&batch).await.unwrap();
                    batch.clear();
                }
            }
            for _ in 0..500 {
                batch.extend_from_slice(&make_imu_frame(ts, [0.05, -0.30, 0.0], [0.0, -9.81, 0.0]));
                ts += 1_000_000;
                if batch.len() >= REPORT_FRAME_LEN * 50 {
                    sock.write_all(&batch).await.unwrap();
                    batch.clear();
                }
            }
            for _ in 0..1500 {
                batch.extend_from_slice(&make_imu_frame(ts, [0.0, 0.0, 0.0], [0.0, -9.81, 0.0]));
                ts += 1_000_000;
                if batch.len() >= REPORT_FRAME_LEN * 50 {
                    sock.write_all(&batch).await.unwrap();
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                sock.write_all(&batch).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let sock_path = std::env::temp_dir().join(format!(
            "holos-e2e-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = bind_socket(&sock_path).await.unwrap();
        let _guard = SocketGuard {
            primary: sock_path.clone(),
            legacy_symlink: None,
        };

        let mut cfg = AppConfig::default();
        cfg.worn.initial_decide_secs = 0.3;
        cfg.worn.on_delay_secs = 0.2;
        cfg.worn.off_delay_secs = 0.3;
        cfg.actions.on_take_off.lock_screen = false;
        cfg.actions.on_take_off.pause_media = false;
        cfg.actions.on_take_off.laptop_screen_on = false;
        cfg.actions.on_put_on.laptop_screen_off_if_auto = false;
        cfg.idle.inhibit_while_worn = false;
        cfg.audio.follow_me = false;
        cfg.parallax.enabled = false;
        cfg.hands.enabled = false;
        cfg.acoustic.enabled = false;

        let (hub, mut ctrl_rx) = IpcHub::new(60.0);
        let glasses_connected = Arc::new(AtomicBool::new(true));
        let (hands_mgr, _hands_rx) = HandsManager::new(cfg.hands.clone(), glasses_connected.clone());
        let (acoustic_mgr, _acoustic_rx) = AcousticManager::new(cfg.acoustic.clone());
        let idle = Arc::new(IdleManager::with_marker_path(
            cfg.idle.clone(),
            std::env::temp_dir().join(format!("holos-e2e-{}.idle", std::process::id())),
        ));
        let audio = Arc::new(AudioManager::new(cfg.audio.clone()));
        let parallax = Arc::new(ParallaxManager::with_marker_path(
            std::env::temp_dir().join(format!("holos-e2e-{}.glass", std::process::id())),
        ));
        let (shut_tx, mut shut_rx) = watch::channel(false);
        let server_task = tokio::spawn(serve_socket(listener, hub.clone(), shut_rx.clone()));

        let client = UnixStream::connect(&sock_path).await.unwrap();
        let (cr, mut cw) = client.into_split();
        cw.write_all(b"{\"cmd\":\"subscribe\",\"events_only\":true}\n")
            .await
            .unwrap();

        let link = XrealLink {
            interface: "lo".into(),
            driver: "cdc_ncm".into(),
            vendor_id: "3318".into(),
            product_id: "043e".into(),
            product: "XREAL 1S".into(),
            local_ip: Ipv4Addr::LOCALHOST,
            peer_ip: Ipv4Addr::LOCALHOST,
            port: tcp_addr.port(),
        };
        let stream = TcpStream::connect(tcp_addr).await.unwrap();
        let mut hands = hub.current_hands();
        hands.source = "/dev/video-test".into();
        hands.fps = 24.5;
        hands.active = true;
        hands.enabled = true;
        hub.update_hands(hands.clone(), false, false);
        let session_hub = hub.clone();
        let session_task = tokio::spawn(async move {
            let mut active_maint = None;
            let _ = run_x1_tcp_session(
                &mut cfg,
                None,
                &link,
                stream,
                &session_hub,
                &idle,
                &audio,
                &parallax,
                &hands_mgr,
                &acoustic_mgr,
                &glasses_connected,
                &mut active_maint,
                &mut ctrl_rx,
                &mut shut_rx,
            )
            .await;
        });

        let mut reader = BufReader::new(cr);
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            let Ok(Ok(n)) = timeout(Duration::from_millis(400), reader.read_line(&mut line)).await
            else {
                break;
            };
            if n == 0 {
                break;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                if v["type"] == "event" && v["event"] == "worn_changed" {
                    events.push(v["detail"].as_str().unwrap_or("").to_string());
                    if events.len() >= 3 {
                        break;
                    }
                }
            }
        }

        assert_eq!(events, vec!["initial_not_worn", "put_on", "taken_off"]);

        let snap: serde_json::Value = serde_json::from_str(&hub.current_state_json()).unwrap();
        assert_eq!(snap["v"], 2);
        assert_eq!(snap["connected"], true);
        assert_eq!(snap["device"]["brand"], "xreal");
        assert_eq!(hub.current_hands(),hands);
        assert_eq!(snap["device"]["capabilities"]["has_dimmer"], true);
        assert!(snap["pose"]["euler_deg"]["yaw"].as_f64().is_some());

        let _ = shut_tx.send(true);
        let _ = producer.await;
        let _ = session_task.await;
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn maintenance_acquire_interrupts_active_x1_tcp_session_and_quiesces() {
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();

        let producer = tokio::spawn(async move {
            let (mut sock, _) = tcp_listener.accept().await.unwrap();
            let frame = make_imu_frame(1_000_000, [0.0, 0.0, 0.0], [0.0, -9.81, 0.0]);
            for _ in 0..200 {
                if sock.write_all(&frame).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let mut cfg = AppConfig::default();
        cfg.parallax.enabled = false;
        cfg.hands.enabled = false;
        let (hub, mut ctrl_rx) = IpcHub::new(30.0);
        let glasses_connected = Arc::new(AtomicBool::new(true));
        let (hands_mgr, _hands_rx) = HandsManager::new(cfg.hands.clone(), glasses_connected.clone());
        let (acoustic_mgr, _acoustic_rx) = AcousticManager::new(cfg.acoustic.clone());
        let idle = Arc::new(IdleManager::new(cfg.idle.clone()));
        let audio = Arc::new(AudioManager::new(cfg.audio.clone()));
        let parallax = Arc::new(ParallaxManager::with_marker_path(
            std::env::temp_dir().join(format!("holos-maint-e2e-{}.glass", std::process::id())),
        ));
        let (shut_tx, mut shut_rx) = watch::channel(false);

        let link = XrealLink {
            interface: "lo".into(),
            driver: "cdc_ncm".into(),
            vendor_id: "3318".into(),
            product_id: "043e".into(),
            product: "XREAL 1S".into(),
            local_ip: Ipv4Addr::LOCALHOST,
            peer_ip: Ipv4Addr::LOCALHOST,
            port: tcp_addr.port(),
        };
        let stream = TcpStream::connect(tcp_addr).await.unwrap();
        let session_hub = hub.clone();
        let session_idle = idle.clone();
        let session_parallax = parallax.clone();
        let session_flag = glasses_connected.clone();
        let session_task = tokio::spawn(async move {
            let mut active_maint = None;
            let pending = run_x1_tcp_session(
                &mut cfg,
                None,
                &link,
                stream,
                &session_hub,
                &session_idle,
                &audio,
                &session_parallax,
                &hands_mgr,
                &acoustic_mgr,
                &session_flag,
                &mut active_maint,
                &mut ctrl_rx,
                &mut shut_rx,
            )
            .await;
            if let Some(req) = pending {
                enter_maintenance(
                    req,
                    &session_idle,
                    &session_parallax,
                    &session_hub,
                    &session_flag,
                    &mut active_maint,
                )
                .await;
            }
            active_maint
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        hub.ctrl_tx
            .send(DaemonControl::MaintenanceAcquire {
                session_id: "fw-sim-1".into(),
                kind: "firmware".into(),
                phase: "quiesced".into(),
                reply: reply_tx,
            })
            .unwrap();

        let status = timeout(Duration::from_secs(2), reply_rx)
            .await
            .expect("quiesce timeout")
            .unwrap()
            .unwrap();
        assert!(status.active && status.hardware_access_blocked);
        assert_eq!(status.session_id.as_deref(), Some("fw-sim-1"));
        assert!(!glasses_connected.load(Ordering::Relaxed));
        let snap: serde_json::Value = serde_json::from_str(&hub.current_state_json()).unwrap();
        assert_eq!(snap["connected"], false);
        assert_eq!(snap["maintenance"]["active"], true);

        let _ = shut_tx.send(true);
        let _ = session_task.await;
        let _ = producer.await;
    }
}
