//! Strictly read-only post-upgrade verification inside Firmware Maintenance Mode.
//!
//! Checks:
//! 1. Physical USB re-enumeration in runtime mode (`3318:043e`) vs stuck bootloader (`3318:043d`).
//! 2. USB Ethernet (`cdc_ncm` / `cdc_ether`, `169.254.2.1`) availability (with OSD TCP/IP hint).
//! 3. Passive 3-second port `52998` IMU stream verification (`StreamParser`, advancing timestamps,
//!    0 dropped bytes, finite samples, sane ~1000 Hz rate).
//! 4. Allowlisted read-only port `52999` verification: all 3 component versions, audio protocol,
//!    level bounds, and live (non-fallback) spatial range provenance.
//! 5. PipeWire sink detection + optional user-initiated low-volume audio test.

use crate::control::GlassesControlClient;
use crate::discovery::{DEFAULT_IMU_PORT, discover_links};
use crate::firmware::{
    CheckResult, CheckSeverity, FIRMWARE_SCHEMA_VERSION, SafetyCheck, VersionTuple,
    maintenance::{self, MaintenancePhase, MaintenanceSession},
    scan_physical_glasses_usb,
};
use crate::protocol::{ReportType, StreamParser};
use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, SocketAddrV4};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::TcpSocket;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyOutcome {
    Verified,
    UpdatedWithWarnings,
    Unchanged,
    Incomplete,
    RecoveryNeeded,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImuVerifyMetrics {
    pub imu_reports: u64,
    pub mag_reports: u64,
    pub dropped_bytes: u64,
    pub non_finite_reports: u64,
    pub measured_hz: f64,
    pub timestamps_monotonic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub schema: u32,
    pub session_id: Option<String>,
    pub outcome: VerifyOutcome,
    pub summary: String,
    pub installed: VersionTuple,
    pub expected: Option<VersionTuple>,
    pub baseline: Option<VersionTuple>,
    pub imu: Option<ImuVerifyMetrics>,
    pub audio_sink_found: bool,
    pub checks: Vec<SafetyCheck>,
    pub recovery_url: String,
    pub support_url: String,
}

/// Run read-only post-upgrade verification for an active maintenance session (or standalone).
pub async fn run_verification(session: Option<&mut MaintenanceSession>) -> VerifyReport {
    let mut checks = Vec::new();
    let (session_id, expected, baseline, baseline_audio, runtime_pid, boot_pid, recovery_url) =
        match session.as_deref() {
            Some(s) => (
                Some(s.session_id.clone()),
                s.expected_versions.clone(),
                Some(s.baseline_versions.clone()),
                s.baseline_audio_protocol.clone(),
                s.product_id.clone(),
                s.bootloader_pid.clone(),
                s.recovery_url.clone(),
            ),
            None => (
                None,
                None,
                None,
                None,
                "043e".into(),
                "043d".into(),
                "https://www.xreal.com/ota/recovery?otaDebug=1".into(),
            ),
        };
    let support_url = "https://www.xreal.com/support".to_string();

    // 1. Physical USB check
    let usb_devs = scan_physical_glasses_usb();
    let in_bootloader = usb_devs
        .iter()
        .any(|d| d.bootloader_mode || d.product_id.eq_ignore_ascii_case(&boot_pid));
    if in_bootloader {
        checks.push(SafetyCheck {
            id: "verify.usb".into(),
            title: "USB runtime mode".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "Glasses are in U-Boot bootloader mode (3318:{boot_pid}) instead of runtime mode (3318:{runtime_pid})."
            ),
            remediation: Some(
                "Open XREAL's official recovery portal (wipes user data and restores recovery build v1.8.1).".into(),
            ),
            action: Some("open_recovery".into()),
        });
        if let Some(s) = session {
            s.phase = MaintenancePhase::RecoveryNeeded;
            s.updated_at_ms = crate::ipc::now_unix_ms();
            let _ = maintenance::save_session(s);
        }
        return VerifyReport {
            schema: FIRMWARE_SCHEMA_VERSION,
            session_id,
            outcome: VerifyOutcome::RecoveryNeeded,
            summary: "Glasses remained in bootloader mode. Official recovery is required.".into(),
            installed: VersionTuple::default(),
            expected,
            baseline,
            imu: None,
            audio_sink_found: false,
            checks,
            recovery_url,
            support_url,
        };
    }

    let runtime_present = usb_devs
        .iter()
        .any(|d| d.product_id.eq_ignore_ascii_case(&runtime_pid));
    if !runtime_present {
        checks.push(SafetyCheck {
            id: "verify.usb".into(),
            title: "USB runtime mode".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!("Glasses (3318:{runtime_pid}) are not enumerated on USB yet."),
            remediation: Some(
                "Wait for the glasses to finish rebooting, or unplug and replug the USB-C cable once, then click Verify again.".into(),
            ),
            action: None,
        });
        if let Some(s) = session {
            s.phase = MaintenancePhase::AwaitingReconnect;
            s.updated_at_ms = crate::ipc::now_unix_ms();
            let _ = maintenance::save_session(s);
        }
        return VerifyReport {
            schema: FIRMWARE_SCHEMA_VERSION,
            session_id,
            outcome: VerifyOutcome::Incomplete,
            summary: "Glasses have not reconnected in runtime mode yet.".into(),
            installed: VersionTuple::default(),
            expected,
            baseline,
            imu: None,
            audio_sink_found: false,
            checks,
            recovery_url,
            support_url,
        };
    }

    checks.push(SafetyCheck {
        id: "verify.usb".into(),
        title: "USB runtime mode".into(),
        severity: CheckSeverity::Block,
        result: CheckResult::Pass,
        message: format!("Glasses reconnected in runtime mode (3318:{runtime_pid})."),
        remediation: None,
        action: None,
    });

    // 2. USB Ethernet (`cdc_ncm` / `cdc_ether`) link check
    let links = discover_links(DEFAULT_IMU_PORT);
    let Some(link) = links.into_iter().next() else {
        checks.push(SafetyCheck {
            id: "verify.usb_net".into(),
            title: "USB Ethernet (169.254.2.1)".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "USB device is present, but no 169.254.x.x network link came up.".into(),
            remediation: Some(
                "Wait a few seconds and retry, or check the glasses OSD: Other → Serial Number (hold X 5 s) → Developer → TCP/IP ON.".into(),
            ),
            action: None,
        });
        if let Some(s) = session {
            s.phase = MaintenancePhase::OutcomeUnknown;
            s.updated_at_ms = crate::ipc::now_unix_ms();
            let _ = maintenance::save_session(s);
        }
        return VerifyReport {
            schema: FIRMWARE_SCHEMA_VERSION,
            session_id,
            outcome: VerifyOutcome::Incomplete,
            summary: "USB returned, but USB Ethernet (TCP/IP) is missing.".into(),
            installed: VersionTuple::default(),
            expected,
            baseline,
            imu: None,
            audio_sink_found: false,
            checks,
            recovery_url,
            support_url,
        };
    };

    checks.push(SafetyCheck {
        id: "verify.usb_net".into(),
        title: "USB Ethernet".into(),
        severity: CheckSeverity::Block,
        result: CheckResult::Pass,
        message: format!("{} ({}) -> {}", link.interface, link.driver, link.peer_ip),
        remediation: None,
        action: None,
    });

    // 3. Passive 3-second IMU stream verification on port 52998
    let (imu_metrics, imu_check) = verify_imu_stream(&link).await;
    checks.push(imu_check);

    // 4. Read-only port 52999 control & version check
    let mut installed = VersionTuple::default();
    let mut control_ok = false;
    let mut control_warnings = false;

    match GlassesControlClient::connect_discovered().await {
        Ok(mut client) => {
            let st = client.query_state().await;
            installed = VersionTuple::from_glasses(&st);
            control_ok = installed.is_complete();

            // Version verification
            let version_check = evaluate_version_check(&installed, expected.as_ref(), baseline.as_ref());
            if version_check.result == CheckResult::Warn {
                control_warnings = true;
            }
            checks.push(version_check);

            // Spatial range provenance check (catches silent fallback masking!)
            let range_check = match (st.screen_size_limits_live, st.screen_distance_limits_live) {
                (Some(true), Some(true)) => SafetyCheck {
                    id: "verify.spatial_ranges".into(),
                    title: "Control RPCs (port 52999)".into(),
                    severity: CheckSeverity::Warn,
                    result: CheckResult::Pass,
                    message: "Live spatial screen size/distance getters and property limits responded cleanly.".into(),
                    remediation: None,
                    action: None,
                },
                (Some(false), _) | (_, Some(false)) => {
                    control_warnings = true;
                    SafetyCheck {
                        id: "verify.spatial_ranges".into(),
                        title: "Control RPCs (port 52999)".into(),
                        severity: CheckSeverity::Warn,
                        result: CheckResult::Warn,
                        message: "One or more spatial screen limit getters fell back to defaults — firmware RPC compatibility may have shifted.".into(),
                        remediation: Some("Test screen size/distance controls carefully before saving profiles.".into()),
                        action: None,
                    }
                }
                _ => {
                    control_warnings = true;
                    SafetyCheck {
                        id: "verify.spatial_ranges".into(),
                        title: "Control RPCs (port 52999)".into(),
                        severity: CheckSeverity::Warn,
                        result: CheckResult::Warn,
                        message: "Screen size/distance getters did not answer (expected on older builds or during mode settle).".into(),
                        remediation: None,
                        action: None,
                    }
                }
            };
            checks.push(range_check);

            // Audio protocol check
            let audio_proto = st.audio_protocol.as_deref().unwrap_or("unknown");
            let audio_changed = baseline_audio
                .as_deref()
                .is_some_and(|b| !b.eq_ignore_ascii_case(audio_proto));
            if audio_changed || !audio_proto.eq_ignore_ascii_case("UAC") {
                control_warnings = true;
                checks.push(SafetyCheck {
                    id: "verify.audio_protocol".into(),
                    title: "Audio protocol".into(),
                    severity: CheckSeverity::Warn,
                    result: CheckResult::Warn,
                    message: format!("Glasses report audio protocol '{audio_proto}' (UAC recommended on Linux)."),
                    remediation: Some("Verify sound in the glasses; toggle UAC/DP in the glasses OSD if audio is missing or distorted.".into()),
                    action: None,
                });
            } else {
                checks.push(SafetyCheck {
                    id: "verify.audio_protocol".into(),
                    title: "Audio protocol".into(),
                    severity: CheckSeverity::Warn,
                    result: CheckResult::Pass,
                    message: format!("Audio protocol confirmed as {audio_proto}."),
                    remediation: None,
                    action: None,
                });
            }
        }
        Err(e) => {
            checks.push(SafetyCheck {
                id: "verify.control".into(),
                title: "Control RPCs (port 52999)".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Fail,
                message: format!("Could not query port 52999: {e}"),
                remediation: Some("Wait a few seconds and retry verification.".into()),
                action: None,
            });
        }
    }

    // 5. PipeWire sink presence check
    let audio_sink_found = check_pipewire_xreal_sink().await;
    checks.push(SafetyCheck {
        id: "verify.audio_sink".into(),
        title: "PipeWire audio sink".into(),
        severity: CheckSeverity::Warn,
        result: if audio_sink_found {
            CheckResult::Pass
        } else {
            CheckResult::Warn
        },
        message: if audio_sink_found {
            "XREAL USB audio sink detected. Run the low-volume audio test to check stereo clarity.".into()
        } else {
            "XREAL PipeWire audio sink was not found yet (check OSD UAC audio mode).".into()
        },
        remediation: None,
        action: if audio_sink_found {
            Some("audio_test".into())
        } else {
            None
        },
    });

    let outcome = classify_outcome(
        &installed,
        expected.as_ref(),
        baseline.as_ref(),
        control_ok,
        &checks,
        control_warnings || !audio_sink_found,
    );

    let summary = match outcome {
        VerifyOutcome::Verified => format!(
            "Verified {}. IMU tracking, control RPCs, and USB audio look healthy.",
            installed.short_sw().unwrap_or_else(|| "firmware".into())
        ),
        VerifyOutcome::UpdatedWithWarnings => format!(
            "Updated to {}, with warnings — review the diagnostics below before resuming automation.",
            installed.short_sw().unwrap_or_else(|| "target firmware".into())
        ),
        VerifyOutcome::Unchanged => format!(
            "Installed firmware is unchanged ({}). You can safely finish maintenance.",
            installed.short_sw().unwrap_or_else(|| "original build".into())
        ),
        VerifyOutcome::Incomplete => {
            "Firmware versions are partial or verification did not complete cleanly.".into()
        }
        VerifyOutcome::RecoveryNeeded => {
            "Device needs official recovery via xreal.com/ota/recovery.".into()
        }
    };

    if let Some(s) = session {
        s.phase = match outcome {
            VerifyOutcome::Verified | VerifyOutcome::Unchanged => MaintenancePhase::Verified,
            VerifyOutcome::UpdatedWithWarnings => MaintenancePhase::Degraded,
            VerifyOutcome::Incomplete => MaintenancePhase::OutcomeUnknown,
            VerifyOutcome::RecoveryNeeded => MaintenancePhase::RecoveryNeeded,
        };
        s.updated_at_ms = crate::ipc::now_unix_ms();
        let _ = maintenance::save_session(s);
    }

    VerifyReport {
        schema: FIRMWARE_SCHEMA_VERSION,
        session_id,
        outcome,
        summary,
        installed,
        expected,
        baseline,
        imu: imu_metrics,
        audio_sink_found,
        checks,
        recovery_url,
        support_url,
    }
}

