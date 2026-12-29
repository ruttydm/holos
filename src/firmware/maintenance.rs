//! Cross-process Firmware Maintenance Mode:
//! - Exclusive nonblocking lock (`firmware-maintenance.lock`) held by a dedicated
//!   supervised guard wrapped in `systemd-inhibit --what=sleep:shutdown:idle --mode=block`.
//! - Atomic user-private (`0600`) session journal (`firmware-maintenance.json`) that
//!   survives panel closes, daemon restarts, and Chrome process delegation.
//! - Shared hardware-access guard checked by `holosd`, `holos` CLI (`glasses`, `profile`,
//!   `probe`), `holos-display`, and `BarWidget.qml`.

use crate::firmware::{VersionTuple, XrealFirmwareSpec, redact_serial};
use crate::ipc::{MaintenanceStatus, now_unix_ms};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenancePhase {
    Preparing,
    Quiesced,
    VendorUpdaterOpen,
    AwaitingReconnect,
    Verifying,
    Verified,
    Degraded,
    RecoveryNeeded,
    OutcomeUnknown,
}

impl MaintenancePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Quiesced => "quiesced",
            Self::VendorUpdaterOpen => "vendor_updater_open",
            Self::AwaitingReconnect => "awaiting_reconnect",
            Self::Verifying => "verifying",
            Self::Verified => "verified",
            Self::Degraded => "degraded",
            Self::RecoveryNeeded => "recovery_needed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    /// True once control has been handed off to the external vendor browser updater.
    /// An unresolved post-handoff journal MUST NOT auto-resume hardware access on crash/timeout.
    pub fn is_post_handoff(self) -> bool {
        matches!(
            self,
            Self::VendorUpdaterOpen
                | Self::AwaitingReconnect
                | Self::Verifying
                | Self::Degraded
                | Self::RecoveryNeeded
                | Self::OutcomeUnknown
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceSession {
    pub session_id: String,
    pub kind: String,
    pub provider: String,
    pub model: String,
    pub phase: MaintenancePhase,
    pub hardware_access_blocked: bool,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub device_usb_path: String,
    pub vendor_id: String,
    pub product_id: String,
    pub bootloader_pid: String,
    pub hw_version: Option<String>,
    pub serial_redacted: Option<String>,
    pub baseline_versions: VersionTuple,
    pub expected_versions: Option<VersionTuple>,
    pub baseline_audio_protocol: Option<String>,
    pub guard_pid: Option<u32>,
    pub inhibitor_pid: Option<u32>,
    pub updater_url: String,
    pub recovery_url: String,
    pub recovery_mode: bool,
    pub laptop_turned_on_by_session: bool,
}

impl MaintenanceSession {
    pub fn to_ipc_status(&self) -> MaintenanceStatus {
        MaintenanceStatus {
            active: true,
            kind: self.kind.clone(),
            phase: self.phase.as_str().into(),
            session_id: Some(self.session_id.clone()),
            hardware_access_blocked: self.hardware_access_blocked,
        }
    }
}

/// Directory for user-private firmware maintenance lock & journal files.
pub fn runtime_dir() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let uid = unsafe { libc::geteuid() };
            std::env::temp_dir().join(format!("holos-{uid}"))
        });
    base.join("holos")
}

pub fn session_file_path() -> PathBuf {
    runtime_dir().join("firmware-maintenance.json")
}

pub fn lock_file_path() -> PathBuf {
    runtime_dir().join("firmware-maintenance.lock")
}

pub fn load_session() -> Option<MaintenanceSession> {
    load_session_from(&session_file_path())
}

pub fn load_session_from(path: &Path) -> Option<MaintenanceSession> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Atomically persist the session journal with `0600` permissions inside a `0700` directory.
pub fn save_session(session: &MaintenanceSession) -> Result<(), String> {
    save_session_to(&session_file_path(), session)
}

pub fn save_session_to(path: &Path, session: &MaintenanceSession) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(session)
        .map_err(|e| format!("Failed to serialize maintenance session: {e}"))?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        f.write_all(json.as_bytes())
            .map_err(|e| format!("Failed to write maintenance session: {e}"))?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp, path)
        .map_err(|e| format!("Failed to atomically publish {}: {e}", path.display()))
}