async fn verify_imu_stream(
    link: &crate::discovery::XrealLink,
) -> (Option<ImuVerifyMetrics>, SafetyCheck) {
    let sock = match TcpSocket::new_v4() {
        Ok(s) => s,
        Err(e) => {
            return (
                None,
                SafetyCheck {
                    id: "verify.imu".into(),
                    title: "IMU telemetry (port 52998)".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Fail,
                    message: format!("Socket error: {e}"),
                    remediation: None,
                    action: None,
                },
            );
        }
    };
    let _ = sock.bind(SocketAddr::V4(SocketAddrV4::new(link.local_ip, 0)));
    let remote = SocketAddr::V4(SocketAddrV4::new(link.peer_ip, link.port));
    let mut stream = match timeout(Duration::from_secs(2), sock.connect(remote)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return (
                None,
                SafetyCheck {
                    id: "verify.imu".into(),
                    title: "IMU telemetry (port 52998)".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Fail,
                    message: format!("Could not connect to IMU port 52998: {e}"),
                    remediation: None,
                    action: None,
                },
            );
        }
        Err(_) => {
            return (
                None,
                SafetyCheck {
                    id: "verify.imu".into(),
                    title: "IMU telemetry (port 52998)".into(),
                    severity: CheckSeverity::Block,
                    result: CheckResult::Fail,
                    message: "Timed out connecting to IMU port 52998.".into(),
                    remediation: None,
                    action: None,
                },
            );
        }
    };

    let mut parser = StreamParser::new();
    let mut buf = [0u8; 8192];
    let started = Instant::now();
    let deadline = started + Duration::from_secs(3);
    let mut last_ts: Option<u64> = None;
    let mut monotonic = true;

    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match timeout(rem.min(Duration::from_millis(500)), stream.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                parser.push(&buf[..n]);
                while let Some(r) = parser.next_report() {
                    if r.report_type == ReportType::Imu {
                        if let Some(prev) = last_ts {
                            if r.hmd_time_nanos <= prev {
                                monotonic = false;
                            }
                        }
                        last_ts = Some(r.hmd_time_nanos);
                    }
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }

    let elapsed = started.elapsed().as_secs_f64().max(0.1);
    let hz = (parser.stats.imu_reports as f64 / elapsed * 10.0).round() / 10.0;
    let metrics = ImuVerifyMetrics {
        imu_reports: parser.stats.imu_reports,
        mag_reports: parser.stats.mag_reports,
        dropped_bytes: parser.stats.dropped_bytes,
        non_finite_reports: parser.stats.non_finite_reports,
        measured_hz: hz,
        timestamps_monotonic: monotonic,
    };

    let check = if metrics.imu_reports < 100 || !metrics.timestamps_monotonic || metrics.non_finite_reports > 0 {
        SafetyCheck {
            id: "verify.imu".into(),
            title: "IMU telemetry (port 52998)".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "IMU stream degraded ({} reports @ {:.0} Hz, dropped={} B, non_finite={}, monotonic={}).",
                metrics.imu_reports,
                metrics.measured_hz,
                metrics.dropped_bytes,
                metrics.non_finite_reports,
                metrics.timestamps_monotonic
            ),
            remediation: Some("Unplug and replug the glasses once and re-run verification.".into()),
            action: None,
        }
    } else if metrics.dropped_bytes > 0 || metrics.measured_hz < 500.0 {
        SafetyCheck {
            id: "verify.imu".into(),
            title: "IMU telemetry (port 52998)".into(),
            severity: CheckSeverity::Warn,
            result: CheckResult::Warn,
            message: format!(
                "IMU streaming at {:.0} Hz ({} reports, {} dropped bytes).",
                metrics.measured_hz, metrics.imu_reports, metrics.dropped_bytes
            ),
            remediation: None,
            action: None,
        }
    } else {
        SafetyCheck {
            id: "verify.imu".into(),
            title: "IMU telemetry (port 52998)".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Pass,
            message: format!(
                "IMU verified at {:.0} Hz ({} IMU + {} mag reports, 0 dropped bytes).",
                metrics.measured_hz, metrics.imu_reports, metrics.mag_reports
            ),
            remediation: None,
            action: None,
        }
    };

    (Some(metrics), check)
}

pub fn evaluate_version_check(
    installed: &VersionTuple,
    expected: Option<&VersionTuple>,
    baseline: Option<&VersionTuple>,
) -> SafetyCheck {
    if !installed.is_complete() {
        return SafetyCheck {
            id: "verify.versions".into(),
            title: "Firmware versions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: "Could not read all three firmware component versions (SW, System, DSP).".into(),
            remediation: Some("Wait a few seconds and retry verification.".into()),
            action: None,
        };
    }

    if let Some(exp) = expected {
        if installed == exp {
            return SafetyCheck {
                id: "verify.versions".into(),
                title: "Firmware versions".into(),
                severity: CheckSeverity::Block,
                result: CheckResult::Pass,
                message: format!(
                    "All 3 components match target ({} / {} / {}).",
                    installed.sw_version.as_deref().unwrap_or("?"),
                    installed.system_version.as_deref().unwrap_or("?"),
                    installed.dsp_version.as_deref().unwrap_or("?")
                ),
                remediation: None,
                action: None,
            };
        }
        if baseline.is_some_and(|b| b == installed) {
            return SafetyCheck {
                id: "verify.versions".into(),
                title: "Firmware versions".into(),
                severity: CheckSeverity::Warn,
                result: CheckResult::Warn,
                message: format!(
                    "Versions are unchanged ({}). No update was applied.",
                    installed.short_sw().unwrap_or_else(|| "?".into())
                ),
                remediation: None,
                action: None,
            };
        }
        // Partial mismatch (e.g., MCU updated while DSP/Pilot did not)
        return SafetyCheck {
            id: "verify.versions".into(),
            title: "Firmware versions".into(),
            severity: CheckSeverity::Block,
            result: CheckResult::Fail,
            message: format!(
                "Component versions do not match target cleanly (installed: {} / {} / {}).",
                installed.sw_version.as_deref().unwrap_or("?"),
                installed.system_version.as_deref().unwrap_or("?"),
                installed.dsp_version.as_deref().unwrap_or("?")
            ),
            remediation: Some(
                "Re-run XREAL's official updater to complete any remaining component, or use official recovery if unstable.".into(),
            ),
            action: Some("open_recovery".into()),
        };
    }

    SafetyCheck {
        id: "verify.versions".into(),
        title: "Firmware versions".into(),
        severity: CheckSeverity::Block,
        result: CheckResult::Pass,
        message: format!(
            "Read SW {} · System {} · DSP {}.",
            installed.sw_version.as_deref().unwrap_or("?"),
            installed.system_version.as_deref().unwrap_or("?"),
            installed.dsp_version.as_deref().unwrap_or("?")
        ),
        remediation: None,
        action: None,
    }
}