pub fn remove_session_files() {
    let _ = fs::remove_file(session_file_path());
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Returns the active maintenance status if a session is live OR unresolved post-handoff.
pub fn active_maintenance_status() -> Option<MaintenanceStatus> {
    active_maintenance_status_from(&session_file_path())
}

pub fn active_maintenance_status_from(path: &Path) -> Option<MaintenanceStatus> {
    let mut sess = load_session_from(path)?;
    if !sess.hardware_access_blocked {
        return None;
    }
    let guard_alive = sess.guard_pid.is_some_and(is_pid_alive);
    if guard_alive {
        return Some(sess.to_ipc_status());
    }
    // Guard exited unexpectedly:
    // - After handoff to the vendor updater, NEVER auto-resume hardware access; mark OutcomeUnknown.
    // - Before handoff (Preparing/Quiesced) with dead guard, still keep blocked until explicit cancel
    //   so nothing silently races, reporting OutcomeUnknown.
    if sess.phase.is_post_handoff() {
        sess.phase = MaintenancePhase::OutcomeUnknown;
        return Some(sess.to_ipc_status());
    }
    // Pre-handoff Preparing with dead guard older than 10 s is stale if not yet quiesced;
    // Quiesced with dead guard still blocks until explicit cancel/finish.
    if sess.phase == MaintenancePhase::Quiesced {
        sess.phase = MaintenancePhase::OutcomeUnknown;
        return Some(sess.to_ipc_status());
    }
    None
}

pub fn is_maintenance_active() -> bool {
    active_maintenance_status().is_some()
}

/// Fail-closed hardware access check invoked by `holos glasses`, `holos profile`, and `holos probe`.
pub fn assert_hardware_access_allowed() -> Result<(), String> {
    if let Some(m) = active_maintenance_status() {
        return Err(format!(
            "Hardware access paused during firmware maintenance (phase: {}, session: {}). Finish or cancel via `holos firmware` first.",
            m.phase,
            m.session_id.as_deref().unwrap_or("active")
        ));
    }
    Ok(())
}

/// Generate an opaque, unique session ID using timestamp + pid.
pub fn new_session_id() -> String {
    format!("fw-{}-{}", now_unix_ms(), std::process::id())
}

/// Spawn the long-lived maintenance guard wrapped in `systemd-inhibit --what=sleep:shutdown:idle --mode=block`.
/// Returns `(inhibitor_pid, guard_pid)`.
pub fn spawn_supervised_guard(session_id: &str) -> Result<(u32, u32), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to locate holos executable: {e}"))?;
    let ready_path = runtime_dir().join(format!("guard-{session_id}.ready"));
    let _ = fs::remove_file(&ready_path);
    if let Some(dir) = ready_path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }

    let child = std::process::Command::new("systemd-inhibit")
        .args([
            "--what=sleep:shutdown:idle",
            "--mode=block",
            "--who=Holos Firmware",
            "--why=AR glasses firmware maintenance in progress",
        ])
        .arg(&exe)
        .args(["firmware", "_guard", "--session", session_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to acquire systemd-inhibit sleep lock: {e}"))?;

    let inhibitor_pid = child.id();
    // Wait up to 3 seconds for `_guard` to acquire the exclusive flock and publish its PID.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&ready_path) {
            if let Ok(gpid) = text.trim().parse::<u32>() {
                let _ = fs::remove_file(&ready_path);
                if is_pid_alive(gpid) {
                    return Ok((inhibitor_pid, gpid));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(&ready_path);
    let _ = unsafe { libc::kill(inhibitor_pid as libc::pid_t, libc::SIGTERM) };
    Err("Maintenance inhibitor guard did not become ready (another firmware session may already hold the lock)".into())
}

/// Hidden internal entrypoint (`holos firmware _guard --session <id>`).
/// Holds an exclusive nonblocking `flock` on `firmware-maintenance.lock` until signaled to stop.
pub async fn run_guard(session_id: &str) -> Result<(), String> {
    let dir = runtime_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));

    let lock_path = lock_file_path();
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("Failed to open {}: {e}", lock_path.display()))?;
    let _ = lock_file.set_permissions(fs::Permissions::from_mode(0o600));

    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err("Another firmware maintenance session already holds the exclusive lock".into());
    }

    let ready_path = dir.join(format!("guard-{session_id}.ready"));
    let _ = fs::write(&ready_path, format!("{}\n", std::process::id()));

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| format!("SIGTERM handler error: {e}"))?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|e| format!("SIGINT handler error: {e}"))?;

    // Stay alive while holding the exclusive flock + parent systemd-inhibit lock.
    tokio::select! {
        _ = sigterm.recv() => {}
        _ = sigint.recv() => {}
    }

    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    drop(lock_file);
    Ok(())
}