pub fn classify_outcome(
    installed: &VersionTuple,
    expected: Option<&VersionTuple>,
    baseline: Option<&VersionTuple>,
    control_ok: bool,
    checks: &[SafetyCheck],
    has_warnings: bool,
) -> VerifyOutcome {
    if !control_ok || !installed.is_complete() {
        return VerifyOutcome::Incomplete;
    }
    if checks.iter().any(SafetyCheck::is_blocking_failure) {
        return VerifyOutcome::Incomplete;
    }
    if let (Some(exp), Some(base)) = (expected, baseline) {
        if installed == base && installed != exp {
            return VerifyOutcome::Unchanged;
        }
        if installed != exp {
            return VerifyOutcome::Incomplete;
        }
    }
    if has_warnings || checks.iter().any(|c| c.result == CheckResult::Warn) {
        VerifyOutcome::UpdatedWithWarnings
    } else {
        VerifyOutcome::Verified
    }
}

async fn check_pipewire_xreal_sink() -> bool {
    let Ok(Ok(out)) = timeout(
        Duration::from_secs(2),
        Command::new("pactl").args(["list", "short", "sinks"]).output(),
    )
    .await
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    text.contains("xreal") || text.contains("nreal") || text.contains("3318")
}

/// User-initiated low-volume stereo chime on the XREAL sink (if present) to verify post-update audio.
pub async fn play_low_volume_audio_test() -> Result<String, String> {
    let out = timeout(
        Duration::from_secs(2),
        Command::new("pactl").args(["list", "short", "sinks"]).output(),
    )
    .await
    .map_err(|_| "Timed out querying PipeWire sinks".to_string())?
    .map_err(|e| format!("Failed to run pactl: {e}"))?;

    let text = String::from_utf8_lossy(&out.stdout);
    let sink = text
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let name = *cols.get(1)?;
            let low = name.to_ascii_lowercase();
            (low.contains("xreal") || low.contains("nreal") || low.contains("3318"))
                .then(|| name.to_string())
        })
        .next()
        .ok_or_else(|| "No XREAL PipeWire audio sink found.".to_string())?;

    // Synthesize a gentle 0.5 s left-then-right sine chime in memory and play via pw-play/paplay.
    let wav = build_stereo_test_wav();
    let wav_path = maintenance::runtime_dir().join("audio-test.wav");
    if let Some(dir) = wav_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&wav_path, &wav)
        .map_err(|e| format!("Failed to write test audio buffer: {e}"))?;

    let played = if Command::new("paplay")
        .args(["--device", &sink, "--volume", "26000"])
        .arg(&wav_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
    {
        true
    } else {
        Command::new("pw-play")
            .args(["--target", &sink, "--volume", "0.35"])
            .arg(&wav_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    };
    let _ = std::fs::remove_file(&wav_path);

    if played {
        Ok(format!("Played low-volume left/right stereo chime on {sink}."))
    } else {
        Err("Neither paplay nor pw-play could play the audio test on the XREAL sink.".into())
    }
}

/// Build a tiny 44.1 kHz 16-bit stereo WAV: 250 ms gentle 440 Hz on left, 250 ms gentle 554 Hz on right.
fn build_stereo_test_wav() -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    let half_samples = (sample_rate / 4) as usize;
    let total_samples = half_samples * 2;
    let data_bytes = (total_samples * 4) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    let amp = 0.18_f64 * 32767.0;
    for i in 0..total_samples {
        let t = i as f64 / sample_rate as f64;
        let in_left = i < half_samples;
        let local = (if in_left { i } else { i - half_samples }) as f64 / half_samples as f64;
        // Smooth fade in/out envelope to avoid clicks.
        let env = (local * 12.0).min(1.0).min(((1.0 - local) * 12.0).min(1.0));
        let (l, r) = if in_left {
            ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * amp * env, 0.0)
        } else {
            (0.0, (2.0 * std::f64::consts::PI * 554.37 * t).sin() * amp * env)
        };
        out.extend_from_slice(&(l.round() as i16).to_le_bytes());
        out.extend_from_slice(&(r.round() as i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuple(sw: &str, sys: &str, dsp: &str) -> VersionTuple {
        VersionTuple {
            sw_version: Some(sw.into()),
            system_version: Some(sys.into()),
            dsp_version: Some(dsp.into()),
        }
    }

    #[test]
    fn outcome_classification_distinguishes_verified_warn_unchanged_and_partial() {
        let base = tuple("1.9.1.20260914175625", "15.1.03.603_20260914", "15.A.01.097_20250430");
        let exp = tuple("2.1.0.20261111160643", "15.1.03.714_20261119", "15.A.01.103_20260710");
        let partial = tuple("2.1.0.20261111160643", "15.1.03.714_20261119", "15.A.01.097_20250430");

        let ok_check = evaluate_version_check(&exp, Some(&exp), Some(&base));
        assert_eq!(ok_check.result, CheckResult::Pass);
        assert_eq!(
            classify_outcome(&exp, Some(&exp), Some(&base), true, &[ok_check.clone()], false),
            VerifyOutcome::Verified
        );
        assert_eq!(
            classify_outcome(&exp, Some(&exp), Some(&base), true, &[ok_check], true),
            VerifyOutcome::UpdatedWithWarnings
        );

        let same_check = evaluate_version_check(&base, Some(&exp), Some(&base));
        assert_eq!(same_check.result, CheckResult::Warn);
        assert_eq!(
            classify_outcome(&base, Some(&exp), Some(&base), true, &[same_check], false),
            VerifyOutcome::Unchanged
        );

        let part_check = evaluate_version_check(&partial, Some(&exp), Some(&base));
        assert!(part_check.is_blocking_failure());
        assert_eq!(
            classify_outcome(&partial, Some(&exp), Some(&base), true, &[part_check], false),
            VerifyOutcome::Incomplete
        );
    }

    #[test]
    fn stereo_test_wav_has_valid_header_and_size() {
        let wav = build_stereo_test_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert!(wav.len() > 44_100);
    }
}