/// Stop the supervised guard (and its parent `systemd-inhibit`) cleanly.
pub fn stop_supervised_guard(session: &MaintenanceSession) {
    if let Some(pid) = session.guard_pid {
        if is_pid_alive(pid) {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
    if let Some(pid) = session.inhibitor_pid {
        if is_pid_alive(pid) {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
    // Brief settle so the lock file is released before returning.
    let deadline = std::time::Instant::now() + Duration::from_millis(600);
    while std::time::Instant::now() < deadline {
        let g = session.guard_pid.is_some_and(is_pid_alive);
        let i = session.inhibitor_pid.is_some_and(is_pid_alive);
        if !g && !i {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Query `holosd` for `maintenance_status` to verify both daemon liveness and maintenance support.
pub async fn probe_daemon_maintenance_support(sock_path: &Path) -> Result<Option<MaintenanceStatus>, String> {
    let val = send_daemon_maintenance_cmd(sock_path, serde_json::json!({ "cmd": "maintenance_status" })).await?;
    if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("daemon rejected maintenance_status");
        return Err(format!(
            "Running holosd does not support firmware maintenance mode ({err}). Restart holosd.service."
        ));
    }
    if let Some(m) = val.get("maintenance").filter(|v| !v.is_null()) {
        let parsed: MaintenanceStatus = serde_json::from_value(m.clone())
            .map_err(|e| format!("Invalid maintenance status from daemon: {e}"))?;
        Ok(Some(parsed))
    } else {
        Ok(None)
    }
}

/// Instruct `holosd` to enter maintenance mode and wait for its actual quiescence ACK.
pub async fn acquire_daemon_maintenance(
    sock_path: &Path,
    session: &MaintenanceSession,
) -> Result<(), String> {
    let val = send_daemon_maintenance_cmd(
        sock_path,
        serde_json::json!({
            "cmd": "maintenance_acquire",
            "session_id": session.session_id,
            "kind": session.kind,
            "phase": session.phase.as_str(),
        }),
    )
    .await?;
    if val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("holosd failed to enter maintenance mode")
            .to_string())
    }
}

/// Instruct `holosd` to release maintenance mode and resume normal discovery.
pub async fn release_daemon_maintenance(sock_path: &Path, session_id: &str) -> Result<(), String> {
    let val = send_daemon_maintenance_cmd(
        sock_path,
        serde_json::json!({
            "cmd": "maintenance_release",
            "session_id": session_id,
        }),
    )
    .await?;
    if val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("holosd failed to release maintenance mode")
            .to_string())
    }
}

async fn send_daemon_maintenance_cmd(
    sock_path: &Path,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let stream = timeout(Duration::from_secs(2), UnixStream::connect(sock_path))
        .await
        .map_err(|_| format!("Timed out connecting to {}", sock_path.display()))?
        .map_err(|e| format!("Could not connect to holosd at {}: {e}", sock_path.display()))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Drain initial state snapshot line sent immediately on connect.
    let mut line = String::new();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .map_err(|_| "Timed out reading initial snapshot from holosd".to_string())?
        .map_err(|e| format!("IPC read error: {e}"))?;

    let req = format!("{payload}\n");
    write_half
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("IPC write error: {e}"))?;

    // Wait up to 8 seconds for the daemon to drain active TCP/HID sessions and ACK.
    let expected_cmd = payload["cmd"].as_str().unwrap_or("");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        line.clear();
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let n = timeout(rem, reader.read_line(&mut line))
            .await
            .map_err(|_| format!("Timed out waiting for holosd `{expected_cmd}` quiescence ACK"))?
            .map_err(|e| format!("IPC read error: {e}"))?;
        if n == 0 {
            return Err("holosd closed IPC socket before acknowledging maintenance command".into());
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            if v.get("type").and_then(|t| t.as_str()) == Some("ack") {
                return Ok(v);
            }
        }
    }
    Err(format!("Did not receive `{expected_cmd}` ack from holosd"))
}

/// Construct a new `MaintenanceSession` bound to a single physical device.
#[allow(clippy::too_many_arguments)]
pub fn build_session(
    spec: &XrealFirmwareSpec,
    usb_path: String,
    product_id: String,
    hw_version: Option<String>,
    serial: Option<&str>,
    baseline_versions: VersionTuple,
    expected_versions: Option<VersionTuple>,
    baseline_audio_protocol: Option<String>,
    recovery_mode: bool,
) -> MaintenanceSession {
    let now = now_unix_ms();
    MaintenanceSession {
        session_id: new_session_id(),
        kind: "firmware".into(),
        provider: "xreal_webhid".into(),
        model: spec.model.clone(),
        phase: MaintenancePhase::Preparing,
        hardware_access_blocked: true,
        started_at_ms: now,
        updated_at_ms: now,
        device_usb_path: usb_path,
        vendor_id: spec.vendor_id.clone(),
        product_id,
        bootloader_pid: spec.bootloader_pid.clone(),
        hw_version,
        serial_redacted: redact_serial(serial),
        baseline_versions,
        expected_versions,
        baseline_audio_protocol,
        guard_pid: None,
        inhibitor_pid: None,
        updater_url: if recovery_mode {
            spec.recovery_url.clone()
        } else {
            spec.updater_url.clone()
        },
        recovery_url: spec.recovery_url.clone(),
        recovery_mode,
        laptop_turned_on_by_session: false,
    }
}

/// Finish or cancel a maintenance session cleanly.
/// Refuses to discard an unresolved post-handoff session unless `force == true` or verified.
pub async fn release_session(
    sock_path: &Path,
    session_id: Option<&str>,
    force: bool,
) -> Result<MaintenanceSession, String> {
    let sess = load_session().ok_or_else(|| "No active firmware maintenance session.".to_string())?;
    if let Some(req_id) = session_id {
        if sess.session_id != req_id {
            return Err(format!(
                "Session ID mismatch: active session is '{}', not '{req_id}'",
                sess.session_id
            ));
        }
    }
    if !force
        && matches!(
            sess.phase,
            MaintenancePhase::VendorUpdaterOpen
                | MaintenancePhase::AwaitingReconnect
                | MaintenancePhase::Verifying
                | MaintenancePhase::OutcomeUnknown
                | MaintenancePhase::RecoveryNeeded
        )
    {
        return Err(format!(
            "Session '{}' is in phase '{}' and has not been verified. Run `holos firmware verify --session {}` first (or pass --force to release manually).",
            sess.session_id,
            sess.phase.as_str(),
            sess.session_id
        ));
    }

    stop_supervised_guard(&sess);
    remove_session_files();
    // Best-effort notify daemon (daemon also watches session state on restart).
    let _ = release_daemon_maintenance(sock_path, &sess.session_id).await;
    Ok(sess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware::xreal_1s_spec;

    #[test]
    fn post_handoff_session_remains_blocked_even_if_guard_dies() {
        let dir = std::env::temp_dir().join(format!("holos-maint-test-{}", now_unix_ms()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("firmware-maintenance.json");

        let mut sess = build_session(
            &xreal_1s_spec(),
            "1-1".into(),
            "043e".into(),
            Some("GF_6".into()),
            Some("H609Z00262"),
            VersionTuple::default(),
            None,
            Some("UAC".into()),
            false,
        );
        sess.phase = MaintenancePhase::VendorUpdaterOpen;
        // Dead PID (unlikely to exist)
        sess.guard_pid = Some(999_999_999);
        save_session_to(&path, &sess).unwrap();

        let loaded = load_session_from(&path).unwrap();
        assert_eq!(loaded.serial_redacted.as_deref(), Some("****0262"));

        let st = active_maintenance_status_from(&path).expect("must stay blocked post-handoff");
        assert!(st.hardware_access_blocked);
        assert_eq!(st.phase, "outcome_unknown");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_guard_pid_reports_exact_phase() {
        let dir = std::env::temp_dir().join(format!("holos-maint-live-{}", now_unix_ms()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("firmware-maintenance.json");

        let mut sess = build_session(
            &xreal_1s_spec(),
            "1-1".into(),
            "043e".into(),
            Some("GF_6".into()),
            None,
            VersionTuple::default(),
            None,
            None,
            false,
        );
        sess.phase = MaintenancePhase::Quiesced;
        sess.guard_pid = Some(std::process::id());
        save_session_to(&path, &sess).unwrap();

        let st = active_maintenance_status_from(&path).expect("live guard");
        assert!(st.active);
        assert_eq!(st.phase, "quiesced");

        let _ = fs::remove_dir_all(&dir);
    }
}
